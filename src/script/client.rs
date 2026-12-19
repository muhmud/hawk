//! `connect("https://api.example.com")` in Lua: an object like the one `serve()` gives, whose
//! `get()`, `post()` and so on send requests.
//!
//! A request is waited for on the Lua thread, and its response is read whole.

use std::future::Future;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mlua::{AnyUserData, Lua, Table, UserData, UserDataMethods, Value};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, LINK, LOCATION};
use reqwest::{Method, Response, StatusCode, Url};

use super::plan::Session;
use super::row;
use super::serve::{read_as, rows_of, written_as};
use super::store::failed;
use super::stream::Stream;

/// How many redirects a request follows.
const REDIRECTS: usize = 10;
/// How often a wait looks for Ctrl-C.
const LOOKS: Duration = Duration::from_millis(50);
/// How much of the body of a failed response its error shows.
const SHOWN: usize = 300;

/// What `connect()` gives for an address of HTTP.
pub(super) struct HttpClient {
    client: reqwest::Client,
    /// A path that a request gives is added to its path.
    base: Url,
    /// Sent with each request to the origin of `base`, and to no other.
    headers: HeaderMap,
    timeout: Duration,
    session: Rc<Session>,
}

/// Whether `url` is for `HttpClient`.
pub(super) fn takes(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

impl HttpClient {
    pub fn connect(session: &Rc<Session>, url: &str, options: Option<Table>) -> mlua::Result<HttpClient> {
        let failed = failed("connect");
        let base = Url::parse(url).map_err(|error| failed(anyhow::anyhow!("\"{url}\" is not an address: {error}")))?;
        if !base.username().is_empty() || base.password().is_some() || base.query().is_some() {
            return Err(mlua::Error::runtime(
                "connect: the address is a host and a path; give a user, a token or a query with headers and query",
            ));
        }
        let mut headers = HeaderMap::new();
        let mut authorization = None;
        let mut timeout = crate::wire::client::TIMEOUT;
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            match pair? {
                (name, Value::Table(given)) if name == "headers" => headers = headers_of("connect", given)?,
                (name, Value::String(token)) if name == "token" => {
                    let bearer = HeaderValue::from_str(&format!("Bearer {}", token.to_str()?));
                    let mut bearer = bearer
                        .map_err(|_| mlua::Error::runtime("connect: the token has characters no header takes"))?;
                    bearer.set_sensitive(true);
                    authorization = Some(bearer);
                }
                (name, value) if name == "timeout" => {
                    timeout = crate::server::interval(&value.to_string()?).map_err(&failed)?
                }
                (name, _) => {
                    return Err(mlua::Error::runtime(format!(
                        "connect: over HTTP it takes token, a text, headers, a table, and timeout, not \"{name}\""
                    )))
                }
            }
        }
        if let Some(bearer) = authorization {
            headers.insert(reqwest::header::AUTHORIZATION, bearer);
        }
        let client = || {
            reqwest::Client::builder()
                .user_agent(concat!("hawk/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
        };
        // A system with no certificates can still send requests that are not encrypted.
        let client = match client().build() {
            Err(_) if base.scheme() == "http" => client().tls_certs_only([]).build(),
            client => client,
        };
        let client = client.map_err(|error| failed(error.into()))?;
        Ok(HttpClient {
            client,
            base,
            headers,
            timeout,
            session: session.clone(),
        })
    }

    /// Where `path` is: below `base`, or at itself if it is a whole address, as the links of a
    /// response are. One of another origin is refused, as it would not get the headers.
    fn at(&self, path: &str) -> anyhow::Result<Url> {
        if takes(path) {
            let url = Url::parse(path)?;
            if url.origin() != self.base.origin() {
                anyhow::bail!(
                    "{path} is not at {}; connect() to it",
                    self.base.origin().ascii_serialization()
                );
            }
            return Ok(url);
        }
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (path, None),
        };
        let mut url = self.base.clone();
        if !path.is_empty() {
            let below = format!(
                "{}/{}",
                self.base.path().trim_end_matches('/'),
                path.trim_start_matches('/')
            );
            url.set_path(&below);
        }
        url.set_query(query);
        Ok(url)
    }

    fn send(&self, lua: &Lua, method: Method, path: &str, options: Option<Table>) -> mlua::Result<Table> {
        let name = method.as_str().to_ascii_lowercase();
        let failed = failed(&name);
        let mut url = self.at(path).map_err(&failed)?;
        let mut given = HeaderMap::new();
        let mut body = Value::Nil;
        let mut timeout = self.timeout;
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            match pair? {
                (option, Value::Table(query)) if option == "query" => {
                    let mut pairs = pairs_of(query)?;
                    pairs.sort();
                    url.query_pairs_mut().extend_pairs(pairs);
                }
                (option, Value::Table(headers)) if option == "headers" => given = headers_of(&name, headers)?,
                (option, value) if option == "timeout" => {
                    timeout = crate::server::interval(&value.to_string()?).map_err(&failed)?
                }
                (option, value) if option == "body" => body = value,
                (option, _) => {
                    return Err(mlua::Error::runtime(format!(
                        "{name}: it takes query and headers, which are tables, body and timeout, not \"{option}\""
                    )))
                }
            }
        }
        let (content_type, body) = self.body(&name, body, given.get(CONTENT_TYPE))?;
        if let Some(content_type) = content_type {
            given
                .entry(CONTENT_TYPE)
                .or_insert(HeaderValue::from_static(content_type));
        }
        let mut headers = self.headers.clone();
        // Not `extend()`, which keeps both where a name is in each.
        for (name, value) in &given {
            headers.insert(name.clone(), value.clone());
        }
        let shown = format!("{method} {url}");
        let sent = self.followed(method, url, headers, body);
        let answered = crate::server::runtime()
            .block_on(waited(sent, timeout))
            .map_err(&failed)?;
        let (head, body) = match answered {
            Some(answered) => answered.map_err(&failed)?,
            None => {
                return Err(mlua::Error::runtime(format!(
                    "{shown}: no response in {timeout:?}; it may have been carried out"
                )))
            }
        };
        self.response(lua, shown, head, body)
    }

    /// Sends the request, and each that a redirect asks for after it.
    async fn followed(
        &self,
        mut method: Method,
        mut url: Url,
        mut headers: HeaderMap,
        mut body: Vec<u8>,
    ) -> anyhow::Result<(Head, Vec<u8>)> {
        for _ in 0..=REDIRECTS {
            let request = self
                .client
                .request(method.clone(), url.clone())
                .headers(headers.clone())
                .body(body.clone());
            let response = request.send().await.map_err(explained)?;
            let Some(next) = redirect(&response) else {
                let head = Head {
                    status: response.status(),
                    url: response.url().clone(),
                    headers: response.headers().clone(),
                };
                return Ok((head, response.bytes().await.map_err(explained)?.to_vec()));
            };
            let next = url.join(&next)?;
            if next.origin() != url.origin() {
                if url.scheme() == "https" && next.scheme() != "https" {
                    anyhow::bail!("{url} redirects to {next}, which is not encrypted");
                }
                // They may hold a token, which is for the first origin alone.
                headers.clear();
            }
            let to_get = match response.status() {
                StatusCode::SEE_OTHER => method != Method::HEAD,
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
                _ => false,
            };
            if to_get {
                method = Method::GET;
                body.clear();
                headers.remove(CONTENT_TYPE);
            }
            if next.origin() != url.origin() && !body.is_empty() {
                anyhow::bail!("{url} redirects a request with a body to {next}; connect() to it");
            }
            url = next;
        }
        anyhow::bail!("{url}: more than {REDIRECTS} redirects")
    }

    /// The bytes of `body`, and the type they are of unless the request says another: text as it
    /// is, a table as JSON, and the rows of a stream in the format of `content_type`.
    fn body(
        &self,
        name: &str,
        body: Value,
        content_type: Option<&HeaderValue>,
    ) -> mlua::Result<(Option<&'static str>, Vec<u8>)> {
        match body {
            Value::Nil => Ok((None, Vec::new())),
            Value::String(text) => Ok((Some("text/plain; charset=utf-8"), text.as_bytes().to_vec())),
            Value::Table(table) => {
                let value = row::from_lua(Value::Table(table), 0).map_err(failed(name))?;
                Ok((Some("application/json"), crate::json::text(&value).into_bytes()))
            }
            Value::UserData(data) if data.is::<Stream>() => {
                let content_type = content_type.and_then(|value| value.to_str().ok());
                let bytes = Arc::new(Mutex::new(Vec::new()));
                let stream = data.borrow::<Stream>()?;
                let written = written_as(&self.session, &stream, content_type, bytes.clone())?;
                let bytes = std::mem::take(&mut *bytes.lock().expect("the writer is done"));
                Ok((Some(written), bytes))
            }
            other => Err(mlua::Error::runtime(format!(
                "{name}: a body is text, a table or a stream, not a {}",
                other.type_name()
            ))),
        }
    }

    /// The Lua table of a response, which has the fields a handler's `req` does.
    fn response(&self, lua: &Lua, request: String, head: Head, body: Vec<u8>) -> mlua::Result<Table> {
        let response = lua.create_table()?;
        response.set("status", head.status.as_u16())?;
        response.set("ok", head.status.is_success())?;
        response.set("url", head.url.as_str())?;
        let headers = lua.create_table()?;
        for name in head.headers.keys() {
            let values = head.headers.get_all(name).iter().map(HeaderValue::as_bytes);
            headers.set(
                name.as_str(),
                lua.create_string(values.collect::<Vec<_>>().join(&b", "[..]))?,
            )?;
        }
        response.set("headers", headers)?;
        let links = lua.create_table()?;
        for value in head.headers.get_all(LINK) {
            for (relation, link) in links_of(value.to_str().unwrap_or_default()) {
                if let Ok(url) = head.url.join(link) {
                    links.set(relation, url.as_str())?;
                }
            }
        }
        response.set("links", links)?;
        response.set("body", lua.create_string(&body)?)?;
        let content_type = head.headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok());
        let (body, format): (Arc<[u8]>, _) = (body.into(), read_as(content_type));
        let (session, status) = (self.session.clone(), head.status);
        response.set(
            "rows",
            lua.create_function(move |lua, (_, options): (Value, Option<Table>)| {
                if !status.is_success() {
                    let text = String::from_utf8_lossy(&body);
                    let text: String = text.trim().chars().take(SHOWN).collect();
                    return Err(mlua::Error::runtime(format!("rows: {request} got {status}: {text}")));
                }
                rows_of(lua, &session, "the response", &body, options, format)
            })?,
        )?;
        Ok(response)
    }
}

struct Head {
    status: StatusCode,
    /// Where the response is from, after redirects.
    url: Url,
    headers: HeaderMap,
}

/// What `sent` gives, or `None` if it takes longer than `timeout`. Fails if Ctrl-C stops the
/// entry of the REPL that waits for it.
async fn waited<T>(sent: impl Future<Output = T>, timeout: Duration) -> anyhow::Result<Option<T>> {
    let until = tokio::time::Instant::now() + timeout;
    let mut sent = std::pin::pin!(sent);
    loop {
        crate::io::check()?;
        let now = tokio::time::Instant::now();
        if now >= until {
            return Ok(None);
        }
        if let Ok(answered) = tokio::time::timeout_at(until.min(now + LOOKS), &mut sent).await {
            return Ok(Some(answered));
        }
    }
}

/// Where `response` redirects to, as it writes it.
fn redirect(response: &Response) -> Option<String> {
    let redirects = matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308);
    let location = response.headers().get(LOCATION).filter(|_| redirects)?;
    Some(String::from_utf8_lossy(location.as_bytes()).into_owned())
}

/// `error` with what caused it, which `reqwest` leaves out of its own text.
fn explained(error: reqwest::Error) -> anyhow::Error {
    anyhow::anyhow!("{:#}", anyhow::Error::from(error))
}

/// The relations and addresses of a `Link` header, e.g. `next` of `</orders?page=2>;
/// rel="next"`.
fn links_of(header: &str) -> Vec<(&str, &str)> {
    let mut links = Vec::new();
    let mut rest = header;
    while let Some((link, after)) = rest.split_once('<').and_then(|(_, rest)| rest.split_once('>')) {
        let end = after.find('<').unwrap_or(after.len());
        let (parameters, more) = after.split_at(end);
        for parameter in parameters.split([';', ',']) {
            if let Some(relations) = parameter.trim().strip_prefix("rel=") {
                links.extend(
                    relations
                        .trim_matches('"')
                        .split_ascii_whitespace()
                        .map(|relation| (relation, link)),
                );
            }
        }
        rest = more;
    }
    links
}

/// The names and values of `table`, where a list gives its name once for each value.
fn pairs_of(table: Table) -> mlua::Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for pair in table.pairs::<String, Value>() {
        let (name, value) = pair?;
        match value {
            Value::Table(values) => {
                for value in values.sequence_values::<Value>() {
                    pairs.push((name.clone(), value?.to_string()?));
                }
            }
            value => pairs.push((name, value.to_string()?)),
        }
    }
    Ok(pairs)
}

fn headers_of(function: &str, table: Table) -> mlua::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs_of(table)? {
        let pair = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(&value));
        let (Ok(key), Ok(value)) = pair else {
            return Err(mlua::Error::runtime(format!(
                "{function}: \"{name}\" is not a header, or its value is not one"
            )));
        };
        headers.append(key, value);
    }
    Ok(headers)
}

impl UserData for HttpClient {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // `api:get("/orders", { query = { page = 2 }, headers = { ... }, timeout = "5s" })`
        // gives the response.
        for method in [
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ] {
            methods.add_method(
                method.as_str().to_ascii_lowercase(),
                move |lua, this, (path, options): (Option<String>, Option<Table>)| {
                    this.send(lua, method.clone(), path.as_deref().unwrap_or_default(), options)
                },
            );
        }
    }
}

/// What `connect()` gives for `url`.
pub(super) fn connected(
    lua: &Lua,
    session: &Rc<Session>,
    url: &str,
    options: Option<Table>,
) -> mlua::Result<AnyUserData> {
    lua.create_userdata(HttpClient::connect(session, url, options)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_header_gives_its_relations() {
        let header = r#"<https://a.example/x?p=2,3>; rel="next", </last>; title="a"; rel="last end""#;
        assert_eq!(
            links_of(header),
            [
                ("next", "https://a.example/x?p=2,3"),
                ("last", "/last"),
                ("end", "/last")
            ]
        );
        assert!(links_of("nothing").is_empty());
    }
}
