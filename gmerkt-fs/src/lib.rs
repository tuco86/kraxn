//! A gmerkt log in a directory of the filesystem: the only I/O of the
//! workspace's library crates.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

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

impl gmerkt::Store for DirStore {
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
