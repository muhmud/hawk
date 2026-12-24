//! Reads rows that arrive on a socket, for an input such as `tcp://0.0.0.0:9000` or
//! `unix:///run/hawk.sock`.
//!
//! Any number of connections may send at once. Their data is merged a line at a time, so
//! each row must be one line. The input ends when `connections` of them have come and
//! gone, or at Ctrl-C, and until then it waits for more.

use std::fmt;
use std::io::{self, BufRead, BufReader, Read};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};

/// Where a listening input waits for connections.
#[derive(Clone, Debug, PartialEq)]
pub enum Address {
    /// A host and port, e.g. `127.0.0.1:9000`.
    Tcp(String),
    Unix(PathBuf),
}

impl Address {
    /// The address that an input name stands for, if it is one: `tcp://host:port`, where
    /// no host means this machine alone (`127.0.0.1`), or `unix://path`.
    /// `tcp://0.0.0.0:port` listens on every interface.
    pub fn named(name: &str) -> Option<Address> {
        if let Some(address) = name.strip_prefix("tcp://") {
            return Some(Address::Tcp(match address.strip_prefix(':') {
                Some(port) => format!("127.0.0.1:{port}"),
                None => address.to_string(),
            }));
        }
        name.strip_prefix("unix://")
            .map(|path| Address::Unix(PathBuf::from(path)))
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Tcp(address) => write!(f, "tcp://{address}"),
            Address::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

/// What the threads of a listener send to its reader.
enum Sent {
    /// A whole line with its line break.
    Line(Vec<u8>),
    /// A connection has sent all it had.
    Closed,
    /// Ctrl-C was pressed, so the input ends here.
    Stop,
}

/// Whether any input is a listener. Sinks then write each row as it is made; see
/// `live()`.
static LIVE: AtomicBool = AtomicBool::new(false);

/// Whether rows are arriving over time, so that a sink should not hold written rows in
/// a buffer.
pub fn live() -> bool {
    LIVE.load(Ordering::Relaxed)
}

/// Notes that rows are arriving over time, as they are for a live stream; see `live()`.
pub fn arriving() {
    LIVE.store(true, Ordering::Relaxed);
}

/// Ends the listener that `stop` reaches at the first Ctrl-C or SIGTERM, so that the
/// program finishes with the rows it has; see `interrupt`.
fn stop_at_interrupt(stop: Sender<Sent>) {
    let stop = Mutex::new(stop);
    crate::interrupt::on_interrupt(Box::new(move || {
        let _ = stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(Sent::Stop);
    }));
}

/// Sends each line of `connection` to the reader. With `header`, the first line of every
/// connection is a header row, and only the first to arrive is sent.
fn forward(connection: impl Read, lines: Sender<Sent>, header: Option<Arc<AtomicBool>>) {
    let mut reader = BufReader::new(connection);
    let mut first = true;
    loop {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => {
                let _ = lines.send(Sent::Closed);
                return;
            }
            Ok(_) => {}
        }
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        let repeated = first && header.as_ref().is_some_and(|sent| sent.swap(true, Ordering::SeqCst));
        first = false;
        if !repeated && lines.send(Sent::Line(line)).is_err() {
            return;
        }
    }
}

/// The lines that a listener's connections sent, as one input.
struct Lines {
    received: Receiver<Sent>,
    /// The line being handed out, and how much of it has been.
    line: Vec<u8>,
    taken: usize,
    /// How many more connections are to close before the input ends, if it is limited.
    remaining: Option<u64>,
    /// A socket file to remove when the input ends.
    socket: Option<PathBuf>,
}

impl Read for Lines {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.taken == self.line.len() {
            if self.remaining == Some(0) {
                return Ok(0);
            }
            let sent = match self.received.try_recv() {
                Ok(sent) => Ok(sent),
                Err(TryRecvError::Empty) => {
                    crate::live::idle()?;
                    self.received.recv()
                }
                Err(TryRecvError::Disconnected) => Err(RecvError),
            };
            match sent {
                Ok(Sent::Line(line)) => (self.line, self.taken) = (line, 0),
                Ok(Sent::Closed) => self.remaining = self.remaining.map(|remaining| remaining - 1),
                Ok(Sent::Stop) | Err(_) => self.remaining = Some(0),
            }
        }
        let count = buffer.len().min(self.line.len() - self.taken);
        buffer[..count].copy_from_slice(&self.line[self.taken..self.taken + count]);
        self.taken += count;
        Ok(count)
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// Passes each connection that `accept` gives to `serve` while `wanted` allows another,
/// given how many were taken.
///
/// NOTE: after a failure to accept, such as running out of file descriptors, it waits
/// 100 ms before trying again.
fn accept_each(
    mut accept: impl FnMut() -> io::Result<Box<dyn Read + Send>>,
    wanted: impl Fn(u64) -> bool,
    mut serve: impl FnMut(Box<dyn Read + Send>),
) {
    let mut accepted = 0;
    while wanted(accepted) {
        match accept() {
            Ok(connection) => {
                serve(connection);
                accepted += 1;
            }
            Err(_) => thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
}

/// Starts listening at `address` and returns what its connections send. `header` says
/// whether each connection starts with a header row. The input ends once `connections`
/// of them have closed, and without a limit only at Ctrl-C.
pub fn open(address: &Address, header: bool, connections: Option<u64>) -> Result<Box<dyn Read>> {
    let (lines, received) = mpsc::channel();
    let header = header.then(|| Arc::new(AtomicBool::new(false)));
    let failed = || format!("cannot listen on {address}");
    let serve = move |connection: Box<dyn Read + Send>, lines: &Sender<Sent>| {
        let (lines, header) = (lines.clone(), header.clone());
        thread::spawn(move || forward(connection, lines, header));
    };
    let wanted = move |accepted: u64| connections.is_none_or(|limit| accepted < limit);
    let accepting = lines.clone();
    let socket = match address {
        Address::Tcp(host) => {
            let listener = TcpListener::bind(host).with_context(failed)?;
            let bound = listener.local_addr().with_context(failed)?;
            eprintln!("hawk: listening on tcp://{bound}");
            thread::spawn(move || {
                accept_each(
                    || Ok(Box::new(listener.accept()?.0) as Box<dyn Read + Send>),
                    wanted,
                    |connection| serve(connection, &accepting),
                )
            });
            None
        }
        Address::Unix(path) => {
            let listener = UnixListener::bind(path).with_context(failed)?;
            eprintln!("hawk: listening on {address}");
            thread::spawn(move || {
                accept_each(
                    || Ok(Box::new(listener.accept()?.0) as Box<dyn Read + Send>),
                    wanted,
                    |connection| serve(connection, &accepting),
                )
            });
            Some(path.clone())
        }
    };
    LIVE.store(true, Ordering::Relaxed);
    stop_at_interrupt(lines);
    Ok(Box::new(Lines {
        received,
        line: Vec::new(),
        taken: 0,
        remaining: connections,
        socket,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_host_is_this_machine_alone() {
        assert!(matches!(Address::named("tcp://:9000"), Some(Address::Tcp(host)) if host == "127.0.0.1:9000"));
        assert!(matches!(Address::named("tcp://0.0.0.0:9000"), Some(Address::Tcp(host)) if host == "0.0.0.0:9000"));
    }
}
