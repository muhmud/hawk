//! The runtime that keeps hawk up after its program, while the program serves: what
//! wakes the thread that runs Lua, and the threads that wait on the network and on
//! time to wake it. They are tasks of one runtime, `runtime()`, so that many wait on few
//! threads.
//!
//! Glossary:
//!   event    something for a Lua thread to do, sent over its channel: a request,
//!            a timer that is due, or the stop that Ctrl-C asks for
//!   lane     a thread that runs Lua, as the threads that send it events know it
//!   up       of a program whose every part has run to its end, so that all it serves is
//!            known
//!   timer    a function that `every()` runs at an interval, e.g. `every("5m", f)`
//!
//! NOTE: a Lua runs on one thread, so its events are handled one at a time, in the order
//! they come. A long handler holds up those after it.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::task::AbortHandle;

use crate::{http, sql, wire};

/// Something for a Lua thread to do.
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
    /// Another Lua has made a commit that this one has something to do for; see
    /// `shared::committed()`.
    Committed(Left),
    /// A request waits for a free Lua of this one's crew; see `addresses`.
    Waiting,
    /// No Lua of the program has anything left to do.
    End,
    /// A sync that `readers::begin_sync()` began has ended.
    Synced,
    /// The timer of this number is due.
    Tick(usize),
    /// Ctrl-C or SIGTERM: take no more requests and end.
    Stop,
}

/// See the glossary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Lane(usize);

struct Channel {
    lane: Lane,
    sender: Sender<Event>,
    receiver: Option<Receiver<Event>>,
}

static CHANNELS: Mutex<Vec<Channel>> = Mutex::new(Vec::new());

fn channels() -> MutexGuard<'static, Vec<Channel>> {
    CHANNELS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The lane of this thread.
pub fn lane() -> Lane {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static LANE: Lane = Lane(NEXT.fetch_add(1, Ordering::Relaxed));
    }
    LANE.with(|lane| *lane)
}

impl Lane {
    /// Gives `event` to the lane, which has called `events()`. Gives whether the lane
    /// takes it.
    pub fn send(self, event: Event) -> bool {
        let channels = channels();
        let channel = channels.iter().find(|channel| channel.lane == self);
        channel.is_some_and(|channel| channel.sender.send(event).is_ok())
    }
}

/// Whether a stop has been asked for, so that requests that come after are refused.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The sender of the events of this thread, which runs Lua. It is made with its channel the
/// first time something serves. The first Ctrl-C then sends `Event::Stop`.
pub fn events() -> Sender<Event> {
    static STOPS: Once = Once::new();
    STOPS.call_once(|| {
        crate::interrupt::on_interrupt(Box::new(|| {
            STOPPING.store(true, Ordering::SeqCst);
            stop();
        }));
    });
    let (lane, mut channels) = (lane(), channels());
    if let Some(channel) = channels.iter().find(|channel| channel.lane == lane) {
        return channel.sender.clone();
    }
    let (sender, receiver) = mpsc::channel();
    channels.push(Channel {
        lane,
        sender: sender.clone(),
        receiver: Some(receiver),
    });
    sender
}

/// What a Lua of a program that has several has left to do: to run its part and answer events
/// until a stop, or to take the commits of another. Once nothing is left anywhere, every lane
/// is sent `Event::End`.
pub struct Left(());

static LEFT: AtomicUsize = AtomicUsize::new(0);

impl Left {
    pub fn new() -> Left {
        LEFT.fetch_add(1, Ordering::SeqCst);
        Left(())
    }
}

impl Default for Left {
    fn default() -> Left {
        Left::new()
    }
}

impl Drop for Left {
    fn drop(&mut self) {
        if LEFT.fetch_sub(1, Ordering::SeqCst) == 1 {
            send_all(|| Event::End);
        }
    }
}

/// Whether the program is up; see the glossary.
fn ups() -> &'static tokio::sync::watch::Sender<bool> {
    static UP: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();
    UP.get_or_init(|| tokio::sync::watch::Sender::new(true))
}

/// Says that the program is up, or that a part of it has yet to run.
pub fn set_up(up: bool) {
    ups().send_replace(up);
}

pub fn is_up() -> bool {
    *ups().borrow()
}

/// Waits until the program is up.
pub async fn up() {
    let _ = ups().subscribe().wait_for(|up| *up).await;
}

/// The receiver of the events of this thread, if something serves. It is given once.
pub fn take_events() -> Option<Receiver<Event>> {
    let (lane, mut channels) = (lane(), channels());
    let channel = channels.iter_mut().find(|channel| channel.lane == lane)?;
    channel.receiver.take()
}

/// Sends every lane `Event::Stop`.
pub fn stop() {
    send_all(|| Event::Stop);
}

fn send_all(event: impl Fn() -> Event) {
    for channel in channels().iter() {
        let _ = channel.sender.send(event());
    }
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
