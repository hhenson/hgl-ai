//! The slice of a run, told to cap's caller before the command starts (hgl-ai#6111): the
//! file that `--slice-record` writes, and what its reader learns of the run from it.
//!
//! Nothing leaves the slice by a new session, closed descriptors or another environment.
//! While cap itself runs, an empty slice may still get its command. Once cap is gone, a
//! slice found empty stays empty.

use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::{Deserialize, Serialize};

const CGROUPS: &str = "/sys/fs/cgroup";

/// The slice of one run. Each value names the slice of a cap, however it was made: what is
/// in there can be killed ([`SliceRecord::end`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Unchecked")]
pub struct SliceRecord {
    slice: String,
    cgroup: String,
    boot_id: String,
}

/// A [`SliceRecord`] as a file has it.
#[derive(Deserialize)]
struct Unchecked {
    slice: String,
    cgroup: String,
    boot_id: String,
}

impl TryFrom<Unchecked> for SliceRecord {
    type Error = &'static str;

    fn try_from(from: Unchecked) -> Result<Self, Self::Error> {
        let Unchecked {
            slice,
            cgroup,
            boot_id,
        } = from;
        if !names_a_cap(&slice, &cgroup) {
            return Err("the record names no slice of a cap");
        }
        Ok(Self {
            slice,
            cgroup,
            boot_id,
        })
    }
}

/// Whether `slice` is that of one cap, and `cgroup` its group.
fn names_a_cap(slice: &str, cgroup: &str) -> bool {
    let own_level = slice
        .strip_suffix(".slice")
        .and_then(|s| s.rsplit('-').next())
        .is_some_and(|level| level.starts_with(&crate::cap_level("")));
    let group = Path::new(cgroup);
    own_level
        && crate::valid_slice(slice)
        && group.is_absolute()
        && !group.components().any(|c| c == Component::ParentDir)
        && group.file_name().is_some_and(|n| n == slice)
}

/// Open for reading, with no link anywhere in `path`.
fn open(path: &Path, flags: OFlags) -> io::Result<File> {
    let flags = flags | OFlags::RDONLY | OFlags::CLOEXEC;
    let fd = openat2(CWD, path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)?;
    Ok(fd.into())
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
    /// The name of the unit.
    pub fn slice(&self) -> &str {
        &self.slice
    }

    /// Its cgroup below `/sys/fs/cgroup`, with a leading slash as in `/proc/PID/cgroup`.
    pub fn cgroup(&self) -> &str {
        &self.cgroup
    }

    /// The boot it was made in: no slice outlives that.
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    /// Read the file that `--slice-record` wrote. A link anywhere in `path`, and a record
    /// that names no slice of a cap, are errors.
    pub fn read(path: &Path) -> io::Result<SliceRecord> {
        let file = open(path, OFlags::NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("the slice record is not a regular file"));
        }
        Ok(serde_json::from_reader(io::Read::take(
            file,
            crate::SMALL_READ,
        ))?)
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

    /// Whole or not at all, also after a crash. No link in the way to the directory is
    /// followed. That one directory gets the new file, the rename and the sync, whatever
    /// takes its name meanwhile. The rename replaces a link at `path` itself.
    fn write(&self, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            // `Path` leaves out what makes `name/` and `name/.` a directory.
            .filter(|name| {
                let last = path.as_os_str().as_bytes().rsplit(|b| *b == b'/').next();
                last == Some(name.as_bytes())
            })
            .ok_or_else(|| io::Error::other("the path names no file"))?;
        let parent = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let dir = open(parent, OFlags::DIRECTORY)?;
        let held = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let mut file = tempfile::Builder::new()
            .prefix(".slice-record-")
            .tempfile_in(&held)?;
        let mut text = serde_json::to_vec(self)?;
        text.push(b'\n');
        file.write_all(&text)?;
        file.as_file().sync_all()?;
        file.persist(held.join(name)).map_err(|e| e.error)?;
        dir.sync_all()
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
    let cgroup = dir
        .to_str()
        .and_then(|d| d.strip_prefix(CGROUPS))
        .ok_or_else(|| io::Error::other("its path is not below /sys/fs/cgroup"))?;
    let made = Unchecked {
        slice: name.to_owned(),
        cgroup: cgroup.to_owned(),
        boot_id: hgl_ai_kit::way::boot_id().ok_or_else(|| io::Error::other("no boot id"))?,
    };
    SliceRecord::try_from(made).map_err(io::Error::other)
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
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let (path, other) = (dir.join("record"), dir.join("other"));
        std::fs::write(&other, "kept").unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        sample().write(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "kept");
        assert_eq!(SliceRecord::read(&path).unwrap(), sample());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(SliceRecord::read(&link).is_err());
        // One that cannot take its place leaves nothing behind.
        let taken = dir.join("taken");
        std::fs::create_dir(&taken).unwrap();
        assert!(sample().write(&taken).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
    }

    #[test]
    fn a_path_that_names_a_directory_replaces_no_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let keep = dir.join("keep");
        std::fs::write(&keep, "kept").unwrap();
        for end in ["/", "//", "/.", "/./", "/.."] {
            let path = PathBuf::from(format!("{}{end}", keep.display()));
            assert!(sample().write(&path).is_err(), "{end}");
            assert_eq!(std::fs::read_to_string(&keep).unwrap(), "kept", "{end}");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A dot before the name changes nothing.
        sample().write(&dir.join("./keep")).unwrap();
        assert_eq!(SliceRecord::read(&keep).unwrap(), sample());
    }

    #[test]
    fn no_link_on_the_way_to_a_record_is_followed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let real = dir.join("real");
        std::fs::create_dir_all(real.join("below")).unwrap();
        std::os::unix::fs::symlink(&real, dir.join("alias")).unwrap();
        for (direct, linked) in [
            ("real/record", "alias/record"),
            ("real/below/record", "alias/below/record"),
        ] {
            let (direct, linked) = (dir.join(direct), dir.join(linked));
            assert!(sample().write(&linked).is_err());
            assert!(!direct.exists());
            sample().write(&direct).unwrap();
            assert!(SliceRecord::read(&linked).is_err());
            assert_eq!(SliceRecord::read(&direct).unwrap(), sample());
        }
    }

    #[test]
    fn a_record_of_anything_but_a_caps_slice_is_refused() {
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
            // `read` parses the file in the same way.
            let text = serde_json::json!({"slice": slice, "cgroup": cgroup, "boot_id": "this"});
            let read = serde_json::from_value::<SliceRecord>(text);
            assert!(read.is_err(), "{slice} {cgroup}");
        }
        let own = serde_json::to_value(sample()).unwrap();
        assert_eq!(
            serde_json::from_value::<SliceRecord>(own).unwrap(),
            sample()
        );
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
