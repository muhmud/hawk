//! MCP, the Model Context Protocol, by which AI assistants call hawk's tools. A
//! program's `server:mcp("/mcp", { orders = orders })` serves a model's streams over
//! Streamable HTTP, and its `mcp { orders = orders }` over standard input and output.
//! `hawk mcp` serves the file tools of `files` over standard input and output, with
//! the model of its program, if it is given one.
//!
//! Glossary:
//!   message       a JSON-RPC 2.0 request or notification, e.g.
//!                 `{"jsonrpc":"2.0","id":1,"method":"tools/list"}`
//!   notification  a message without an `id`, which gets no reply
//!   model tools   `streams`, which lists a model's streams and their columns, and
//!                 `query`, which runs a query of the model
//!   file tools    `run` and `describe`; see `files`
//!
//! An HTTP reply is always `application/json`. The server sends no events, so `GET`
//! gets 405, as the transport allows.

use std::io::BufRead;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use mlua::{Lua, Value};
use serde_json::{json, Value as Json};

use super::files;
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

/// What a client is told about a model's queries when it starts.
const QUERIES: &str = "The query tool runs queries written in hawk, a Lua dialect for data. \
Call streams first to see the stream names and columns. A query is an expression over those names, e.g. \
orders:where |qty > 5|:sort { desc \"qty\" }:head(10), or \
orders:select { \"customer\", total = sum(\"qty\") }, or \
orders:where \"customer == 'ann'\":select { \"id\", \"qty\" }. \
|x| ... is a lambda over a row's fields. Aggregates (sum, count, avg, min, max) go in a select; \
a select with aggregates and plain columns groups by the plain ones.";

/// What a client is told about the file tools when it starts.
const FILES: &str = "The run tool runs a hawk program over files, as the hawk command line does: an awk for \
CSV, TSV, JSON, YAML, TOML, XML, logfmt, Parquet, SQLite, XLSX and plain text, with Lua as its language. \
The files are read as one stream of rows, and the program's names, such as where, select and sort, work on it. \
Call describe first to see a file's columns. Examples: where |qty > 5| { \"customer\", \"qty\" }, or \
select { \"customer\", total = sum(\"qty\") }:sort { desc \"total\" }. \
A line of plain text, such as a .log file, is a row of fields divided by spaces, read by position in a string \
condition: where \"r[2] == 'ERROR'\" { 1, 3 }, where r[0] is the whole line, so where \"matches(r[0], 'disk|net')\" \
searches by regular expression. In braces a field is its position alone, and 0 is the whole line: \
where \"r[2] == 'ERROR'\" { 0 }, or select { level = 2, n = count() }. \
source(\"other.csv\") reads another file, for a join. \
A JSON, YAML, TOML or XML file that is one object is one row. Read a list inside it as rows by its path: \
source(\"Cargo.lock\", { format = \"toml\", rows = \"package\" }):select { \"name\", \"version\" }, with no files given. \
Paths cross lists and objects, as in rows = \"data[].items[]\" or rows = \"users.*\". Answers are CSV unless JSON or text is asked for.";

/// A model that a program serves, with what its queries need.
pub(super) struct Served<'a> {
    pub lua: &'a Lua,
    /// The session of the program that made the model.
    pub program: &'a Rc<Session>,
    pub model: &'a Model,
}

/// The reply to `body`, a message, or `None` for a notification. `served` is the model
/// whose tools are offered, if any. The file tools are offered when files are confined
/// by `crate::io::confine()`, as only `hawk mcp` confines them.
pub(super) fn answer(served: Option<&Served>, body: &[u8]) -> Option<Json> {
    let message: Json = match serde_json::from_slice(body) {
        Ok(message) => message,
        Err(error) => {
            return Some(failure(
                Json::Null,
                -32700,
                &format!("the message is not JSON: {error}"),
            ))
        }
    };
    let id = message.get("id").cloned()?;
    let params = message.get("params").cloned().unwrap_or(Json::Null);
    let result = match message.get("method").and_then(Json::as_str) {
        Some("initialize") => initialized(served.is_some(), &params),
        Some("ping") => json!({}),
        Some("tools/list") => tools(served.is_some()),
        Some("tools/call") => match called(served, &params) {
            Ok(result) => result,
            Err(message) => return Some(failure(id, -32602, &message)),
        },
        Some(method) => return Some(failure(id, -32601, &format!("no method \"{method}\""))),
        None => return Some(failure(id, -32600, "a request names its method")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Answers the messages on standard input with the file tools, until it ends; see
/// `hawk mcp`.
pub fn serve_files() -> anyhow::Result<()> {
    crate::http::replies()?;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = answer(None, line.as_bytes()) {
            crate::http::reply(&reply.to_string())?;
        }
    }
    Ok(())
}

fn failure(id: Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialized(model: bool, params: &Json) -> Json {
    let asked = params.get("protocolVersion").and_then(Json::as_str);
    let version = VERSIONS
        .iter()
        .find(|known| Some(**known) == asked)
        .unwrap_or(&VERSIONS[0]);
    let mut instructions = Vec::new();
    if model {
        instructions.push(QUERIES);
    }
    if crate::io::confined().is_some() {
        instructions.push(FILES);
    }
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "hawk", "version": env!("CARGO_PKG_VERSION") },
        "instructions": instructions.join("\n\n"),
    })
}

fn tools(model: bool) -> Json {
    let mut tools = Vec::new();
    if model {
        tools.push(json!({
            "name": "streams",
            "description": "Lists the streams that queries can read, with their columns where they are known \
                            without reading the stream.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        }));
        tools.push(json!({
            "name": "query",
            "description": format!("Runs a hawk query of the streams and gives its answer as JSON. An answer \
                                    has at most the server's limit of rows, {ROWS} unless it sets one."),
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string", "description": "hawk Lua, e.g. orders:head(5)" } },
                "required": ["query"],
            },
            "annotations": { "readOnlyHint": true },
        }));
    }
    if let Some(root) = crate::io::confined() {
        let format = json!({
            "type": "string",
            "enum": ["csv", "tsv", "json", "yaml", "toml", "xml", "logfmt", "env", "properties", "text", "sqlite", "xlsx", "parquet"],
            "description": "The format of the files, when their extensions do not say",
        });
        tools.push(json!({
            "name": "run",
            "description": format!("Runs a hawk program over files, as `hawk PROGRAM FILES...` does, and gives what \
                                    it writes. Paths are relative to {}, and files outside it cannot be read. An \
                                    answer is cut at `bytes`, {} unless given.", root.display(), crate::page::bytes(files::BYTES)),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "program": { "type": "string", "description": "hawk Lua, e.g. where |qty > 5| { \"customer\" }" },
                    "files": { "type": "array", "items": { "type": "string" }, "description": "The files read as the program's input" },
                    "output": { "type": "string", "enum": ["csv", "tsv", "json", "text"], "description": "The format of the answer; csv unless given" },
                    "input": format,
                    "bytes": { "type": "integer", "minimum": 1, "description": "The most bytes of answer" },
                },
                "required": ["program"],
            },
        }));
        tools.push(json!({
            "name": "describe",
            "description": "Gives a file's format, its columns and its first five rows, or the structure of the rows if they are large.",
            "inputSchema": {
                "type": "object",
                "properties": { "file": { "type": "string" }, "input": format },
                "required": ["file"],
            },
            "annotations": { "readOnlyHint": true },
        }));
    }
    json!({ "tools": tools })
}

/// The result of `tools/call` with `params`. A call that fails is a result with
/// `isError`, so that the client can read why. `Err` is a call of no known tool, or
/// one without the arguments it needs.
fn called(served: Option<&Served>, params: &Json) -> Result<Json, String> {
    let text = |text: String, error: bool| json!({ "content": [{ "type": "text", "text": text }], "isError": error });
    let answered = |outcome: Result<String, String>| match outcome {
        Ok(answer) => text(answer, false),
        Err(message) => text(message, true),
    };
    let argument = |name: &str| params.pointer(&format!("/arguments/{name}"));
    let files = crate::io::confined().is_some();
    let input = || match argument("input").and_then(Json::as_str) {
        Some(name) => Format::named(name)
            .map(Some)
            .ok_or(format!("no input format \"{name}\"")),
        None => Ok(None),
    };
    match (params.get("name").and_then(Json::as_str), served) {
        (Some("streams"), Some(served)) => {
            let streams: Vec<Json> = served
                .model
                .streams()
                .map(|(name, stream)| json!({ "name": name, "columns": stream.columns_known() }))
                .collect();
            Ok(text(Json::from(streams).to_string(), false))
        }
        (Some("query"), Some(served)) => {
            let Some(query) = argument("query").and_then(Json::as_str) else {
                return Err("query takes { \"query\": \"...\" }".to_string());
            };
            Ok(answered(queried(served.lua, served.program, served.model, query)))
        }
        (Some("run"), _) if files => {
            let Some(program) = argument("program").and_then(Json::as_str) else {
                return Err("run takes { \"program\": \"...\" }".to_string());
            };
            let files: Vec<String> = match argument("files") {
                None => Vec::new(),
                Some(files) => {
                    serde_json::from_value(files.clone()).map_err(|_| "files is a list of paths".to_string())?
                }
            };
            let output = match argument("output").and_then(Json::as_str).unwrap_or("csv") {
                name @ ("csv" | "tsv" | "json" | "text") => Format::named(name).expect("the format is known"),
                name => return Err(format!("output is csv, tsv, json or text, not \"{name}\"")),
            };
            let bytes = match argument("bytes") {
                None => files::BYTES,
                Some(bytes) => bytes
                    .as_u64()
                    .filter(|bytes| *bytes > 0)
                    .ok_or("bytes is a whole number above 0")? as usize,
            };
            let options = files::Options {
                output,
                input: input()?,
                bytes,
            };
            Ok(answered(files::run(program, &files, &options)))
        }
        (Some("describe"), _) if files => {
            let Some(file) = argument("file").and_then(Json::as_str) else {
                return Err("describe takes { \"file\": \"...\" }".to_string());
            };
            Ok(answered(files::describe(file, input()?)))
        }
        (Some(name), _) => Err(format!("no tool \"{name}\"")),
        (None, _) => Err("a call names its tool".to_string()),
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
