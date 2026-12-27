//! The slice of a run, told to cap's caller before the command starts (hgl-ai#6111): the
//! file that `--slice-record` writes, and what its reader learns of the run from it.
//!
//! Nothing leaves the slice by a new session, closed descriptors or another environment.
//! While cap itself runs, an empty slice may still get its command. Once cap is gone, a
//! slice found empty stays empty.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const CGROUPS: &str = "/sys/fs/cgroup";

/// The slice of one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceRecord {
    /// The name of the unit.
    pub slice: String,
    /// Its cgroup below `/sys/fs/cgroup`, with a leading slash as in `/proc/PID/cgroup`.
    pub cgroup: String,
    /// The boot it was made in: no slice outlives that.
    pub boot_id: String,
}

/// What is in the slice of a [`SliceRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SliceState {
    /// No process: it holds none, it is gone, or it was of another boot.
    Empty,
    Populated,
    /// It cannot be told, for this reason.
    Unknown(String),
}

impl SliceRecord {
    /// Read the file that `--slice-record` wrote. A link, and a record that names no slice
    /// of a cap, are errors.
    pub fn read(path: &Path) -> io::Result<SliceRecord> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("the slice record is not a regular file"));
        }
        let record: SliceRecord = serde_json::from_reader(io::Read::take(file, crate::SMALL_READ))?;
        if !record.names_a_cap() {
            return Err(io::Error::other("the record names no slice of a cap"));
        }
        Ok(record)
    }

    /// Whether this is the slice of one cap. [`SliceRecord::end`] kills all that is in it.
    fn names_a_cap(&self) -> bool {
        let own_level = self
            .slice
            .strip_suffix(".slice")
            .and_then(|s| s.rsplit('-').next())
            .is_some_and(|level| level.starts_with(&crate::cap_level("")));
        let group = Path::new(&self.cgroup);
        own_level
            && crate::valid_slice(&self.slice)
            && group.is_absolute()
            && !group.components().any(|c| c == Component::ParentDir)
            && group.file_name().is_some_and(|n| n == self.slice.as_str())
    }

    fn dir(&self, root: &Path) -> PathBuf {
        root.join(self.cgroup.trim_start_matches('/'))
    }

    /// Whether a process is in the slice now.
    pub fn state(&self) -> SliceState {
        self.state_in(Path::new(CGROUPS), hgl_ai_kit::way::boot_id())
    }

    fn state_in(&self, root: &Path, boot: Option<String>) -> SliceState {
        let Some(boot) = boot else {
            return SliceState::Unknown("the boot id of this host cannot be read".into());
        };
        if boot != self.boot_id {
            return SliceState::Empty;
        }
        let dir = self.dir(root);
        let populated = crate::group_events(&dir).and_then(|events| match events {
            Some(events) => crate::populated(&events),
            // Without the hierarchy itself, a group that is not there proves nothing.
            None => std::fs::metadata(root.join("cgroup.controllers")).map(|_| false),
        });
        match populated {
            Ok(false) => SliceState::Empty,
            Ok(true) => SliceState::Populated,
            Err(e) => SliceState::Unknown(format!("{}: {e}", dir.display())),
        }
    }

    /// KILL every process in the slice, and wait until it is empty, up to `wait`. What it
    /// is then. Nothing is signalled where the state is not known.
    pub fn end(&self, wait: Duration) -> SliceState {
        let state = self.state();
        if state != SliceState::Populated {
            return state;
        }
        let dir = self.dir(Path::new(CGROUPS));
        let start = Instant::now();
        crate::kill_group(&dir, wait);
        crate::empties(&dir, wait.saturating_sub(start.elapsed()));
        self.state()
    }

    /// Whole or not at all, also after a crash. `path` itself is never opened: the rename
    /// replaces a link, and does not follow it.
    fn write(&self, path: &Path) -> io::Result<()> {
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let mut file = tempfile::Builder::new()
            .prefix(".slice-record-")
            .tempfile_in(dir)?;
        let mut text = serde_json::to_vec(self)?;
        text.push(b'\n');
        file.write_all(&text)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|e| e.error)?;
        File::open(dir)?.sync_all()
    }
}

/// Write the record of the slice `name`, just made, to `path`.
pub(crate) fn record(name: &str, path: &Path) -> io::Result<()> {
    let found = locate(name).map_err(|e| {
        io::Error::other(format!("cannot read the cgroup of the slice {name}: {e}"))
    })?;
    found.write(path).map_err(|e| {
        io::Error::other(format!(
            "cannot write the slice record {}: {e}",
            path.display()
        ))
    })
}

fn locate(name: &str) -> io::Result<SliceRecord> {
    // The slice was only asked for. This waits for the job that makes its cgroup.
    crate::systemctl(&["start", name]);
    let dir = crate::slice_group(name)
        .ok_or_else(|| io::Error::other("systemctl does not tell it"))?
        .ok_or_else(|| io::Error::other("it has none"))?;
    let events = crate::group_events(&dir)?.ok_or_else(|| io::Error::other("it is not there"))?;
    crate::populated(&events)?;
    let record = SliceRecord {
        slice: name.to_owned(),
        cgroup: dir
            .to_str()
            .and_then(|d| d.strip_prefix(CGROUPS))
            .ok_or_else(|| io::Error::other("its path is not below /sys/fs/cgroup"))?
            .to_owned(),
        boot_id: hgl_ai_kit::way::boot_id().ok_or_else(|| io::Error::other("no boot id"))?,
    };
    if !record.names_a_cap() {
        return Err(io::Error::other(format!(
            "{} is no cap's",
            record.cgroup.escape_debug()
        )));
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SliceRecord {
        SliceRecord {
            slice: "app-hgl_ai_cap_1_0_2.slice".into(),
            cgroup: "/user.slice/app.slice/app-hgl_ai_cap_1_0_2.slice".into(),
            boot_id: "this".into(),
        }
    }

    #[test]
    fn a_record_replaces_a_link_and_is_not_read_through_one() {
        let dir = tempfile::tempdir().unwrap();
        let (path, other) = (dir.path().join("record"), dir.path().join("other"));
        std::fs::write(&other, "kept").unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        sample().write(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "kept");
        assert_eq!(SliceRecord::read(&path).unwrap(), sample());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(SliceRecord::read(&link).is_err());
        // One that cannot take its place leaves nothing behind.
        let taken = dir.path().join("taken");
        std::fs::create_dir(&taken).unwrap();
        assert!(sample().write(&taken).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn a_record_of_anything_but_a_caps_slice_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let group = sample().cgroup;
        let outside = format!("/..{group}");
        for (slice, cgroup) in [
            ("app.slice", "/user.slice/app.slice"),
            ("app-hgl_ai_cap_1_0_2.slice", "/"),
            ("app-hgl_ai_cap_1_0_2.slice", "/user.slice/app.slice"),
            ("app-hgl_ai_cap_1_0_2.slice", &group[1..]),
            ("app-hgl_ai_cap_1_0_2.slice", outside.as_str()),
            ("app-hgl_ai_cap_1_0_2-x.slice", group.as_str()),
        ] {
            let record = SliceRecord {
                slice: slice.into(),
                cgroup: cgroup.into(),
                ..sample()
            };
            record.write(&path).unwrap();
            assert!(SliceRecord::read(&path).is_err(), "{slice} {cgroup}");
        }
    }

    #[test]
    fn a_state_is_empty_only_where_that_is_proven() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let state = |boot: &str| sample().state_in(root, Some(boot.into()));
        let unknown = |s: SliceState| matches!(s, SliceState::Unknown(why) if !why.is_empty());
        assert!(unknown(state("this")), "no cgroups are mounted");
        std::fs::write(root.join("cgroup.controllers"), "").unwrap();
        assert_eq!(state("this"), SliceState::Empty, "no such group");
        let dir = sample().dir(root);
        std::fs::create_dir_all(&dir).unwrap();
        let events = dir.join("cgroup.events");
        std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(state("this"), SliceState::Empty);
        std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
        assert_eq!(state("this"), SliceState::Populated);
        assert_eq!(state("another"), SliceState::Empty);
        assert!(unknown(sample().state_in(root, None)));
        std::fs::write(&events, "").unwrap();
        assert!(unknown(state("this")));
        // It opens and cannot be read.
        std::fs::remove_file(&events).unwrap();
        std::fs::create_dir(&events).unwrap();
        assert!(unknown(state("this")));
    }
}
