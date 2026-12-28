//! The remote commands of each process that uses one proxy root: the builder and every
//! `build shell`. A command has a file here from before its start until its end is proven,
//! and its process holds the file's lock while it waits for the command. So a file that
//! nobody holds names a command that was lost, also by a process that has ended. The file
//! is on the disk before the command starts, so a power loss does not lose it either.
use super::Orphan;
use crate::{container::valid_nonce, durable, exec::remote_owner::OwnerMarker, lock::FileLock};
use serde::{Deserialize, Serialize};
use std::{
    io::{Error, ErrorKind, Result, Write as _},
    path::PathBuf,
    sync::OnceLock,
};

/// Far above what the paths of one command need.
const LIMIT: u64 = 64 << 10;

#[derive(Default, Serialize, Deserialize)]
struct Command {
    roots: Option<Vec<String>>,
    clone: Option<String>,
    runner_tmp: Option<String>,
}

/// Without a directory it keeps nothing.
#[derive(Default)]
pub(super) struct Journal {
    dir: Option<PathBuf>,
    /// The directory itself is on the disk, with those above it.
    synced: OnceLock<()>,
}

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

/// The owner and the nonce are in the name, so that no damage to the text loses them.
fn file_name(owner: OwnerMarker, nonce: &str) -> String {
    format!("{}.{nonce}", owner.file_name())
}

fn parse_name(name: &str) -> Option<(OwnerMarker, &str)> {
    let (owner, nonce) = name.rsplit_once('.')?;
    Some((
        OwnerMarker::parse(owner)?,
        Some(nonce).filter(|n| valid_nonce(n))?,
    ))
}

impl Journal {
    pub(super) fn at(dir: PathBuf) -> Self {
        Self {
            dir: Some(dir),
            synced: OnceLock::new(),
        }
    }

    /// Before the command starts.
    pub(super) fn begin(&self, orphan: &Orphan) -> Result<Option<Entry>> {
        let (
            Some(dir),
            Orphan::Recorded {
                owner,
                nonce,
                roots,
                clone,
                runner_tmp,
            },
        ) = (&self.dir, orphan)
        else {
            return Ok(None);
        };
        if self.synced.get().is_none() {
            durable::make_dir(dir)?;
            let _ = self.synced.set(());
        }
        let command = Command {
            roots: roots.clone(),
            clone: clone.clone(),
            runner_tmp: runner_tmp.clone(),
        };
        // Whole and locked before it has its name, so nobody reads it as a lost one.
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        new.write_all(&serde_json::to_vec(&command)?)?;
        new.as_file().sync_all()?;
        let held = FileLock::try_file(&mut Some(new.reopen()?))?
            .ok_or_else(|| Error::other("another process has the new file"))?;
        let path = dir.join(file_name(*owner, nonce));
        new.persist(&path).map_err(|e| e.error)?;
        durable::sync(dir)?;
        Ok(Some(Entry { path, _held: held }))
    }

    /// The commands that no process waits for.
    pub(super) fn lost(&self) -> Result<Vec<Orphan>> {
        let Some(dir) = &self.dir else {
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
            let Some((owner, nonce)) = name.to_str().and_then(parse_name) else {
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
            // A damaged one may have started and may write anywhere.
            let command = held.read(LIMIT).ok();
            let command = command.and_then(|text| serde_json::from_str::<Command>(&text).ok());
            let Command {
                roots,
                clone,
                runner_tmp,
            } = command.unwrap_or_default();
            lost.push(Orphan::Recorded {
                owner,
                nonce: nonce.into(),
                roots,
                clone,
                runner_tmp,
            });
        }
        Ok(lost)
    }

    /// The lost command has ended.
    pub(super) fn forget(&self, owner: OwnerMarker, nonce: &str) -> Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        match std::fs::remove_file(dir.join(file_name(owner, nonce))) {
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
        let at = || Journal::at(dir.path().join("commands"));
        let (mine, other) = (at(), at());
        let owner = OwnerMarker::parse("7.1").unwrap();
        let nonce = "0123456789abcdef0123456789abcdef";
        let command = Orphan::Recorded {
            owner,
            nonce: nonce.into(),
            roots: Some(vec!["/work/src".into()]),
            clone: Some("/work/clone".into()),
            runner_tmp: Some(format!("/work/scratch/.step-runner-{nonce}")),
        };
        assert!(other.lost().unwrap().is_empty());
        let entry = mine.begin(&command).unwrap().unwrap();
        assert!(other.lost().unwrap().is_empty());
        entry.ended();
        assert!(other.lost().unwrap().is_empty());

        drop(mine.begin(&command).unwrap());
        for journal in [&mine, &other] {
            assert!(journal.lost().unwrap() == [command.clone()]);
        }
        // Damaged, it still names its command, which may now write anywhere.
        let path = dir.path().join("commands").join(file_name(owner, nonce));
        for text in ["", "{\"roots\":"] {
            std::fs::write(&path, text).unwrap();
            let anywhere = Orphan::Recorded {
                owner,
                nonce: nonce.into(),
                roots: None,
                clone: None,
                runner_tmp: None,
            };
            assert!(mine.lost().unwrap() == [anywhere]);
        }
        other.forget(owner, nonce).unwrap();
        assert!(mine.lost().unwrap().is_empty());
        mine.forget(owner, nonce).unwrap();
    }
}
