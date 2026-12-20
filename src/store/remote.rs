//! Object stores, such as S3, as places for archives and bases, through the
//! `object_store` crate.
//!
//! Glossary:
//!   url      where in an object store, e.g. `s3://acme-backups/shop/log`, or
//!            `file:///backups/shop` for a directory reached the same way. Anything
//!            else is a path on the local disk
//!   key      the name of an object within its store, e.g. `shop/log/7f3a….hlog`,
//!            which `Remote` takes as a path
//!
//! S3's credentials, region and endpoint come from the environment, as
//! `AmazonS3Builder::from_env()` reads them, e.g. `AWS_ACCESS_KEY_ID`, `AWS_REGION` and
//! `AWS_ENDPOINT`.

use std::any::Any;
use std::io;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::{bail, Context, Result};
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as Key;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

use super::disk::{Disk, Handle};

/// An object store, as a `Disk` that reads and lists by key; see the glossary. It
/// writes only through `put()`.
#[derive(Clone)]
pub struct Remote {
    store: Arc<dyn ObjectStore>,
    /// The url's scheme and bucket, e.g. `s3://acme-backups`, for naming keys.
    root: String,
}

/// The object store and key that `url` names, or `None` if it is a local path.
pub fn parse(url: &str) -> Result<Option<(Remote, String)>> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Ok(None);
    };
    let (remote, key) = match scheme {
        "s3" => {
            let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
            let store = AmazonS3Builder::from_env()
                .with_bucket_name(bucket)
                .build()
                .with_context(|| format!("cannot reach {url}"))?;
            let remote = Remote {
                store: Arc::new(store),
                root: format!("s3://{bucket}"),
            };
            (remote, key.to_string())
        }
        "file" => {
            let remote = Remote {
                store: Arc::new(LocalFileSystem::new()),
                root: "file://".to_string(),
            };
            (remote, rest.trim_start_matches('/').to_string())
        }
        other => bail!("{url}: hawk reaches s3:// and file:// urls, not {other}://"),
    };
    Ok(Some((remote, key.trim_end_matches('/').to_string())))
}

/// The runtime that object stores' requests run on.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the object store runtime starts")
    })
}

/// `error` as an I/O error, so that `Disk`'s callers see a missing object as a missing
/// file.
fn failed(error: object_store::Error) -> io::Error {
    match error {
        object_store::Error::NotFound { .. } => io::Error::new(io::ErrorKind::NotFound, error),
        error => io::Error::other(error),
    }
}

/// The key of `path`, which is either a key that a listing gave, whose characters are
/// already encoded, or a path to encode.
fn key(path: &Path) -> Key {
    let path = path.to_string_lossy();
    let path = path.trim_start_matches('/');
    Key::parse(path).unwrap_or_else(|_| Key::from(path))
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.root)
    }
}

impl Remote {
    /// The url of `key` in this store.
    pub fn url(&self, key: &str) -> String {
        format!("{}/{key}", self.root)
    }

    /// Writes `bytes` as the object `key`, whole or not at all.
    pub fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        let location = self::key(Path::new(key));
        runtime()
            .block_on(self.store.put(&location, PutPayload::from(bytes)))
            .with_context(|| format!("cannot write {}", self.url(key)))?;
        Ok(())
    }

    /// Every object under `prefix`, with its size, by key.
    pub fn walk(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        let mut found = Vec::new();
        let mut prefixes = vec![key(Path::new(prefix))];
        while let Some(prefix) = prefixes.pop() {
            let listed = runtime()
                .block_on(self.store.list_with_delimiter(Some(&prefix)))
                .with_context(|| format!("cannot list {}", self.url(prefix.as_ref())))?;
            for object in listed.objects {
                found.push((object.location.to_string(), object.size));
            }
            prefixes.extend(listed.common_prefixes);
        }
        found.sort();
        Ok(found)
    }
}

impl Disk for Remote {
    fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn open(&self, _path: &Path) -> io::Result<Arc<dyn Handle>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "an object store is written whole, with put()",
        ))
    }

    fn exists(&self, path: &Path) -> bool {
        runtime().block_on(self.store.head(&key(path))).is_ok()
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let read = async {
            let found = self.store.get(&key(path)).await?;
            found.bytes().await
        };
        runtime().block_on(read).map(|bytes| bytes.to_vec()).map_err(failed)
    }

    fn read_range(&self, path: &Path, start: u64, end: Option<u64>) -> io::Result<Vec<u8>> {
        let end = match end {
            Some(end) => end,
            None => self.size_of(path)?,
        };
        if end <= start {
            return Ok(Vec::new());
        }
        let bytes = runtime()
            .block_on(self.store.get_range(&key(path), start..end))
            .map_err(failed)?;
        Ok(bytes.to_vec())
    }

    fn size_of(&self, path: &Path) -> io::Result<u64> {
        let found = runtime().block_on(self.store.head(&key(path))).map_err(failed)?;
        Ok(found.size)
    }

    fn rename(&self, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "an object store does not rename",
        ))
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        runtime().block_on(self.store.delete(&key(path))).map_err(failed)
    }

    fn remove_dir_all(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "an object store has no directories",
        ))
    }

    fn list(&self, path: &Path) -> io::Result<Vec<String>> {
        let listed = runtime()
            .block_on(self.store.list_with_delimiter(Some(&key(path))))
            .map_err(failed)?;
        Ok(listed
            .objects
            .into_iter()
            .filter_map(|object| object.location.filename().map(str::to_string))
            .collect())
    }

    fn sync_dir(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn lock(&self, _path: &Path) -> io::Result<Box<dyn Any + Send + Sync>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "an object store has no locks",
        ))
    }
}
