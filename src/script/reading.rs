//! The threads that answer what only reads. Each has tables and bound statements of its own,
//! over what `store::published` gives; see `crate::readers`.

use std::collections::HashMap;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Once};

use super::model::{Limits, CANCELLED};
use super::plan::Session;
use super::sql::Offered;
use crate::readers::{self, Job, Shown};
use crate::server::{self, Event};
use crate::sql::server::Batch;
use crate::store::published::{Published, Reading};
use crate::wire::server::Peer;
use crate::wire::Request;

/// The stack of a reader, as deep as that of the program's thread, as a plan is lowered by
/// recursion.
const STACK: usize = 8 << 20;

/// Starts the threads, one for each core, the first time it is called.
pub(super) fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        for number in 0..crate::format::cores() {
            let thread = std::thread::Builder::new()
                .name(format!("hawk-read-{number}"))
                .stack_size(STACK);
            thread.spawn(read).expect("a reader starts");
        }
    });
}

fn read() {
    // Stopping a statement of this thread stops no other.
    crate::io::Stopper::default().obey();
    let session = Rc::new(Session::rust(None));
    // By the number of the `Shown` each is of.
    let mut sql: HashMap<u64, (Offered, Reading)> = HashMap::new();
    let mut peers: HashMap<u64, Reading> = HashMap::new();
    let wake = Arc::new(Condvar::new());
    loop {
        let (shown, job) = readers::next(&wake);
        // A batch goes with the panic, which closes its connection.
        let ran = catch_unwind(AssertUnwindSafe(|| match job {
            Job::Sql(asked) => batch(&session, &mut sql, &shown, asked),
            Job::Get(published, peer) => get(&session, peers.entry(shown.number).or_default(), &published, *peer),
        }));
        if ran.is_err() {
            sql.remove(&shown.number);
            peers.remove(&shown.number);
        }
    }
}

/// Answers `batch`, or sends it on to the program's thread.
fn batch(session: &Rc<Session>, stores: &mut HashMap<u64, (Offered, Reading)>, shown: &Shown, batch: Box<Batch>) {
    let Some(published) = shown.published() else {
        let _ = server::events().send(Event::Sql(batch));
        return;
    };
    let (offered, reading) = stores.entry(shown.number).or_insert_with(|| {
        let reading = Reading::default();
        let limits = Limits {
            timeout: shown.timeout,
            memory: shown.memory,
        };
        (Offered::of(&shown.name, reading.store.clone(), limits), reading)
    });
    reading.of(&published, |_| match offered.reads(&batch) {
        true => offered.answer(session, *batch).send(),
        false => {
            let _ = server::events().send(Event::Sql(batch));
        }
    });
}

/// Answers `peer`, a `Request::Get`.
fn get(session: &Rc<Session>, reading: &mut Reading, published: &Published, peer: Peer) {
    let mut reply = peer.reply;
    let Request::Get { table, key } = peer.request else {
        unreachable!("a reader is given no other request");
    };
    if reply.cancel.cancelled() {
        return super::peer::conclude(reply, Err(anyhow::anyhow!(CANCELLED)));
    }
    let frames = &mut reply.frames;
    let ran = catch_unwind(AssertUnwindSafe(|| {
        reading.of(published, |store| super::peer::get(store, session, &table, key, frames))
    }));
    match ran {
        Ok(outcome) => super::peer::conclude(reply, outcome),
        Err(panic) => {
            super::peer::conclude(reply, Err(anyhow::anyhow!("the server failed")));
            resume_unwind(panic);
        }
    }
}
