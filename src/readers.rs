//! What only reads, on its way from the network to the threads that answer it from published
//! versions of a store; see `store::published`. The threads are `script::reading`'s.
//!
//! Glossary:
//!   shown    a store as the readers have it: what was last published of it
//!   stale    of a store that changed since it was last published. After a commit it is
//!            published at once only if it was read since the time before, as a write has to
//!            copy each page that is published. A stale store is read on the program's
//!            thread, until the next read or a quiet moment has it published
//!   job      a batch of SQL, or a peer's request for a row or to run a program
//!   refused  a batch or a program that a reader cannot answer, e.g. one that writes or a batch
//!            that reads the catalog. It goes on to the program's thread, which answers all

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::sql::connection::lock;
use crate::sql::server::{Batch, Ending};
use crate::store::published::Published;
use crate::store::{log, Store};
use crate::wire::line::Line;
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
    /// The texts of the programs that were refused, which go to the program's thread at once,
    /// and their bytes.
    refused: Mutex<(HashSet<Arc<str>>, usize)>,
}

/// The bytes of text at which the programs of `Shown::refused` are all forgotten.
const MOST_REFUSED: usize = 1 << 20;

/// See the glossary.
pub enum Job {
    Sql(Box<Batch>),
    /// A `Request::Get` of a table that `Published` has. The version is the one that there
    /// was when the request came, so the answer shows no write that the peer sent after it.
    Get(Arc<Published>, Box<Peer>),
    /// A `Request::Run`, with the version as for `Get`. The line is told once it has run.
    Run(Arc<Published>, Box<Peer>, Arc<Line>),
}

/// What `offer_peer()` did with a request.
pub enum Taken {
    /// It is a program, which may be refused.
    Program,
    /// It only reads.
    Read,
    /// It is not for the readers.
    No(Box<Peer>),
}

#[derive(Default)]
struct Readers {
    open: bool,
    /// By the number of the server, then by the name that clients connect to.
    shown: Option<HashMap<usize, HashMap<String, Arc<Shown>>>>,
    waiting: VecDeque<(Arc<Shown>, Job)>,
    /// How many jobs wait or are being done.
    jobs: usize,
    /// What wakes each reader that has nothing to do. The last to finish is woken first, as
    /// the processor still has what it used in its cache.
    idle: Vec<Arc<Condvar>>,
}

static READERS: Mutex<Readers> = Mutex::new(Readers {
    open: false,
    shown: None,
    waiting: VecDeque::new(),
    jobs: 0,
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
    readers.jobs += 1;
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
            refused: Mutex::default(),
        })
    }

    /// What was last published, unless it is stale or may not be read by other threads.
    pub fn published(&self) -> Option<Arc<Published>> {
        self.published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Has the program `text` go to the program's thread from now on.
    pub fn refuse(&self, text: &Arc<str>) {
        let mut refused = self.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (texts, bytes) = &mut *refused;
        *bytes += text.len();
        if *bytes > MOST_REFUSED {
            texts.clear();
            *bytes = text.len();
        }
        texts.insert(text.clone());
    }

    fn refuses(&self, text: &str) -> bool {
        let refused = self.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        refused.0.contains(text)
    }

    /// What is to be published of `store` as it is now, which is none to leave it stale if it
    /// was not read and `always` is false. Gives nothing if that is what was last published.
    fn next(&self, store: &Store, always: bool) -> Option<Next> {
        let last = self.published();
        let mut published = store.publish(last.as_ref());
        let same = match (&last, &published) {
            (Some(last), Some(published)) => Arc::ptr_eq(last, published),
            (None, None) => true,
            _ => false,
        };
        if same {
            return None;
        }
        let stale = !self.read.swap(false, Ordering::SeqCst) && !always && published.is_some();
        if stale {
            published = None;
        }
        Some(Next { published, stale })
    }

    fn publish(&self, next: Next) {
        *self.published.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = next.published;
        if next.stale {
            STALE.set(true);
        }
    }
}

/// What is to be published of a store.
struct Next {
    published: Option<Arc<Published>>,
    stale: bool,
}

/// A store that the program's thread publishes, with the number of the server it is shown by.
type Publishing = (usize, Rc<Store>, Arc<Shown>);

thread_local! {
    static PUBLISHED: RefCell<Vec<Publishing>> = const { RefCell::new(Vec::new()) };
    static STALE: Cell<bool> = const { Cell::new(false) };
    /// What `begin_sync()` left to publish.
    static NEXT: RefCell<Vec<(Arc<Shown>, Next)>> = const { RefCell::new(Vec::new()) };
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
    log::sync_pending()?;
    // What a sync left to publish is older.
    NEXT.take();
    take(always).into_iter().for_each(|(shown, next)| shown.publish(next));
    Ok(())
}

/// What is to be published of each store that is shown.
fn take(always: bool) -> Vec<(Arc<Shown>, Next)> {
    PUBLISHED.with_borrow(|stores| {
        let next = |(_, store, shown): &Publishing| Some((shown.clone(), shown.next(store, always)?));
        stores.iter().filter_map(next).collect()
    })
}

/// Begins to sync the logs, as `log::begin_sync()` does, and leaves the stores as they are now
/// to be published by `end_sync()`.
pub fn begin_sync(then: impl FnOnce() + Send + 'static) -> Option<Arc<log::Syncing>> {
    let syncing = log::begin_sync(then)?;
    NEXT.set(take(false));
    Some(syncing)
}

/// Waits until `syncing` has ended, publishes what it has synced, and gives how it went.
///
/// NOTE: a commit made since `begin_sync()` is not published, so no client may be told of it.
pub fn end_sync(syncing: &log::Syncing) -> std::io::Result<()> {
    let next = NEXT.take();
    log::end_sync(syncing)?;
    next.into_iter().for_each(|(shown, next)| shown.publish(next));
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

/// Gives `peer`, a request of `line`, to the readers, if it is for them. Answers the hello of
/// a peer whose store is shown, as `offer()` does.
pub fn offer_peer(mut peer: Box<Peer>, line: &Arc<Line>) -> Taken {
    if !matches!(
        peer.request,
        Request::Hello { .. } | Request::Get { .. } | Request::Run { prepare: None, .. }
    ) {
        return Taken::No(peer);
    }
    let readers = readers();
    let Some(shown) = readers.shown(peer.server, &peer.store) else {
        return Taken::No(peer);
    };
    if let Request::Hello { .. } = peer.request {
        drop(readers);
        if let Err(error) = peer.reply.frames.values(&[]) {
            peer.reply.frames.fail(&error.to_string());
        }
        peer.reply.send();
        return Taken::Read;
    }
    if matches!(&peer.request, Request::Run { program, .. } if shown.refuses(program.text())) {
        return Taken::No(peer);
    }
    shown.read.store(true, Ordering::SeqCst);
    let Some(published) = shown.published() else {
        return Taken::No(peer);
    };
    match &peer.request {
        Request::Get { table, .. } if published.has(table) => {
            give(readers, shown, Job::Get(published, peer));
            Taken::Read
        }
        Request::Run { .. } if published.whole() => {
            give(readers, shown, Job::Run(published, peer, line.clone()));
            Taken::Program
        }
        _ => Taken::No(peer),
    }
}

/// Says that a job is done, and sent on if it was refused.
pub fn done() {
    readers().jobs -= 1;
}

/// Whether a job may still be refused.
pub fn busy() -> bool {
    readers().jobs > 0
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
