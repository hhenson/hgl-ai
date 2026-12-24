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
        Ok(sync_dir(&self.0)?)
    }
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
    /// The agent has no order for itself: what is left is from an older one.
    pub(crate) fn tidy(&self) {
        if let Err(e) = remove(&self.0) {
            tracing::warn!(path = %self.0.display(), error = %e, "cannot remove the marker");
        }
    }
    pub(crate) fn there(&self) -> bool {
        self.0.symlink_metadata().is_ok()
    }
}

/// The order is over, and a later crash of the agent puts nothing back. Until this
/// is done, also on the disk, the report must not say that the order is over.
pub(crate) fn remove(marker: &Path) -> Result<()> {
    match std::fs::remove_file(marker) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        // Also when it was gone: the attempt before can have failed at the next step.
        _ => {}
    }
    match sync_dir(marker) {
        // Without the directory there is no marker.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        synced => Ok(synced?),
    }
}

fn sync_dir(marker: &Path) -> std::io::Result<()> {
    let dir = marker.parent().ok_or(ErrorKind::NotFound)?;
    std::fs::File::open(dir)?.sync_all()
}

fn with(path: &Path, more: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(more);
    name.into()
}
