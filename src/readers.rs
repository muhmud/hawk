//! What only reads, on its way from the network to the threads that answer it from published
//! versions of a store; see `store::published`. The threads are `script::reading`'s.
//!
//! Glossary:
//!   shown    a store as the readers have it: what was last published of it
//!   stale    of a store that changed since it was last published. After a commit it is
//!            published at once only if it was read since the time before, as a write has to
//!            copy each page that is published. A stale store is read on the program's
//!            thread, until the next read or a quiet moment has it published
//!   job      a batch of SQL, or a peer's request for a row
//!   refused  a batch that a reader cannot answer, e.g. one that writes or that reads the
//!            catalog. It goes on to the program's thread, which answers every batch

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::sql::connection::lock;
use crate::sql::server::{Batch, Ending};
use crate::store::published::Published;
use crate::store::Store;
use crate::wire::server::Peer;
use crate::wire::Request;

/// See the glossary.
pub struct Shown {
    /// Its own number, by which a reader knows what it made for the store.
    pub number: u64,
    pub name: String,
    /// The limits of a batch.
    pub timeout: Duration,
    pub memory: usize,
    /// None if it is stale, or may not be read by other threads.
    published: Mutex<Option<Arc<Published>>>,
    /// Whether a client has read it since it was last published.
    read: AtomicBool,
}

/// See the glossary.
pub enum Job {
    Sql(Box<Batch>),
    /// A `Request::Get` of a table that `Published` has. The version is the one that there
    /// was when the request came, so the answer shows no write that the peer sent after it.
    Get(Arc<Published>, Box<Peer>),
}

#[derive(Default)]
struct Readers {
    open: bool,
    /// By the number of the server, then by the name that clients connect to.
    shown: Option<HashMap<usize, HashMap<String, Arc<Shown>>>>,
    waiting: VecDeque<(Arc<Shown>, Job)>,
    /// What wakes each reader that has nothing to do. The last to finish is woken first, as
    /// the processor still has what it used in its cache.
    idle: Vec<Arc<Condvar>>,
}

static READERS: Mutex<Readers> = Mutex::new(Readers {
    open: false,
    shown: None,
    waiting: VecDeque::new(),
    idle: Vec::new(),
});

impl Readers {
    /// The store that clients of the server numbered `server` call `name`.
    fn shown(&self, server: usize, name: &str) -> Option<Arc<Shown>> {
        let stores = self.shown.as_ref()?.get(&server)?;
        stores.get(name).filter(|_| self.open).cloned()
    }
}

/// Queues `job` and wakes a reader.
fn give(mut readers: MutexGuard<'static, Readers>, shown: Arc<Shown>, job: Job) {
    readers.waiting.push_back((shown, job));
    let wake = readers.idle.pop();
    drop(readers);
    if let Some(wake) = wake {
        wake.notify_one();
    }
}

fn readers() -> MutexGuard<'static, Readers> {
    READERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shown {
    pub fn new(name: &str, timeout: Duration, memory: usize) -> Arc<Shown> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Arc::new(Shown {
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            timeout,
            memory,
            published: Mutex::new(None),
            read: AtomicBool::new(false),
        })
    }

    /// What was last published, unless it is stale or may not be read by other threads.
    pub fn published(&self) -> Option<Arc<Published>> {
        self.published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Publishes `store` as it is now, or leaves it stale if it was not read and `always` is
    /// false. Gives whether it is stale.
    fn publish(&self, store: &Store, always: bool) -> bool {
        let last = self.published();
        let mut published = store.publish(last.as_ref());
        let same = match (&last, &published) {
            (Some(last), Some(published)) => Arc::ptr_eq(last, published),
            (None, None) => true,
            _ => false,
        };
        if same {
            return false;
        }
        let stale = !self.read.swap(false, Ordering::SeqCst) && !always && published.is_some();
        if stale {
            published = None;
        }
        *self.published.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = published;
        stale
    }
}

/// A store that the program's thread publishes, with the number of the server it is shown by.
type Publishing = (usize, Rc<Store>, Arc<Shown>);

thread_local! {
    static PUBLISHED: RefCell<Vec<Publishing>> = const { RefCell::new(Vec::new()) };
    static STALE: Cell<bool> = const { Cell::new(false) };
}

/// Syncs the logs, then publishes the stores that are shown, or leaves them stale.
///
/// NOTE: call it in place of `log::sync_pending()` before a client is told of a commit, so
/// that the client does not read from before it.
pub fn synced() -> std::io::Result<()> {
    publish(false)
}

/// Whether a store of this thread is stale.
pub fn stale() -> bool {
    STALE.get()
}

/// Syncs the logs, then publishes the stores that are stale.
pub fn refresh() -> std::io::Result<()> {
    STALE.set(false);
    publish(true)
}

fn publish(always: bool) -> std::io::Result<()> {
    crate::store::log::sync_pending()?;
    PUBLISHED.with_borrow(|stores| {
        for (_, store, shown) in stores {
            if shown.publish(store, always) {
                STALE.set(true);
            }
        }
    });
    Ok(())
}

/// Has the readers answer for `store`, which this thread writes, as `shown` by the server
/// numbered `server`.
pub fn show(server: usize, store: Rc<Store>, shown: Arc<Shown>) {
    PUBLISHED.with_borrow_mut(|stores| {
        stores.retain(|(of, _, known)| (*of, &known.name) != (server, &shown.name));
        stores.push((server, store, shown.clone()));
    });
    let mut readers = readers();
    let servers = readers.shown.get_or_insert_default();
    servers.entry(server).or_default().insert(shown.name.clone(), shown);
}

/// Ends what `show()` began for every store of the server.
pub fn hide(server: usize) {
    PUBLISHED.with_borrow_mut(|stores| stores.retain(|(of, _, _)| *of != server));
    if let Some(servers) = &mut readers().shown {
        servers.remove(&server);
    }
}

/// Lets batches through to the readers, or no more of them.
///
/// NOTE: they are let through only while the program's thread publishes each commit before
/// it says that it is made, so that a client reads its own writes.
pub fn open(open: bool) {
    readers().open = open;
}

/// Gives `batch` to the readers, or back if it is not for them. Answers the hello of a
/// client whose store is shown, so that it connects while the program is busy.
pub fn offer(mut batch: Batch) -> Option<Batch> {
    let hello = batch.ending == Ending::Hello;
    if !hello && !lock(&batch.connection).may_read(&batch.messages) {
        return Some(batch);
    }
    let readers = readers();
    let Some(shown) = readers.shown(batch.server, &batch.database) else {
        return Some(batch);
    };
    if hello {
        drop(readers);
        batch.reply.ready(b'I');
        batch.reply.send();
        return None;
    }
    shown.read.store(true, Ordering::SeqCst);
    if shown.published().is_none() {
        return Some(batch);
    }
    give(readers, shown, Job::Sql(Box::new(batch)));
    None
}

/// Gives `peer` to the readers, or back if it is not for them. Answers the hello of a peer
/// whose store is shown, as `offer()` does.
pub fn offer_peer(mut peer: Peer) -> Option<Peer> {
    let table = match &peer.request {
        Request::Hello { .. } => None,
        Request::Get { table, .. } => Some(table),
        _ => return Some(peer),
    };
    let readers = readers();
    let Some(shown) = readers.shown(peer.server, &peer.store) else {
        return Some(peer);
    };
    let Some(table) = table else {
        drop(readers);
        if let Err(error) = peer.reply.frames.values(&[]) {
            peer.reply.frames.fail(&error.to_string());
        }
        peer.reply.send();
        return None;
    };
    shown.read.store(true, Ordering::SeqCst);
    match shown.published().filter(|published| published.has(table)) {
        Some(published) => {
            give(readers, shown, Job::Get(published, Box::new(peer)));
            None
        }
        None => Some(peer),
    }
}

/// The next job for the reader that `wake` wakes, which waits until there is one.
pub fn next(wake: &Arc<Condvar>) -> (Arc<Shown>, Job) {
    let mut readers = readers();
    loop {
        if let Some(next) = readers.waiting.pop_front() {
            return next;
        }
        readers.idle.push(wake.clone());
        readers = wake.wait(readers).unwrap_or_else(|poisoned| poisoned.into_inner());
        // A wait may end by itself.
        readers.idle.retain(|idle| !Arc::ptr_eq(idle, wake));
    }
}
