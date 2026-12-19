//! The threads that answer batches of SQL which only read. Each has tables and bound
//! statements of its own, over what `store::published` gives; see `sql::readers`.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Once};

use super::model::Limits;
use super::plan::Session;
use super::sql::Offered;
use crate::server::{self, Event};
use crate::sql::readers;
use crate::store::published::Reading;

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
    let mut stores: HashMap<u64, (Offered, Reading)> = HashMap::new();
    let wake = Arc::new(Condvar::new());
    loop {
        let (shown, batch) = readers::next(&wake);
        let Some(published) = shown.published() else {
            let _ = server::events().send(Event::Sql(batch));
            continue;
        };
        let ran = catch_unwind(AssertUnwindSafe(|| {
            let (offered, reading) = stores.entry(shown.number).or_insert_with(|| {
                let reading = Reading::default();
                let limits = Limits {
                    timeout: shown.timeout,
                    memory: shown.memory,
                };
                (Offered::of(&shown.name, reading.store.clone(), limits), reading)
            });
            reading.of(&published, |_| match offered.reads(&batch) {
                true => {
                    offered.answer(&session, *batch).send();
                    None
                }
                false => Some(batch),
            })
        }));
        match ran {
            Ok(None) => {}
            Ok(Some(refused)) => {
                let _ = server::events().send(Event::Sql(refused));
            }
            // The batch went with the panic, which closes its connection.
            Err(_) => {
                stores.remove(&shown.number);
            }
        }
    }
}
