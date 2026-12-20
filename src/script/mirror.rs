//! `mirror()`, which keeps a copy of a store that another hawk serves, and what a store
//! says of its mirrors; see `store::mirror` and `wire::mirror`.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use mlua::{Lua, Table, Value};

use super::plan::Session;
use super::store::{failed, opened, store_options, LuaStore};
use crate::store::disk::{Disk, Real};
use crate::store::mirror::{Claim, Standing, Start};
use crate::store::{shared, Options, Store};
use crate::wire::follow::Control;
use crate::wire::mirror::{self, Homes, Mirroring, Peer};

/// How long a mirror's log keeps its records when the program does not say.
const KEEP: &str = "1d";

/// Gives the program `mirror(urls, directory, options)`. It takes the options of `store()`,
/// and:
/// - `token`, which the primary and the other mirrors ask for,
/// - `name`, by which the primary knows the mirror. No two mirrors may have the same one,
/// - `replace = true`, which drops commits that the primary never had,
/// - `live = false`, which copies what there is now and goes no further.
pub(super) fn define(lua: &Lua, env: &Table, session: &Rc<Session>) -> mlua::Result<()> {
    let session = session.clone();
    env.set(
        "mirror",
        lua.create_function(move |lua, (urls, directory, options): (Value, String, Option<Table>)| {
            super::parts::began("mirror");
            let error = |message: &str| mlua::Error::runtime(format!("mirror: {message}"));
            let urls = match urls {
                Value::String(url) => vec![url.to_str()?.to_string()],
                Value::Table(urls) => urls.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                _ => return Err(error("expected the primary's address, or a list of them")),
            };
            if urls.is_empty() {
                return Err(error("expected the primary's address, or a list of them"));
            }
            let directory = std::path::absolute(&directory)?;
            let mut homes = Homes {
                urls,
                token: String::new(),
                name: format!("{}:{}", host(), directory.display()),
                replace: false,
            };
            let mut live = true;
            let rest = lua.create_table()?;
            rest.set("keep", KEEP)?;
            for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
                match pair? {
                    (name, Value::String(text)) if name == "token" => homes.token = text.to_str()?.to_string(),
                    (name, Value::String(text)) if name == "name" => homes.name = text.to_str()?.to_string(),
                    (name, _) if name == "token" || name == "name" => return Err(error(&format!("{name} is text"))),
                    (name, Value::Boolean(value)) if name == "replace" => homes.replace = value,
                    (name, Value::Boolean(value)) if name == "live" => live = value,
                    (name, _) if name == "replace" || name == "live" => {
                        return Err(error(&format!("{name} is true or false")))
                    }
                    (name, _) if name == "read_only" || name == "log" => {
                        return Err(error(&format!("a mirror does not take {name}")))
                    }
                    (name, value) => rest.set(name, value)?,
                }
            }
            let mut options = store_options(&rest).map_err(|message| error(&message))?;
            if live {
                super::serve::served(lua, "mirror")?;
            }
            if shared::are_several() {
                if let Some(mirroring) = keeper(&directory) {
                    options.options.mirror = true;
                    return opened(lua, &session, Some(&directory), options, Some(mirroring));
                }
            }
            let disk = Real;
            let made = disk.exists(&directory.join("manifest")) || disk.exists(&directory.join("incoming/whole"));
            let standing = Standing::read(&disk, &directory).map_err(failed("mirror"))?;
            let promoted = made && standing.promoted && standing.promised == standing.term;
            if promoted && !mirror::superseded(&homes, standing.term) {
                eprintln!(
                    "hawk: {} was promoted, so it is the primary, and none of its other addresses has a later one",
                    directory.display()
                );
                return opened(lua, &session, Some(&directory), options, None);
            }
            options.options.mirror = true;
            let mut first = None;
            if !made {
                let mut link =
                    crate::server::wait(mirror::link(&homes, &Claim::default())).map_err(failed("mirror"))?;
                crate::server::wait(link.take_base(&directory)).map_err(failed("mirror"))?;
                first = Some(link);
            }
            let mirroring = Arc::new(Mirroring {
                url: Mutex::new(first.as_ref().map(|link| link.url().to_string())),
                homes,
                control: Arc::new(Control::new(1)),
            });
            let shop = opened(lua, &session, Some(&directory), options, Some(mirroring.clone()))?;
            keep(&directory, &mirroring);
            if let Some(link) = &mut first {
                // The store opened with the base, and has yet to learn the primary's term.
                link.answer.start = Start::After(shop.store.logged());
                mirror::join(&shop.store, &link.answer).map_err(failed("mirror"))?;
            }
            // A mirror that has been copied can serve what it has while its primary is away.
            match mirror::catch_up(&shop.store, &mirroring.homes, &directory, first) {
                Err(error) if !made || !live || mirror::is_final(&error) => return Err(failed("mirror")(error)),
                _ => {}
            }
            if live {
                super::serve::mirror(lua, &shop.store, mirroring, directory);
            }
            Ok(shop)
        })?,
    )
}

/// The name of this machine, or nothing if it has none.
fn host() -> String {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").or_else(|_| std::env::var("HOSTNAME"));
    name.map(|name| name.trim().to_string()).unwrap_or_default()
}

/// What links each mirror of the program to its primary, by its directory, for the parts that
/// have the mirror after the first.
static KEPT: Mutex<Vec<(PathBuf, Weak<Mirroring>)>> = Mutex::new(Vec::new());

fn kept() -> MutexGuard<'static, Vec<(PathBuf, Weak<Mirroring>)>> {
    KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What links the mirror in `directory` to its primary, if another part of the program keeps
/// it.
fn keeper(directory: &Path) -> Option<Arc<Mirroring>> {
    let directory = directory.canonicalize().ok()?;
    let kept = kept();
    let (_, mirroring) = kept.iter().find(|(known, _)| *known == directory)?;
    mirroring.upgrade()
}

fn keep(directory: &Path, mirroring: &Arc<Mirroring>) {
    let mut kept = kept();
    kept.retain(|(_, mirroring)| mirroring.strong_count() > 0);
    if let Ok(directory) = directory.canonicalize() {
        kept.push((directory, Arc::downgrade(mirroring)));
    }
}

/// Opens `directory` for `mirror()` or `store()`, which was given `options` if `given`.
pub(super) fn open(directory: Option<&Path>, options: Options, given: bool) -> anyhow::Result<Arc<Store>> {
    let store = Store::share(directory, options, given)?;
    crate::store::mirror::watch(&store);
    Ok(store)
}

/// `shop:status()`: a table of the store's `role`, `primary`, `mirror` or `deposed`, its
/// `term`, the `lsn` of the last commit it shows, the last it has `logged`, and for a
/// mirror, the `state` of its connection, the `primary` it is to, how far it is behind
/// that as `lag`, and the last `error`.
pub(super) fn status(lua: &Lua, shop: &LuaStore) -> mlua::Result<Table> {
    let peer = Peer::of(&shop.store);
    let table = described(lua, &peer)?;
    table.set("lsn", shop.store.confirmed())?;
    if let (true, Some(mirroring)) = (peer.mirror, &shop.mirroring) {
        let status = mirroring.control.status();
        let url = mirroring.url.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        table.set("state", status.state.name())?;
        table.set("primary", url.clone())?;
        table.set("lag", status.lsn.map(|lsn| status.end.saturating_sub(lsn)))?;
        table.set("error", status.error)?;
    }
    Ok(table)
}

/// What `shop:status()` gives for a store that is only known by what it answers.
pub(super) fn described(lua: &Lua, peer: &Peer) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("role", peer.role())?;
    table.set("term", crate::store::mirror::shown(peer.term))?;
    table.set("lsn", peer.applied)?;
    table.set("logged", peer.rank.1)?;
    Ok(table)
}

/// `shop:mirrors()`: a list of the mirrors that have connected, each with its `name`,
/// whether it is `connected`, the LSN it has `logged` and has `applied`, and how far the
/// first is behind as `lag`.
pub(super) fn mirrors(lua: &Lua, store: &Store) -> mlua::Result<Table> {
    let list = lua.create_table()?;
    for known in store.mirrors() {
        let mirror = lua.create_table()?;
        mirror.set("name", known.name)?;
        mirror.set("connected", known.connected)?;
        mirror.set("logged", known.logged)?;
        mirror.set("applied", known.applied)?;
        mirror.set("lag", store.lsn().saturating_sub(known.logged))?;
        list.push(mirror)?;
    }
    Ok(list)
}

/// The `others` and `force` of `promote()`.
pub(super) fn promotion(options: Option<Table>) -> mlua::Result<(Vec<String>, bool)> {
    let (mut others, mut force) = (None, false);
    for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
        match pair? {
            (name, Value::Table(urls)) if name == "others" => {
                others = Some(urls.sequence_values::<String>().collect::<mlua::Result<_>>()?)
            }
            (name, Value::Boolean(value)) if name == "force" => force = value,
            (name, _) if name == "others" || name == "force" => {
                return Err(mlua::Error::runtime(
                    "promote: others is a list of addresses, and force is true or false",
                ))
            }
            (name, _) => return Err(mlua::Error::runtime(format!("promote: no option is called \"{name}\""))),
        }
    }
    let others = others.ok_or_else(|| {
        mlua::Error::runtime(
            "promote: give the addresses of the store's other mirrors, as others = { ... }, or {} if it has none",
        )
    })?;
    Ok((others, force))
}
