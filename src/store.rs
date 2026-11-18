//! Where a log lives. The library does no I/O of its own beyond `DirStore`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// Objects addressed by `/`-separated names relative to the store's root.
pub trait Store {
    /// Names directly under `dir`; empty when `dir` is missing.
    fn list(&self, dir: &str) -> io::Result<Vec<String>>;
    fn size(&self, path: &str) -> io::Result<Option<u64>>;
    /// Up to `len` bytes from `offset`; shorter at the end of the object.
    fn read_at(&self, path: &str, offset: u64, len: u64) -> io::Result<Vec<u8>>;
    /// Creates the object when it is missing.
    fn append(&self, path: &str, bytes: &[u8]) -> io::Result<()>;
    /// Replaces the object atomically; its new contents are durable before
    /// the rename, so a power loss leaves the old or the new object, never
    /// an empty one.
    fn put(&self, path: &str, bytes: &[u8]) -> io::Result<()>;
    fn truncate(&self, path: &str, len: u64) -> io::Result<()>;
    /// A missing object is not an error.
    fn remove(&self, path: &str) -> io::Result<()>;
}

/// A store in memory. Clones share their contents.
#[derive(Clone, Debug, Default)]
pub struct MemStore(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

impl MemStore {
    fn objects(&self) -> MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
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
}

/// Append handles a `DirStore` keeps open; at the limit all are closed.
/// Steady recording appends to at most five files.
const OPEN_APPENDS: usize = 8;

/// A store in a directory of the filesystem. It keeps the files it appends
/// to open; a clone starts without open files.
#[derive(Debug)]
pub struct DirStore {
    root: PathBuf,
    appends: Mutex<HashMap<String, File>>,
}

impl Clone for DirStore {
    fn clone(&self) -> DirStore {
        DirStore::new(self.root.clone())
    }
}

impl DirStore {
    pub fn new(root: impl Into<PathBuf>) -> DirStore {
        DirStore {
            root: root.into(),
            appends: Mutex::default(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn create_parent(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.path(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(path)
    }

    fn appends(&self) -> MutexGuard<'_, HashMap<String, File>> {
        self.appends.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Closes the append handle of `path`: Windows can neither replace nor
    /// delete an open file, and a later append must reach the new file.
    fn close(&self, path: &str) {
        self.appends().remove(path);
    }
}

fn missing_is<T>(result: io::Result<T>, value: T) -> io::Result<T> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(value),
        other => other,
    }
}

impl Store for DirStore {
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(self.path(dir)) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            other => other?,
        };
        let mut names = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".tmp") {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        missing_is(fs::metadata(self.path(path)).map(|m| Some(m.len())), None)
    }

    fn read_at(&self, path: &str, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        let mut file = File::open(self.path(path))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(len).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn append(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        let mut appends = self.appends();
        if let Some(file) = appends.get_mut(path) {
            return file.write_all(bytes);
        }
        if appends.len() >= OPEN_APPENDS {
            appends.clear();
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.create_parent(path)?)?;
        file.write_all(bytes)?;
        appends.insert(path.to_owned(), file);
        Ok(())
    }

    fn put(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        self.close(path);
        let path = self.create_parent(path)?;
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, &path)
    }

    fn truncate(&self, path: &str, len: u64) -> io::Result<()> {
        self.close(path);
        OpenOptions::new()
            .write(true)
            .open(self.path(path))?
            .set_len(len)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.close(path);
        missing_is(fs::remove_file(self.path(path)), ())
    }
}
