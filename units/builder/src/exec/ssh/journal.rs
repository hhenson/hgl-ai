//! The remote commands of each process that uses one proxy root: the builder and every
//! `build shell`. A command has a file here from before its start until its end is proven,
//! and its process holds the file's lock while it waits for the command. So a file that
//! nobody holds names a command that was lost, also by a process that has ended.
use super::Orphan;
use crate::{container::valid_nonce, exec::remote_owner::OwnerMarker, lock::FileLock};
use serde::{Deserialize, Serialize};
use std::{
    io::{Error, ErrorKind, Result},
    path::PathBuf,
};

/// Far above what the paths of one command need.
const LIMIT: u64 = 64 << 10;

#[derive(Serialize, Deserialize)]
struct Command {
    owner: String,
    roots: Option<Vec<String>>,
    clone: Option<String>,
}

/// Without a directory it keeps nothing.
#[derive(Default)]
pub(super) struct Journal(pub(super) Option<PathBuf>);

/// The file of a command that this process waits for. Dropped, it stays and says that the
/// command was lost.
pub(super) struct Entry {
    path: PathBuf,
    _held: FileLock,
}

impl Entry {
    /// The command has ended.
    pub(super) fn ended(self) {
        // Left there, it costs one more kill, which finds nothing.
        if let Err(error) = std::fs::remove_file(&self.path) {
            tracing::warn!(%error, "cannot remove the file of an ended remote command");
        }
    }
}

impl Journal {
    /// Before the command starts.
    pub(super) fn begin(&self, orphan: &Orphan) -> Result<Option<Entry>> {
        let (
            Some(dir),
            Orphan::Recorded {
                owner,
                nonce,
                roots,
                clone,
            },
        ) = (&self.0, orphan)
        else {
            return Ok(None);
        };
        let path = dir.join(nonce);
        let held = FileLock::lock_file(&path)?;
        let command = Command {
            owner: owner.file_name(),
            roots: roots.clone(),
            clone: clone.clone(),
        };
        held.rewrite(&serde_json::to_vec(&command)?)?;
        Ok(Some(Entry { path, _held: held }))
    }

    /// The commands that no process waits for.
    pub(super) fn lost(&self) -> Result<Vec<Orphan>> {
        let Some(dir) = &self.0 else {
            return Ok(Vec::new());
        };
        let files = match std::fs::read_dir(dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            files => files?,
        };
        let mut lost = Vec::new();
        for file in files {
            let file = file?;
            let name = file.file_name();
            let Some(nonce) = name.to_str().filter(|name| valid_nonce(name)) else {
                continue;
            };
            let path = file.path();
            // Shared, so that two who look at once both see it as lost.
            let Some(held) = FileLock::try_shared_existing(&path)? else {
                continue;
            };
            if !held.is_at(&path) {
                continue;
            }
            let text = held.read(LIMIT)?;
            if let Ok(command) = serde_json::from_str::<Command>(&text) {
                let owner = OwnerMarker::parse(&command.owner)
                    .ok_or_else(|| Error::other(format!("{nonce} names no owner")))?;
                lost.push(Orphan::Recorded {
                    owner,
                    nonce: nonce.into(),
                    roots: command.roots,
                    clone: command.clone,
                });
            } else {
                // Its process ended before the whole file was there, so nothing started.
                self.forget(nonce)?;
            }
        }
        Ok(lost)
    }

    /// The lost command `nonce` has ended.
    pub(super) fn forget(&self, nonce: &str) -> Result<()> {
        let Some(dir) = &self.0 else {
            return Ok(());
        };
        match std::fs::remove_file(dir.join(nonce)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_lost_once_nobody_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let at = || Journal(Some(dir.path().join("commands")));
        let (mine, other) = (at(), at());
        let command = |nonce: &str| Orphan::Recorded {
            owner: OwnerMarker::parse("7.1").unwrap(),
            nonce: nonce.into(),
            roots: Some(vec!["/work/src".into()]),
            clone: Some("/work/clone".into()),
        };
        let nonce = "0123456789abcdef0123456789abcdef";
        assert!(other.lost().unwrap().is_empty());
        let entry = mine.begin(&command(nonce)).unwrap().unwrap();
        assert!(other.lost().unwrap().is_empty());
        entry.ended();
        assert!(other.lost().unwrap().is_empty());

        drop(mine.begin(&command(nonce)).unwrap());
        for journal in [&mine, &other] {
            assert!(journal.lost().unwrap() == [command(nonce)]);
        }
        other.forget(nonce).unwrap();
        assert!(mine.lost().unwrap().is_empty());
        mine.forget(nonce).unwrap();

        // Cut off before the start.
        let path = dir.path().join("commands").join(nonce);
        std::fs::write(&path, "{\"owner\":").unwrap();
        assert!(mine.lost().unwrap().is_empty() && !path.exists());
    }
}
