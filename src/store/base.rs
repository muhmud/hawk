//! Bases: every table of a store at one LSN, which a replay of the log starts from.
//!
//! Glossary:
//!   base     a directory `<store id>-<LSN>-<time>.base`, e.g.
//!            `7f3a…-00000000000000001042-20261217T100411Z.base`, of `base.json` and a
//!            Parquet file of each table's rows in key order. `base.json` gives the
//!            store's id, the LSN and time, and each table's name, file, fields and
//!            key fields. The directory is written as `.base.tmp` and renamed, so a
//!            base that has its name is whole
//!
//! A base in an object store is written on the local disk first, then each file is
//! put, `base.json` last, so a base that has `base.json` is whole. A file of one is
//! fetched to the local disk to be read.
//!
//! NOTE: a table's rows are held in memory while its file is written, as
//! `ParquetSink` writes a file whole.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde_json::json;

use super::disk::Disk;
use super::remote::{self, Remote};
use super::Store;
use crate::blocks::cache;
use crate::format::{Cursor, Format, Source};
use crate::io::Input;
use crate::parquet::ParquetSink;
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;

/// The name of a base's description; see the glossary.
pub const DESCRIPTION: &str = "base.json";

/// A base, as its `base.json` describes it.
#[derive(Clone, Debug)]
pub struct Base {
    pub path: PathBuf,
    pub store: u128,
    pub lsn: u64,
    /// The time of the commit of `lsn`; see `time` in `log`.
    pub at: i64,
    pub tables: Vec<Based>,
    /// The object store the base is in, whose key `path` is, if it is in one.
    pub remote: Option<Remote>,
}

/// A table of a base.
#[derive(Clone, Debug)]
pub struct Based {
    pub name: String,
    /// The file's name within the base.
    pub file: String,
    pub fields: Vec<String>,
    pub key: Vec<String>,
    /// See `store::shape`.
    pub shape: serde_json::Value,
}

/// Writes a base of `store`'s declared tables as they are now into `destination`, a
/// directory or a url of an object store, and gives where it is. `destination` takes
/// the placeholders that `archive::expand()` fills, with the store's last commit time.
pub fn write(store: &Store, destination: &str) -> Result<String> {
    let destination = super::archive::expand(destination, store.id(), store.time())?;
    let Some((remote, prefix)) = remote::parse(&destination)? else {
        return written(store, Path::new(&destination)).map(|path| path.to_string_lossy().into_owned());
    };
    let local = cache::directory().join(format!("hawk-base-{}-{}", std::process::id(), cache::number()));
    let result = (|| -> Result<String> {
        let written = written(store, &local)?;
        let name = written
            .file_name()
            .expect("a base has a name")
            .to_string_lossy()
            .into_owned();
        let target = match prefix.is_empty() {
            true => name,
            false => format!("{prefix}/{name}"),
        };
        let mut files: Vec<_> = std::fs::read_dir(&written)?.collect::<std::io::Result<_>>()?;
        files.sort_by_key(|file| file.file_name() == DESCRIPTION);
        for file in files {
            let name = file.file_name().to_string_lossy().into_owned();
            remote.put(&format!("{target}/{name}"), std::fs::read(file.path())?)?;
        }
        Ok(remote.url(&target))
    })();
    let _ = std::fs::remove_dir_all(&local);
    result
}

/// Writes a base of `store` into the directory `destination`; see `write()`.
fn written(store: &Store, destination: &Path) -> Result<PathBuf> {
    let _turn = store.turn()?;
    let (lsn, at) = (store.lsn(), store.time());
    let time = jiff::Timestamp::from_microsecond(at)
        .map(|at| at.strftime("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_default();
    let name = format!("{:032x}-{lsn:020}-{time}.base", store.id());
    let target = destination.join(&name);
    if target.exists() {
        return Ok(target);
    }
    let temporary = destination.join(format!("{name}.tmp"));
    if temporary.exists() {
        std::fs::remove_dir_all(&temporary)?;
    }
    std::fs::create_dir_all(&temporary).with_context(|| format!("cannot make {}", temporary.display()))?;
    let mut tables = Vec::new();
    for (number, table) in store.declared().into_iter().enumerate() {
        let fields = table.fields();
        let file = format!("{number}.parquet");
        let path = temporary.join(&file);
        let output = std::fs::File::create(&path).with_context(|| format!("cannot make {}", path.display()))?;
        let mut sink = ParquetSink::new(Box::new(output.try_clone()?));
        sink.start(&Layout::named(fields.iter().cloned()))?;
        table.scan(|_, values| {
            let row: Vec<Value<'_>> = values.iter().map(Value::borrowed).collect();
            sink.push(&row)?;
            Ok(true)
        })?;
        sink.finish()?;
        output.sync_all()?;
        let shape = super::shape::of(&table.schema);
        tables.push(
            json!({ "name": table.name, "file": file, "fields": fields, "key": table.schema.key, "shape": shape }),
        );
    }
    let description = json!({
        "store": format!("{:032x}", store.id()),
        "lsn": lsn,
        "at": at,
        "tables": tables,
    });
    let path = temporary.join(DESCRIPTION);
    std::fs::write(&path, serde_json::to_vec_pretty(&description)?)?;
    std::fs::File::open(&path)?.sync_all()?;
    std::fs::File::open(&temporary)?.sync_all()?;
    std::fs::rename(&temporary, &target)?;
    std::fs::File::open(destination)?.sync_all()?;
    Ok(target)
}

/// The base in the directory `path`, if it is one.
pub fn open(path: &Path) -> Result<Option<Base>> {
    let description = path.join(DESCRIPTION);
    if !description.is_file() || path.extension().is_none_or(|extension| extension != "base") {
        return Ok(None);
    }
    let text = std::fs::read(&description).with_context(|| format!("cannot read {}", description.display()))?;
    described(path, &text, None).map(Some)
}

impl Base {
    /// Where the base is: its url in an object store, or its path.
    pub fn location(&self) -> String {
        let path = self.path.to_string_lossy();
        match &self.remote {
            Some(remote) => remote.url(&path),
            None => path.into_owned(),
        }
    }
}

/// The base whose key is `directory` in `remote`.
pub fn open_on(remote: &Remote, directory: &str) -> Result<Option<Base>> {
    let text = remote.read(Path::new(&format!("{directory}/{DESCRIPTION}")))?;
    described(Path::new(directory), &text, Some(remote.clone())).map(Some)
}

/// The base that `text`, its `base.json`, describes.
fn described(path: &Path, text: &[u8], remote: Option<Remote>) -> Result<Base> {
    let damaged = || format!("{} is damaged", path.join(DESCRIPTION).display());
    let value: serde_json::Value = serde_json::from_slice(text).with_context(damaged)?;
    let names = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_string))
            .collect()
    };
    let tables = value["tables"]
        .as_array()
        .with_context(damaged)?
        .iter()
        .map(|table| {
            Some(Based {
                name: table["name"].as_str()?.to_string(),
                file: table["file"].as_str()?.to_string(),
                fields: names(&table["fields"]),
                key: names(&table["key"]),
                shape: table["shape"].clone(),
            })
        })
        .collect::<Option<Vec<_>>>()
        .with_context(damaged)?;
    let store = value["store"]
        .as_str()
        .and_then(|store| u128::from_str_radix(store, 16).ok());
    Ok(Base {
        path: path.to_path_buf(),
        store: store.with_context(damaged)?,
        lsn: value["lsn"].as_u64().with_context(damaged)?,
        at: value["at"].as_i64().with_context(damaged)?,
        tables,
        remote,
    })
}

impl Base {
    /// Gives `each` the rows of the table `name` in key order, in the order of its
    /// fields, until it gives false. A table the base lacks has no rows.
    pub fn rows(&self, name: &str, each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>) -> Result<()> {
        let Some(table) = self.tables.iter().find(|table| table.name == name) else {
            return Ok(());
        };
        let fetched = match &self.remote {
            Some(remote) => {
                let local =
                    cache::directory().join(format!("hawk-base-{}-{}.parquet", std::process::id(), cache::number()));
                std::fs::write(&local, remote.read(&self.path.join(&table.file))?)?;
                Some(local)
            }
            None => None,
        };
        let file = fetched.clone().unwrap_or_else(|| self.path.join(&table.file));
        let result = self.read(&file, table, each);
        if let Some(fetched) = fetched {
            let _ = std::fs::remove_file(fetched);
        }
        result
    }

    /// Gives `each` the rows of the Parquet file `file` of `table`, as `rows()` does.
    fn read(
        &self,
        file: &Path,
        table: &Based,
        each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>,
    ) -> Result<()> {
        let source = Source {
            inputs: vec![Input::File(file.to_path_buf())],
            format: Some(Format::Parquet),
            ..Source::default()
        };
        let mut rows = Rows {
            fields: &table.fields,
            places: Vec::new(),
            each,
            failed: None,
            done: false,
        };
        crate::parquet::read(&source, &Cursor::default(), &mut rows)
            .with_context(|| format!("{}: cannot read {}", self.path.display(), table.file))?;
        match rows.failed {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// The stage that gives the rows of a base's file to `each`, with their fields in the
/// order of `fields`.
struct Rows<'a> {
    fields: &'a [String],
    /// Where each of `fields` is in a record, if it is in one.
    places: Vec<Option<usize>>,
    each: &'a mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>,
    failed: Option<anyhow::Error>,
    done: bool,
}

impl Stage for Rows<'_> {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let names = crate::stage::names(layout).ok_or_else(|| anyhow!("the file names no columns"))?;
        self.places = self
            .fields
            .iter()
            .map(|field| names.iter().position(|name| name == field))
            .collect();
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if self.done {
            return Ok(());
        }
        let row = self
            .places
            .iter()
            .map(|place| place.map(|at| record.get(at).owned()).unwrap_or(Value::Null))
            .collect();
        match (self.each)(row) {
            Ok(going) => self.done = !going,
            Err(error) => {
                self.failed = Some(error);
                self.done = true;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }

    fn done(&self) -> bool {
        self.done
    }
}
