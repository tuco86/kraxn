//! A kraxn log in a directory of the filesystem: the only I/O of the
//! workspace's library crates.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Append handles a `DirStore` keeps open; at the limit all are closed.
/// Steady recording appends to at most five files.
const OPEN_APPENDS: usize = 8;

/// A store in a directory of the filesystem. It keeps the files it appends
/// to open; a clone starts without open files. `sync` makes the appends,
/// truncates and directory changes since the last one durable.
#[derive(Debug)]
pub struct DirStore {
    root: PathBuf,
    appends: Mutex<HashMap<String, File>>,
    dirty: Mutex<Dirty>,
}

/// What `sync` must make durable.
#[derive(Debug, Default)]
struct Dirty {
    /// Objects appended to or truncated.
    files: BTreeSet<String>,
    /// Directories whose entries changed.
    dirs: BTreeSet<PathBuf>,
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
            dirty: Mutex::default(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// The path of `name`, its directory created when missing.
    fn create_parent(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.path(name);
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
            self.changed_dir(&self.root);
        }
        Ok(path)
    }

    fn appends(&self) -> MutexGuard<'_, HashMap<String, File>> {
        self.appends.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn dirty(&self) -> MutexGuard<'_, Dirty> {
        self.dirty.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed_file(&self, name: &str) {
        self.dirty().files.insert(name.to_owned());
    }

    fn changed_dir(&self, dir: &Path) {
        self.dirty().dirs.insert(dir.to_owned());
    }

    /// The directory of `name` changed its entries.
    fn changed_parent(&self, name: &str) {
        if let Some(parent) = self.path(name).parent() {
            self.changed_dir(parent);
        }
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

impl kraxn::Store for DirStore {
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
        self.changed_file(path);
        if let Some(file) = appends.get_mut(path) {
            return file.write_all(bytes);
        }
        if appends.len() >= OPEN_APPENDS {
            appends.clear();
        }
        // The file may be new.
        self.changed_parent(path);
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
        self.changed_parent(path);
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
        self.changed_file(path);
        OpenOptions::new()
            .write(true)
            .open(self.path(path))?
            .set_len(len)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.close(path);
        self.changed_parent(path);
        missing_is(fs::remove_file(self.path(path)), ())
    }

    fn sync(&self) -> io::Result<()> {
        let Dirty { files, dirs } = std::mem::take(&mut *self.dirty());
        for name in files {
            let synced = match self.appends().get(&name) {
                Some(file) => file.sync_data(),
                None => match OpenOptions::new().write(true).open(self.path(&name)) {
                    Ok(file) => file.sync_data(),
                    // Removed since: its directory says so.
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                },
            };
            synced?;
        }
        for dir in dirs {
            sync_dir(&dir)?;
        }
        Ok(())
    }
}

/// Makes the entries of `dir` durable; Windows has no such call.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    missing_is(File::open(dir).and_then(|d| d.sync_all()), ())
}

#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}
