//! Windows locks deny reads through other handles. Keep the lock apart
//! from run and pool records so readers can inspect them while held.
use hgl_ai_kit::windows::{Directory, Lock};
use std::{
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub struct FileLock {
    lock: Option<Lock>,
    guard: String,
    parent: Directory,
    path: PathBuf,
}

impl FileLock {
    fn acquire(path: &Path, wait: bool, existing: bool) -> io::Result<Option<Self>> {
        let invalid = || io::Error::other("invalid lock path");
        let parent = Directory::open(path.parent().ok_or_else(invalid)?, !existing)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(invalid)?;
        let guard = if name == "tester.lock" {
            name.into()
        } else {
            format!(".lock-{name}")
        };
        let Some(lock) = parent.lock(&guard, wait)? else {
            return Ok(None);
        };
        if guard != name {
            parent.lock_file(name, !existing)?;
        }
        Ok(Some(Self {
            lock: Some(lock),
            guard,
            parent,
            path: path.into(),
        }))
    }
    pub fn try_lock(path: &Path) -> io::Result<Option<Self>> {
        Self::acquire(path, false, false)
    }
    pub fn try_lock_existing(path: &Path) -> io::Result<Option<Self>> {
        match Self::acquire(path, false, true) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result,
        }
    }
    pub fn lock(path: &Path) -> io::Result<Self> {
        Ok(Self::acquire(path, true, false)?.expect("blocking lock"))
    }
    /// Alone, and waited for. On Windows no tester gives its work up while a run of it goes
    /// on, so the steps of one run at most wait for each other, for as long as a start takes.
    pub fn try_shared(path: &Path) -> io::Result<Option<Self>> {
        Self::lock(path).map(Some)
    }
    pub async fn wait(path: PathBuf) -> io::Result<Self> {
        // Dropping a standby must not hold up runtime shutdown.
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().spawn(move || drop(tx.send(Self::lock(&path))))?;
        rx.await.map_err(io::Error::other)?
    }
    pub fn rewrite(&self, bytes: &[u8]) -> io::Result<()> {
        let name = self.path.file_name().unwrap().to_str().unwrap();
        let mut file = self.parent.lock_file(name, false)?;
        file.set_len(0)?;
        file.write_all(bytes)
    }
    pub fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let name = self.path.file_name().unwrap().to_str().unwrap();
        let mut file = self.parent.lock_file(name, false)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(bytes)
    }
    pub fn is_at(&self, path: &Path) -> bool {
        // Neither the lock nor its parent permits delete sharing.
        self.path == path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        drop(self.lock.take());
        // A contender that opened this name already denies deletion.
        // Keep the leadership file across starts.
        if self.guard != "tester.lock" {
            let _ = std::fs::remove_file(self.parent.path().join(&self.guard));
        }
    }
}
