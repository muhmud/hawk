//! What Ctrl-C and SIGTERM do while something waits for more: a listening input or a
//! server. The first runs every handler given to `on_interrupt()`, so that each can
//! end what it is doing, and the second ends the process at once.
//!
//! NOTE: the full-screen REPL reads Ctrl-C as a key, and none of this applies there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

type Handler = Box<dyn Fn() + Send>;

static HANDLERS: Mutex<Vec<Handler>> = Mutex::new(Vec::new());

/// Runs `handler` at the first Ctrl-C or SIGTERM.
pub fn on_interrupt(handler: Handler) {
    let mut handlers = HANDLERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if handlers.is_empty() {
        let interrupted = AtomicBool::new(false);
        // A handler that cannot be set leaves Ctrl-C ending the process.
        let _ = ctrlc::set_handler(move || {
            if interrupted.swap(true, Ordering::SeqCst) {
                std::process::exit(130);
            }
            for handler in HANDLERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter() {
                handler();
            }
        });
    }
    handlers.push(handler);
}
