//! What this agent is about to install over itself. If the new agent does not start,
//! nothing of deploy runs, so a service of the login's systemd (hgl-ai#4069) puts the
//! version before back. It reads this file, and acts only on the version named here.
use super::*;
use std::{
    ffi::OsString,
    io::{ErrorKind, Write},
    path::Path,
};

/// The unit whose program the agent runs.
pub(crate) const OWN: &str = "deploy";

pub(crate) struct Marker(PathBuf);

impl Marker {
    /// Beside the agent's `lock`. That service has this path too.
    pub(crate) fn beside(lock: &Path) -> Self {
        Self(with(lock, ".rolling"))
    }
    /// All of it or nothing, also after a power cut.
    pub(crate) fn write(&self, stamp: &str) -> Result<()> {
        let new = with(&self.0, ".new");
        let mut file = std::fs::File::create(&new)?;
        writeln!(file, "{stamp}")?;
        file.sync_all()?;
        std::fs::rename(&new, &self.0)?;
        self.sync_dir()
    }
    /// The order is over. A later crash of the agent puts nothing back.
    pub(crate) fn remove(&self) {
        let removed = match std::fs::remove_file(&self.0) {
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => Err(e.into()),
            Ok(()) => self.sync_dir(),
        };
        if let Err(e) = removed {
            tracing::warn!(path = %self.0.display(), error = %e, "cannot remove the marker");
        }
    }
    fn sync_dir(&self) -> Result<()> {
        let dir = self.0.parent().context("no directory")?;
        Ok(std::fs::File::open(dir)?.sync_all()?)
    }
}

fn with(path: &Path, more: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(more);
    name.into()
}
