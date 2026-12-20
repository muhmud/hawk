//! The requests of one connection on their way to the threads that answer them, which keeps
//! them in the order the peer sent them.
//!
//! Glossary:
//!   behind   of a request that came while a program of the connection was with a reader. The
//!            program may turn out to write, and then goes to the thread that runs Lua, so
//!            what came after it waits

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use anyhow::{ensure, Context, Result};

use super::server::Peer;
use crate::readers::{self, Taken};
use crate::server::{Event, Lane};

#[derive(Default)]
pub struct Line {
    /// What answers the requests that the readers do not, once the connection has opened a
    /// store.
    lua: OnceLock<Lane>,
    requests: Mutex<Requests>,
}

#[derive(Default)]
struct Requests {
    /// Held by each reply that the Lua thread has yet to send.
    lua: Arc<()>,
    /// Whether a program is with a reader.
    running: bool,
    /// See the glossary.
    behind: VecDeque<Event>,
}

impl Line {
    /// Has `lua` answer the connection's requests.
    pub fn opened(&self, lua: Lane) {
        let _ = self.lua.set(lua);
    }

    /// Sends on `event`, a request or a position of the connection.
    pub fn add(self: &Arc<Self>, event: Event) -> Result<()> {
        let mut requests = self.lock();
        match requests.running {
            true => requests.behind.push_back(event),
            false => self.route(&mut requests, event)?,
        }
        Ok(())
    }

    /// Says that a reader is done with the program it was given, which is `refused` if the
    /// Lua thread has to run it, and sends on what is behind it.
    pub fn ran(self: &Arc<Self>, refused: Option<Box<Peer>>) {
        let mut requests = self.lock();
        requests.running = false;
        // Sending fails only once the Lua thread is gone, and the process with it.
        if let Some(peer) = refused {
            let _ = self.lua(&requests, Event::Peer(peer));
        }
        while !requests.running {
            let Some(event) = requests.behind.pop_front() else {
                break;
            };
            let _ = self.route(&mut requests, event);
        }
    }

    /// NOTE: a reader may answer before the Lua thread does, so it is given nothing that was
    /// sent after a request which the Lua thread still has.
    fn route(self: &Arc<Self>, requests: &mut Requests, event: Event) -> Result<()> {
        let event = match event {
            Event::Peer(peer) if Arc::get_mut(&mut requests.lua).is_some() => match readers::offer_peer(peer, self) {
                Taken::Program => {
                    requests.running = true;
                    return Ok(());
                }
                Taken::Read => return Ok(()),
                Taken::No(peer) => Event::Peer(peer),
            },
            event => event,
        };
        self.lua(requests, event)
    }

    /// Gives `event` to the Lua thread.
    fn lua(&self, requests: &Requests, mut event: Event) -> Result<()> {
        if let Event::Peer(peer) = &mut event {
            peer.reply.lua = Some(requests.lua.clone());
        }
        let lua = self.lua.get().context("the connection has opened no store")?;
        ensure!(lua.send(event), "the server has stopped");
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
