//! An HTTP server whose requests are answered on the thread that runs Lua. The
//! network threads read each request whole and send it on as `server::Event::Request`;
//! the Lua thread answers through its `Reply`, whose body goes back over a channel as
//! it is written, so a large response is never held whole.
//!
//! Glossary:
//!   head    the status and headers of a response, sent once: before the first bytes
//!           of the body, or with no body
//!   reply   what the Lua thread answers a request with; see `Reply`
//!   held    the bytes of request bodies being read or waiting for the Lua thread,
//!           which `HELD_MOST` bounds; see `Held`
//!
//! NOTE: the limits below keep one client from taking the server's memory, its
//! connections or the Lua thread. A request past them gets 503, a connection past
//! `MOST_CONNECTIONS` waits to be taken, and a client too slow to send or read is cut
//! off after `PATIENCE`.

use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context as Wake, Poll};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::sync::{mpsc, oneshot};

use crate::addresses;
use crate::server::{self, Event};

/// The largest request body that is read, in bytes.
const LARGEST_BODY: usize = 64 << 20;

/// The bytes of a response body that are gathered before they are sent.
const SENT_AT: usize = 64 << 10;

/// The most bytes of request bodies held at once; see `Held`.
const HELD_MOST: usize = 256 << 20;

/// The most connections served at once, across every server.
const MOST_CONNECTIONS: usize = 1024;

/// How long a client may take to send its headers, or the next part of its body, and
/// how long the Lua thread waits for a client to take the next part of a response.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// The bytes counted in `HELD` for one request, given back when it is dropped.
#[derive(Default)]
pub struct Held(usize);

static HELD: AtomicUsize = AtomicUsize::new(0);

impl Held {
    /// Counts `bytes` more, or fails if that would pass `HELD_MOST`.
    pub fn take(&mut self, bytes: usize) -> Result<()> {
        let held = HELD.fetch_add(bytes, Ordering::SeqCst) + bytes;
        self.0 += bytes;
        if held > HELD_MOST {
            bail!("the server is busy");
        }
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        HELD.fetch_sub(self.0, Ordering::SeqCst);
    }
}

/// A request, read whole, for the server numbered `server`.
pub struct Request {
    pub server: usize,
    pub method: String,
    pub path: String,
    /// The query string, without its `?`, as it came.
    pub query: String,
    /// Each header, its name in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub reply: Reply,
    pub received: Instant,
    /// The body's bytes in `HELD`, until the request is dropped.
    pub held: Held,
}

impl Request {
    /// The value of the header `name`, which is in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The status and headers of a response.
pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

type Chunk = std::result::Result<Bytes, io::Error>;

/// How the Lua thread answers a request. The head is set with `set_head()` and sent
/// with the first bytes of the body, which is written through `writer()`, or by
/// `finish()`.
#[derive(Clone)]
pub struct Reply(Arc<Mutex<Replying>>);

struct Replying {
    head: Option<oneshot::Sender<Head>>,
    status: u16,
    headers: Vec<(String, String)>,
    /// Headers that the head has whatever status it is given, e.g. those of CORS.
    always: Vec<(String, String)>,
    body: Option<mpsc::Sender<Chunk>>,
    buffer: Vec<u8>,
    /// The bytes of the body sent so far.
    sent: usize,
}

impl Replying {
    /// `send()` while the request is being handled, when no one has yet waited for the
    /// commits that the response may show.
    fn send_early(&mut self) -> io::Result<()> {
        if self.head.is_some() {
            crate::store::mirror::settle().map_err(|error| io::Error::other(format!("{error:#}")))?;
            crate::readers::synced()?;
        }
        self.send()
    }

    /// Sends the head, if it is not yet sent, and then the bytes gathered.
    ///
    /// NOTE: the commits that the response may show must be synced before; see `store::log`.
    fn send(&mut self) -> io::Result<()> {
        if let Some(head) = self.head.take() {
            let mut headers = std::mem::take(&mut self.headers);
            for (name, value) in std::mem::take(&mut self.always) {
                if !headers.iter().any(|(known, _)| *known == name) {
                    headers.push((name, value));
                }
            }
            let _ = head.send(Head {
                status: self.status,
                headers,
            });
        }
        if self.buffer.is_empty() {
            return Ok(());
        }
        let bytes = Bytes::from(std::mem::take(&mut self.buffer));
        self.sent += bytes.len();
        let Some(body) = &self.body else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the client went away"));
        };
        match server::runtime().block_on(body.send_timeout(Ok(bytes), PATIENCE)) {
            Ok(()) => Ok(()),
            Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                // Dropping the sender ends the body, so the client sees it cut short.
                self.body = None;
                Err(io::Error::new(io::ErrorKind::TimedOut, "the client reads too slowly"))
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "the client went away"))
            }
        }
    }
}

impl Write for Replying {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= SENT_AT {
            self.send_early()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_early()
    }
}

impl Reply {
    fn new(head: oneshot::Sender<Head>, body: mpsc::Sender<Chunk>) -> Reply {
        Reply(Arc::new(Mutex::new(Replying {
            head: Some(head),
            status: 200,
            headers: Vec::new(),
            always: Vec::new(),
            body: Some(body),
            buffer: Vec::new(),
            sent: 0,
        })))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Replying> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Sets the head that the response is sent with. It has no effect once the head
    /// is sent.
    pub fn set_head(&self, status: u16, headers: Vec<(String, String)>) {
        let mut replying = self.lock();
        replying.status = status;
        replying.headers = headers;
    }

    /// Adds `headers` to the head, whatever status and headers it is given later.
    pub fn always(&self, headers: Vec<(String, String)>) {
        self.lock().always.extend(headers);
    }

    /// What writes the body.
    pub fn writer(&self) -> crate::io::Shared {
        crate::io::Shared(self.0.clone())
    }

    /// Sends what is left and ends the response, whose commits must be synced. Gives its
    /// status and the bytes of its body.
    pub fn finish(&self) -> (u16, usize) {
        let mut replying = self.lock();
        let _ = replying.send();
        replying.body = None;
        (replying.status, replying.sent)
    }

    /// Ends the response after a failure: with `status`, `message` and `details`, a
    /// JSON value, if nothing is sent yet, and otherwise by breaking the connection, so
    /// the client sees that the body is cut short.
    pub fn fail(&self, status: u16, message: &str, details: Option<&str>) -> (u16, usize) {
        let mut replying = self.lock();
        if replying.head.is_some() {
            replying.status = status;
            replying.headers = vec![("content-type".to_string(), "application/json".to_string())];
            replying.buffer = error_body(status, message, details, None).into_bytes();
            let _ = replying.send();
        } else if let Some(body) = &replying.body {
            let _ = server::runtime().block_on(body.send_timeout(Err(io::Error::other(message.to_string())), PATIENCE));
        }
        replying.body = None;
        (replying.status, replying.sent)
    }
}

/// The body of an error response, as PostgREST writes one: a `code` that the status
/// gives, e.g. `not_found`, with the `message`, `details`, which is JSON, and `hint`.
pub fn error_body(status: u16, message: &str, details: Option<&str>, hint: Option<&str>) -> String {
    let code = match status {
        400 => "bad_request",
        403 => "forbidden",
        404 => "not_found",
        405 => "method_not_allowed",
        406 => "not_acceptable",
        409 => "conflict",
        412 => "precondition_failed",
        413 => "too_large",
        422 => "invalid",
        503 => "unavailable",
        _ => "failed",
    };
    let text = |text: &str| serde_json::Value::from(text).to_string();
    let hint = hint.map_or("null".to_string(), text);
    format!(
        "{{\"code\":\"{code}\",\"message\":{},\"details\":{},\"hint\":{hint}}}\n",
        text(message),
        details.unwrap_or("null")
    )
}

/// A response body that arrives over a channel from the Lua thread.
struct Channel(mpsc::Receiver<Chunk>, Sending);

/// The responses still being sent; see `wait_for_responses()`.
static SENDING: AtomicUsize = AtomicUsize::new(0);

/// A response counted in `SENDING` until it is dropped.
pub struct Sending(());

impl Sending {
    pub fn counted() -> Sending {
        SENDING.fetch_add(1, Ordering::SeqCst);
        Sending(())
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        SENDING.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Channel {
    fn new(receiver: mpsc::Receiver<Chunk>) -> Channel {
        Channel(receiver, Sending::counted())
    }
}

/// Waits until every response is sent, or for at most `LONGEST_WAIT`, so that hawk
/// does not exit while a client still receives a body.
pub fn wait_for_responses() {
    let started = Instant::now();
    while SENDING.load(Ordering::SeqCst) > 0 && started.elapsed() < LONGEST_WAIT {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long `wait_for_responses()` waits.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

impl Body for Channel {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        wake: &mut Wake<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, io::Error>>> {
        self.0
            .poll_recv(wake)
            .map(|chunk| chunk.map(|chunk| chunk.map(Frame::data)))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

/// A whole response of `status` with a short JSON body, for one the Lua thread does
/// not answer.
fn plain(status: u16, message: &str) -> hyper::Response<Channel> {
    let (sender, receiver) = mpsc::channel(1);
    let _ = sender.try_send(Ok(Bytes::from(error_body(status, message, None, None))));
    hyper::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Channel::new(receiver))
        .expect("a fixed response is valid")
}

/// Why a body was not read whole.
enum Unread {
    TooLarge,
    Busy,
    /// The client sent nothing for `PATIENCE`, or broke off.
    Failed(String),
}

/// The body of `body`, read whole, if it is no larger than `LARGEST_BODY`, with its
/// bytes counted in `held`.
async fn whole(mut body: Incoming, held: &mut Held) -> std::result::Result<Bytes, Unread> {
    let mut bytes = Vec::new();
    loop {
        let next = std::future::poll_fn(|wake| Pin::new(&mut body).poll_frame(wake));
        let frame = match tokio::time::timeout(PATIENCE, next).await {
            Ok(Some(frame)) => frame.map_err(|error| Unread::Failed(error.to_string()))?,
            Ok(None) => return Ok(Bytes::from(bytes)),
            Err(_) => return Err(Unread::Failed("the client sent nothing for too long".to_string())),
        };
        if let Ok(data) = frame.into_data() {
            if bytes.len() + data.len() > LARGEST_BODY {
                return Err(Unread::TooLarge);
            }
            held.take(data.len()).map_err(|_| Unread::Busy)?;
            bytes.extend_from_slice(&data);
        }
    }
}

/// Answers `request` for server `server`, by handing it to a Lua thread.
async fn answer(server: usize, request: hyper::Request<Incoming>) -> Result<hyper::Response<Channel>, io::Error> {
    if server::stopping() {
        return Ok(plain(503, "the server is stopping"));
    }
    let received = Instant::now();
    let (parts, body) = request.into_parts();
    let mut held = Held::default();
    let body = match whole(body, &mut held).await {
        Ok(body) => body,
        Err(Unread::TooLarge) => {
            return Ok(plain(
                413,
                &format!("the body is larger than {} MB", LARGEST_BODY >> 20),
            ))
        }
        Err(Unread::Busy) => return Ok(plain(503, "the server is busy")),
        Err(Unread::Failed(message)) => return Ok(plain(400, &message)),
    };
    let (head, headed) = oneshot::channel();
    let (sender, receiver) = mpsc::channel(16);
    let request = Request {
        server,
        method: parts.method.as_str().to_string(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().unwrap_or_default().to_string(),
        headers: parts
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body,
        reply: Reply::new(head, sender),
        received,
        held,
    };
    if !addresses::send(request).await {
        return Ok(plain(503, "the server is stopping"));
    }
    let Ok(Head { status, headers }) = headed.await else {
        return Ok(plain(503, "the server stopped before it answered"));
    };
    let mut response = hyper::Response::builder().status(status);
    for (name, value) in headers {
        response = response.header(name, value);
    }
    Ok(response
        .body(Channel::new(receiver))
        .unwrap_or_else(|error| plain(500, &format!("the response is not valid: {error}"))))
}

/// The host and port of an address such as `http://:8080`, where no host is this
/// machine alone (`127.0.0.1`), `http://0.0.0.0:8080`, every interface, or
/// `http://127.0.0.1:0`, where port 0 is any free port.
pub fn bound_to(address: &str) -> Result<String> {
    let Some(rest) = address.strip_prefix("http://") else {
        bail!("\"{address}\" is not an address to serve, such as http://:8080");
    };
    let rest = rest.trim_end_matches('/');
    Ok(match rest.strip_prefix(':') {
        Some(port) => format!("127.0.0.1:{port}"),
        None => rest.to_string(),
    })
}

/// Listens on `address` for server `number`, and gives where it listens.
pub fn listen(number: usize, address: &str) -> Result<SocketAddr> {
    accept_on(number, &bound_to(address)?, address, move |stream| async move {
        // A response is several writes, which the system would hold back for the client's ACK.
        let _ = stream.set_nodelay(true);
        let service = service_fn(move |request| answer(number, request));
        let _ = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(PATIENCE)
            .serve_connection(TokioIo::new(stream), service)
            .await;
    })
}

/// Listens on `host` for server `number`, whose connections each run `serve` on a task of
/// their own, and gives where it listens. `address` is what the program called it.
pub fn accept_on<F>(
    number: usize,
    host: &str,
    address: &str,
    serve: impl Fn(tokio::net::TcpStream) -> F + Send + 'static,
) -> Result<SocketAddr>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(host).with_context(|| format!("cannot listen on {address}"))?;
    listener.set_nonblocking(true)?;
    let local = listener.local_addr()?;
    let runtime = server::runtime();
    let listener = {
        let _entered = runtime.enter();
        tokio::net::TcpListener::from_std(listener)?
    };
    let accepting = runtime.spawn(accept(listener, serve));
    ACCEPTING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((number, accepting.abort_handle()));
    Ok(local)
}

/// Standard output, kept for MCP replies, with standard output itself sent to standard
/// error from the first call on. What a program writes then cannot break a reply.
pub fn replies() -> Result<&'static Mutex<std::fs::File>> {
    use std::os::fd::FromRawFd;
    static REPLIES: OnceLock<Mutex<std::fs::File>> = OnceLock::new();
    if let Some(replies) = REPLIES.get() {
        return Ok(replies);
    }
    io::stdout().flush()?;
    // SAFETY: `dup()` and `dup2()` only make descriptors. The one `dup()` gives is new,
    // so the `File` is its only owner.
    let replies = unsafe {
        let replies = libc::dup(1);
        if replies < 0 || libc::dup2(2, 1) < 0 {
            bail!("cannot take standard output for MCP: {}", io::Error::last_os_error());
        }
        std::fs::File::from_raw_fd(replies)
    };
    Ok(REPLIES.get_or_init(|| Mutex::new(replies)))
}

/// Writes `reply`, an MCP message, as a line to `replies()`.
pub fn reply(reply: &str) -> io::Result<()> {
    let replies = replies().map_err(io::Error::other)?;
    let mut replies = replies.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    writeln!(replies, "{reply}")?;
    replies.flush()
}

/// Whether `stdio()` serves standard input.
static STDIO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a program serves MCP on standard input; see `stdio()`.
pub fn serving_stdio() -> bool {
    STDIO.load(Ordering::SeqCst)
}

/// Answers MCP messages on standard input, a line each, as requests to `path` of server
/// `number`, and writes each reply with `reply()`. The end of standard input stops
/// hawk.
pub fn stdio(number: usize, path: &str) -> Result<()> {
    use std::io::BufRead;
    let events = server::events();
    replies()?;
    STDIO.store(true, Ordering::SeqCst);
    let path = path.to_string();
    std::thread::Builder::new()
        .name("hawk-stdio".to_string())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let (head, _) = oneshot::channel();
                let (body, mut bodied) = mpsc::channel(4);
                let request = Request {
                    server: number,
                    method: "POST".to_string(),
                    path: path.clone(),
                    query: String::new(),
                    headers: Vec::new(),
                    body: Bytes::from(line),
                    reply: Reply::new(head, body),
                    received: Instant::now(),
                    held: Held::default(),
                };
                if events.send(Event::Request(request)).is_err() {
                    return;
                }
                let mut answer = Vec::new();
                while let Some(Ok(bytes)) = bodied.blocking_recv() {
                    answer.extend_from_slice(&bytes);
                }
                let answer = String::from_utf8_lossy(&answer);
                let answer = answer.trim_end();
                if !answer.is_empty() && reply(answer).is_err() {
                    break;
                }
            }
            server::stop();
        })?;
    Ok(())
}

/// The tasks that take the connections of each server, by its number.
static ACCEPTING: Mutex<Vec<(usize, tokio::task::AbortHandle)>> = Mutex::new(Vec::new());

/// Stops server `number` taking connections, which frees its address. Connections it
/// took go on.
pub fn close(number: usize) {
    let mut accepting = ACCEPTING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    accepting.retain(|(server, task)| {
        if *server == number {
            task.abort();
        }
        *server != number
    });
}

/// The connections served at once, which `MOST_CONNECTIONS` bounds.
fn connections() -> Arc<tokio::sync::Semaphore> {
    static CONNECTIONS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    CONNECTIONS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MOST_CONNECTIONS)))
        .clone()
}

/// Takes connections on `listener`, and runs `serve` with each on a task of its own.
async fn accept<F>(listener: tokio::net::TcpListener, serve: impl Fn(tokio::net::TcpStream) -> F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        let Ok(permit) = connections().acquire_owned().await else {
            return;
        };
        // A failure such as running out of file descriptors passes, so we wait a
        // moment and try again.
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        };
        let served = serve(stream);
        tokio::spawn(async move {
            served.await;
            drop(permit);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_host_is_this_machine_alone() {
        assert_eq!(bound_to("http://:8080").unwrap(), "127.0.0.1:8080");
        assert_eq!(bound_to("http://0.0.0.0:8080/").unwrap(), "0.0.0.0:8080");
        assert!(bound_to("tcp://:8080").is_err());
    }

    #[test]
    fn held_bytes_are_bounded_and_given_back() {
        let mut first = Held::default();
        first.take(HELD_MOST - 10).unwrap();
        let mut second = Held::default();
        assert!(second.take(11).is_err());
        drop(second);
        drop(first);
        let mut third = Held::default();
        third.take(HELD_MOST).unwrap();
    }
}
