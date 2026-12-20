//! The runtime that keeps hawk up after its program, while the program serves: what
//! wakes the thread that runs Lua, and the threads that wait on the network and on
//! time to wake it. They are tasks of one runtime, `runtime()`, so that many wait on few
//! threads.
//!
//! Glossary:
//!   event    something for the Lua thread to do, sent over one channel: a request,
//!            a timer that is due, or the stop that Ctrl-C asks for
//!   timer    a function that `every()` runs at an interval, e.g. `every("5m", f)`
//!
//! NOTE: Lua runs on one thread, so events are handled one at a time, in the order
//! they come. A long handler holds up those after it.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::task::AbortHandle;

use crate::{http, sql, wire};

/// Something for the Lua thread to do.
pub enum Event {
    Request(http::Request),
    /// A request over hawk's own protocol.
    Peer(Box<wire::server::Peer>),
    /// Messages from a client that speaks SQL.
    Sql(Box<sql::server::Batch>),
    /// How far a follower of a store served here has got.
    Position(wire::server::Position),
    /// Transactions of a store that the program follows.
    Followed(Box<wire::follow::Followed>),
    /// What a mirror of the program has from its primary.
    Mirrored(Box<wire::mirror::Mirrored>),
    /// A commit that was waiting is confirmed by enough mirrors.
    Confirmed,
    /// A sync that `readers::begin_sync()` began has ended.
    Synced,
    /// The timer of this number is due.
    Tick(usize),
    /// Ctrl-C or SIGTERM: take no more requests and end.
    Stop,
}

struct Channel {
    sender: Sender<Event>,
    receiver: Option<Receiver<Event>>,
}

static CHANNEL: Mutex<Option<Channel>> = Mutex::new(None);

/// Whether a stop has been asked for, so that requests that come after are refused.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The sender of events, made with its channel the first time something serves. The
/// first Ctrl-C then sends `Event::Stop`.
pub fn events() -> Sender<Event> {
    let mut channel = CHANNEL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let channel = channel.get_or_insert_with(|| {
        let (sender, receiver) = mpsc::channel();
        let stop = Mutex::new(sender.clone());
        crate::interrupt::on_interrupt(Box::new(move || {
            STOPPING.store(true, Ordering::SeqCst);
            let _ = stop
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .send(Event::Stop);
        }));
        Channel {
            sender,
            receiver: Some(receiver),
        }
    });
    channel.sender.clone()
}

/// The receiver of events, if something serves. It is given once.
pub fn take_events() -> Option<Receiver<Event>> {
    CHANNEL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_mut()
        .and_then(|channel| channel.receiver.take())
}

/// Whether a stop has been asked for.
pub fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// The runtime that the network threads run on.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("hawk-net")
            .enable_all()
            .build()
            .expect("the network runtime starts")
    })
}

/// How often `wait()` looks for a cancelled entry of the REPL.
const WOKEN: Duration = Duration::from_millis(100);

/// Waits for `work` on this thread, until it ends or `io::check()` fails.
///
/// NOTE: a task of the runtime cannot call it.
pub fn wait<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    runtime().block_on(async {
        let mut work = std::pin::pin!(work);
        loop {
            match tokio::time::timeout(WOKEN, &mut work).await {
                Ok(outcome) => return outcome,
                Err(_) => crate::io::check()?,
            }
        }
    })
}

/// Starts timer `number`, which is due every `interval`. A tick that comes while the
/// one before is still waiting or running is left out, so runs never pile up. The
/// flag it gives is set while a tick waits or runs, and the Lua thread clears it once
/// it has run the timer. The handle ends the timer.
pub fn every(number: usize, interval: Duration) -> (Arc<AtomicBool>, AbortHandle) {
    let pending = Arc::new(AtomicBool::new(false));
    let events = events();
    let waiting = pending.clone();
    let timer = runtime().spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            if stopping() {
                return;
            }
            if !waiting.swap(true, Ordering::SeqCst) && events.send(Event::Tick(number)).is_err() {
                return;
            }
        }
    });
    (pending, timer.abort_handle())
}

/// The interval that `text` gives, e.g. `500ms`, `30s`, `5m`, `1h` or `1d`.
pub fn interval(text: &str) -> Result<Duration> {
    let text = text.trim();
    let split = text
        .find(|letter: char| !letter.is_ascii_digit() && letter != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let Ok(number) = number.parse::<f64>() else {
        bail!("\"{text}\" is not an interval such as 500ms, 30s, 5m, 1h or 1d");
    };
    let seconds = match unit.trim() {
        "ms" => number / 1000.0,
        "s" | "" => number,
        "m" => number * 60.0,
        "h" => number * 3600.0,
        "d" => number * 86400.0,
        _ => bail!("\"{text}\" is not an interval such as 500ms, 30s, 5m, 1h or 1d"),
    };
    if !(seconds > 0.0 && seconds.is_finite()) {
        bail!("an interval is more than nothing, not \"{text}\"");
    }
    Ok(Duration::from_secs_f64(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_are_read_with_their_units() {
        assert_eq!(interval("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(interval("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(interval("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(interval("1.5h").unwrap(), Duration::from_secs(5400));
        assert_eq!(interval("2").unwrap(), Duration::from_secs(2));
        assert!(interval("0s").is_err());
        assert!(interval("5 weeks").is_err());
    }
}
