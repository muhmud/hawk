//! MCP: `server:mcp("/mcp", { orders = orders })` lets an AI assistant query a model's
//! streams over the Model Context Protocol's Streamable HTTP transport.
//!
//! Glossary:
//!   message       a JSON-RPC 2.0 request or notification that a client posts, e.g.
//!                 `{"jsonrpc":"2.0","id":1,"method":"tools/list"}`
//!   notification  a message without an `id`, which gets 202 and no body
//!   tool          what a client may call: `streams`, which lists the model's streams
//!                 and their columns, and `query`, which runs a query of the model
//!
//! A reply is always `application/json`. The server sends no events, so `GET` gets 405,
//! as the transport allows.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use mlua::{Lua, Value};
use serde_json::{json, Value as Json};

use super::model::Model;
use super::plan::Session;
use super::row;
use super::stream::Stream;
use crate::format::{Format, Look};
use crate::io::Output;

/// The versions of MCP that a server speaks, newest first. A client that asks for
/// another is offered the newest.
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// The most rows a query's answer has when its model sets no `limit`.
const ROWS: u64 = 100;

/// What a client is told about hawk's queries when it starts.
const INSTRUCTIONS: &str = "This server answers queries written in hawk, a Lua dialect for data. \
Call streams first to see the stream names and columns. A query is an expression over those names, e.g. \
orders:where |qty > 5|:sort { desc \"qty\" }:head(10), or \
orders:select { \"customer\", total = sum(\"qty\") }, or \
orders:where \"customer == 'ann'\":select { \"id\", \"qty\" }. \
|x| ... is a lambda over a row's fields. Aggregates (sum, count, avg, min, max) go in a select; \
a select with aggregates and plain columns groups by the plain ones.";

/// The reply to `body`, a message posted to the route of `model`, or `None` for a
/// notification. `program` is the session of the program that made the model.
pub(super) fn answer(lua: &Lua, program: &Rc<Session>, model: &Model, body: &[u8]) -> Option<Json> {
    let message: Json = match serde_json::from_slice(body) {
        Ok(message) => message,
        Err(error) => return Some(failure(Json::Null, -32700, &format!("the body is not JSON: {error}"))),
    };
    let id = message.get("id").cloned()?;
    let params = message.get("params").cloned().unwrap_or(Json::Null);
    let result = match message.get("method").and_then(Json::as_str) {
        Some("initialize") => initialized(&params),
        Some("ping") => json!({}),
        Some("tools/list") => tools(),
        Some("tools/call") => match called(lua, program, model, &params) {
            Ok(result) => result,
            Err(message) => return Some(failure(id, -32602, &message)),
        },
        Some(method) => return Some(failure(id, -32601, &format!("no method \"{method}\""))),
        None => return Some(failure(id, -32600, "a request names its method")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn failure(id: Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialized(params: &Json) -> Json {
    let asked = params.get("protocolVersion").and_then(Json::as_str);
    let version = VERSIONS
        .iter()
        .find(|known| Some(**known) == asked)
        .unwrap_or(&VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "hawk", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

fn tools() -> Json {
    json!({ "tools": [
        {
            "name": "streams",
            "description": "Lists the streams that queries can read, with their columns where they are known \
                            without reading the stream.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "query",
            "description": format!("Runs a hawk query of the streams and gives its answer as JSON. An answer \
                                    has at most the server's limit of rows, {ROWS} unless it sets one."),
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string", "description": "hawk Lua, e.g. orders:head(5)" } },
                "required": ["query"],
            },
            "annotations": { "readOnlyHint": true },
        },
    ] })
}

/// The result of `tools/call` with `params`. A query that fails is a result with
/// `isError`, so that the client can read why. `Err` is a call of no known tool.
fn called(lua: &Lua, program: &Rc<Session>, model: &Model, params: &Json) -> Result<Json, String> {
    let text = |text: String, error: bool| json!({ "content": [{ "type": "text", "text": text }], "isError": error });
    match params.get("name").and_then(Json::as_str) {
        Some("streams") => {
            let streams: Vec<Json> = model
                .streams()
                .map(|(name, stream)| json!({ "name": name, "columns": stream.columns_known() }))
                .collect();
            Ok(text(Json::from(streams).to_string(), false))
        }
        Some("query") => {
            let Some(query) = params.pointer("/arguments/query").and_then(Json::as_str) else {
                return Err("query takes { \"query\": \"...\" }".to_string());
            };
            Ok(match queried(lua, program, model, query) {
                Ok(answer) => text(answer, false),
                Err(message) => text(message, true),
            })
        }
        Some(name) => Err(format!("no tool \"{name}\"")),
        None => Err("a call names its tool".to_string()),
    }
}

/// The answer to `text`, a query of `model`, as JSON text, or why it failed.
fn queried(lua: &Lua, program: &Rc<Session>, model: &Model, text: &str) -> Result<String, String> {
    let query = model.enter(lua, program).map_err(|error| error.to_string())?;
    let explained = |error: anyhow::Error| query.explained(&error);
    let returned = query.run(text).map_err(|error| explained(error.into()))?;
    match returned {
        Value::UserData(data) if data.is::<Stream>() => {
            let most = model.limit().unwrap_or(ROWS);
            let node = data
                .borrow::<Stream>()
                .map_err(|error| error.to_string())?
                .head(most + 1)
                .node();
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let look = Look {
                array: true,
                pretty: Some(false),
                ..Look::default()
            };
            let writer = crate::io::Shared(bytes.clone());
            query
                .session
                .write(node, Output::Writer(writer), Some(Format::Json), look);
            query.session.execute().map_err(explained)?;
            let bytes = std::mem::take(&mut *bytes.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
            let mut rows: Vec<Json> = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            let cut = rows.len() as u64 > most;
            rows.truncate(most as usize);
            let mut answer = Json::from(rows).to_string();
            if cut {
                answer.push_str(&format!("\n(cut to the first {most} rows)"));
            }
            Ok(answer)
        }
        Value::UserData(_) => Err("a query returns a stream, a table or a value; an aggregate goes in a \
                                   select, e.g. orders:select { \"customer\", total = sum(\"qty\") }"
            .to_string()),
        Value::Table(table) => {
            let value = row::from_lua(Value::Table(table), 0).map_err(|error| error.to_string())?;
            Ok(crate::json::text(&value))
        }
        other => other.to_string().map_err(|error| error.to_string()),
    }
}
