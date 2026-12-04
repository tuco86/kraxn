//! Where a log lives: the `Store` trait and the in-memory `MemStore`.
//! `kraxn-fs` keeps a log in a directory.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex, MutexGuard};

/// Objects addressed by `/`-separated names relative to the store's root.
pub trait Store {
    /// Names directly under `dir`; empty when `dir` is missing.
    fn list(&self, dir: &str) -> io::Result<Vec<String>>;
    fn size(&self, path: &str) -> io::Result<Option<u64>>;
    /// Up to `len` bytes from `offset`; shorter at the end of the object.
    fn read_at(&self, path: &str, offset: u64, len: u64) -> io::Result<Vec<u8>>;
    /// Creates the object when it is missing. Durable only after `sync`.
    fn append(&self, path: &str, bytes: &[u8]) -> io::Result<()>;
    /// Replaces the object atomically; its new contents are durable before
    /// the rename, so a power loss leaves the old or the new object, never
    /// an empty one.
    fn put(&self, path: &str, bytes: &[u8]) -> io::Result<()>;
    /// Durable only after `sync`.
    fn truncate(&self, path: &str, len: u64) -> io::Result<()>;
    /// A missing object is not an error.
    fn remove(&self, path: &str) -> io::Result<()>;
    /// Makes every change so far durable: appends, truncates, and the names
    /// that puts, removes and new objects changed. kraxn calls it before a
    /// keyframe counts the history, at `Recorder::finish` and
    /// `Replica::sync`.
    fn sync(&self) -> io::Result<()>;
}

/// A store in memory. Clones share their contents.
#[derive(Clone, Debug, Default)]
pub struct MemStore(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

impl MemStore {
    fn objects(&self) -> MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A copy that shares nothing with this store.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> MemStore {
        MemStore(Arc::new(Mutex::new(self.objects().clone())))
    }
}

fn not_found(path: &str) -> io::Error {
    io::Error::new(ErrorKind::NotFound, format!("{path} does not exist"))
}

impl Store for MemStore {
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let prefix = format!("{dir}/");
        Ok(self
            .objects()
            .range(prefix.clone()..)
            .map(|(name, _)| name)
            .take_while(|name| name.starts_with(&prefix))
            .map(|name| &name[prefix.len()..])
            .filter(|name| !name.contains('/'))
            .map(str::to_owned)
            .collect())
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        Ok(self.objects().get(path).map(|o| o.len() as u64))
    }

    fn read_at(&self, path: &str, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        let objects = self.objects();
        let object = objects.get(path).ok_or_else(|| not_found(path))?;
        let start = (offset as usize).min(object.len());
        let end = start.saturating_add(len as usize).min(object.len());
        Ok(object[start..end].to_vec())
    }

    fn append(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        let mut objects = self.objects();
        match objects.get_mut(path) {
            Some(object) => object.extend_from_slice(bytes),
            None => {
                objects.insert(path.to_owned(), bytes.to_vec());
            }
        }
        Ok(())
    }

    fn put(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        self.objects().insert(path.to_owned(), bytes.to_vec());
        Ok(())
    }

    fn truncate(&self, path: &str, len: u64) -> io::Result<()> {
        let mut objects = self.objects();
        let object = objects.get_mut(path).ok_or_else(|| not_found(path))?;
        object.truncate(len as usize);
        Ok(())
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.objects().remove(path);
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}
