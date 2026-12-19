//! The threads that answer what only reads. Each has tables, bound statements and a Lua of its
//! own, over what `store::published` gives; see `crate::readers`.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Once};

use super::model::{Limits, CANCELLED};
use super::peer;
use super::plan::Session;
use super::sql::Offered;
use mlua::Lua;

use crate::readers::{self, Job, Shown};
use crate::server::{self, Event};
use crate::sql::server::Batch;
use crate::store::published::{Published, Reading};
use crate::wire::server::{Peer, Reply};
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
    let mut peers: HashMap<u64, (peer::Offered, Reading)> = HashMap::new();
    let lua = OnceCell::new();
    let wake = Arc::new(Condvar::new());
    loop {
        let (shown, job) = readers::next(&wake);
        // A batch goes with the panic, which closes its connection.
        let ran = catch_unwind(AssertUnwindSafe(|| match job {
            Job::Sql(asked) => batch(&session, &mut sql, &shown, asked),
            Job::Get(published, peer) => get(&session, &mut offered(&mut peers, &shown).1, &published, *peer),
            Job::Run(published, peer, line) => {
                let lua = lua.get_or_init(super::reader);
                let stores = offered(&mut peers, &shown);
                let mut ran = catch_unwind(AssertUnwindSafe(|| {
                    run(lua, &session, stores, &shown, &published, peer)
                }));
                // A program that panics is not run again.
                line.ran(ran.as_mut().ok().and_then(Option::take));
                if let Err(panic) = ran {
                    resume_unwind(panic);
                }
            }
        }));
        if ran.is_err() {
            sql.remove(&shown.number);
            peers.remove(&shown.number);
        }
        readers::done();
    }
}

/// What this thread has of a store that peers use.
fn offered<'a>(
    peers: &'a mut HashMap<u64, (peer::Offered, Reading)>,
    shown: &Shown,
) -> &'a mut (peer::Offered, Reading) {
    peers.entry(shown.number).or_insert_with(|| {
        let reading = Reading::default();
        (peer::Offered::of(reading.store.clone(), limits(shown)), reading)
    })
}

fn limits(shown: &Shown) -> Limits {
    Limits {
        timeout: shown.timeout,
        memory: shown.memory,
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
        (Offered::of(&shown.name, reading.store.clone(), limits(shown)), reading)
    });
    reading.of(&published, |_| match offered.reads(&batch) {
        true => offered.answer(session, *batch).send(),
        false => {
            let _ = server::events().send(Event::Sql(batch));
        }
    });
}

/// Answers `asked`, a `Request::Get`.
fn get(session: &Rc<Session>, reading: &mut Reading, published: &Published, asked: Peer) {
    let mut reply = asked.reply;
    let Request::Get { table, key } = asked.request else {
        unreachable!("a reader is given no other request");
    };
    if reply.cancel.cancelled() {
        return peer::conclude(reply, Err(anyhow::anyhow!(CANCELLED)));
    }
    let frames = &mut reply.frames;
    let ran = catch_unwind(AssertUnwindSafe(|| {
        reading.of(published, |store| peer::get(store, session, &table, key, frames))
    }));
    concluded(reply, ran);
}

/// Sends the reply to what `ran`, or if that panicked, an error, and then goes on with the
/// panic.
fn concluded(reply: Reply, ran: std::thread::Result<anyhow::Result<()>>) {
    match ran {
        Ok(outcome) => peer::conclude(reply, outcome),
        Err(panic) => {
            peer::conclude(reply, Err(anyhow::anyhow!("the server failed")));
            resume_unwind(panic);
        }
    }
}

/// Answers `asked`, a `Request::Run`, or gives it back if it is refused. A program that fails
/// is given back too, as it may have used what only the program's Lua has. It wrote nothing,
/// so it can run again.
fn run(
    lua: &Lua,
    session: &Rc<Session>,
    (offered, reading): &mut (peer::Offered, Reading),
    shown: &Shown,
    published: &Published,
    mut asked: Box<Peer>,
) -> Option<Box<Peer>> {
    if asked.reply.cancel.cancelled() {
        peer::conclude(asked.reply, Err(anyhow::anyhow!(CANCELLED)));
        return None;
    }
    let (request, cancel) = (asked.request.clone(), asked.reply.cancel.clone());
    let store = reading.store.clone();
    let ran = catch_unwind(AssertUnwindSafe(|| {
        reading.of(published, |_| {
            offered.answer(lua, session, request, &cancel, &mut asked.reply.frames)
        })
    }));
    let refused = store.refused();
    let again = match &ran {
        Ok(Ok(())) => refused,
        Ok(Err(error)) => refused || !error.is::<peer::Limited>(),
        Err(_) => false,
    };
    if !again {
        concluded(asked.reply, ran);
        return None;
    }
    if let (true, Request::Run { program, .. }) = (refused, &asked.request) {
        shown.refuse(program.text());
    }
    asked.reply.frames.clear();
    Some(asked)
}
