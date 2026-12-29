//! Linux run slice records written by cap before it starts a command.

use std::{
    ffi::{CString, OsString},
    fs::File,
    io::{self, Read as _, Seek as _},
    os::{fd::FromRawFd as _, unix::ffi::OsStrExt as _},
    path::{Component, Path, PathBuf},
    process::Command,
};

use serde::{Deserialize, Serialize};

pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";
pub const CAP_LEVEL_PREFIX: &str = "hgl_ai_cap_";
const RECORD_LIMIT: usize = 64 << 10;

/// The validated slice of one cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Unchecked")]
pub struct SliceRecord {
    slice: String,
    cgroup: String,
    boot_id: String,
}

#[derive(Deserialize)]
struct Unchecked {
    slice: String,
    cgroup: String,
    boot_id: String,
}

impl TryFrom<Unchecked> for SliceRecord {
    type Error = io::Error;

    fn try_from(value: Unchecked) -> io::Result<Self> {
        Self::new(value.slice, value.cgroup, value.boot_id)
    }
}

/// Whether a name is valid for a systemd slice in cap's naming scheme.
pub fn valid_slice(name: &str) -> bool {
    name.len() <= 255
        && name.len() > ".slice".len()
        && name.ends_with(".slice")
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':'))
}

/// The runtime directory of the current systemd user.
pub fn user_runtime_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions.
    runtime_dir(std::env::var_os("XDG_RUNTIME_DIR"), unsafe {
        libc::getuid()
    })
}

fn runtime_dir(configured: Option<OsString>, uid: libc::uid_t) -> PathBuf {
    configured
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| format!("/run/user/{uid}").into(), PathBuf::from)
}

/// Prepare a runtime CPU weight update for a validated slice.
pub fn user_cpu_weight_command(slice: &str, weight: u32) -> io::Result<Command> {
    cpu_weight_command(slice, weight, user_runtime_dir())
}

fn cpu_weight_command(slice: &str, weight: u32, runtime: PathBuf) -> io::Result<Command> {
    if !valid_slice(slice) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid slice name",
        ));
    }
    let mut command = Command::new("systemctl");
    command
        .args(["--user", "set-property", "--runtime", slice])
        .arg(format!("CPUWeight={weight}"))
        .env("XDG_RUNTIME_DIR", runtime);
    Ok(command)
}

/// What the record proves about the processes in the slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SliceState {
    Empty,
    Populated(PathBuf),
    Unknown(String),
}

impl SliceRecord {
    pub fn new(slice: String, cgroup: String, boot_id: String) -> io::Result<Self> {
        let own_level = slice
            .strip_suffix(".slice")
            .and_then(|name| name.rsplit('-').next())
            .is_some_and(|level| level.starts_with(CAP_LEVEL_PREFIX));
        let group = Path::new(&cgroup);
        if !own_level
            || !valid_slice(&slice)
            || !group.is_absolute()
            || group.components().any(|part| part == Component::ParentDir)
            || cgroup.contains('\0')
            || group.file_name().is_none_or(|name| name != slice.as_str())
            || boot_id.trim().is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid cap slice record",
            ));
        }
        Ok(Self {
            slice,
            cgroup,
            boot_id,
        })
    }

    pub fn slice(&self) -> &str {
        &self.slice
    }

    pub fn cgroup(&self) -> &str {
        &self.cgroup
    }

    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    /// Read a regular file without following links in any component.
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::read_optional(path)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the slice record is empty"))
    }

    /// A zero-byte file is the pre-launch marker. A missing file is an I/O error
    /// so callers can separately handle records from before the marker existed.
    pub fn read_optional(path: &Path) -> io::Result<Option<Self>> {
        let file = open(path, libc::O_NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the slice record is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(RECORD_LIMIT as u64).read_to_end(&mut bytes)?;
        if bytes.len() == RECORD_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the slice record is too long",
            ));
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub fn state(&self) -> SliceState {
        self.state_in(Path::new(CGROUP_ROOT), crate::way::boot_id().as_deref())
    }

    /// Inspect the group under the supplied cgroup v2 root and host boot ID.
    pub fn state_in(&self, root: &Path, boot: Option<&str>) -> SliceState {
        let Some(boot) = boot.filter(|boot| !boot.trim().is_empty()) else {
            return SliceState::Unknown("the boot id of this host cannot be read".into());
        };
        if boot != self.boot_id {
            return SliceState::Empty;
        }

        let dir = root.join(self.cgroup.trim_start_matches('/'));
        match group_state(root, &dir) {
            Ok(false) => SliceState::Empty,
            Ok(true) => SliceState::Populated(dir),
            Err(error) => SliceState::Unknown(format!("{}: {error}", dir.display())),
        }
    }
}

fn group_state(root: &Path, dir: &Path) -> io::Result<bool> {
    match group_events(dir)? {
        Some(events) => populated(&events),
        None => {
            open(&root.join("cgroup.controllers"), libc::O_PATH)?;
            match open(dir, libc::O_PATH | libc::O_DIRECTORY) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
                Ok(_) => Err(io::Error::other("the group has no readable cgroup.events")),
            }
        }
    }
}

/// Open the group's events file for reading or polling.
pub fn group_events(dir: &Path) -> io::Result<Option<File>> {
    match open(&dir.join("cgroup.events"), libc::O_NONBLOCK) {
        Ok(events) if events.metadata()?.is_file() => Ok(Some(events)),
        Ok(_) => Err(io::Error::other("cgroup.events is not a regular file")),
        Err(error) if group_gone(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The kernel reports these errors when a group has been removed.
pub fn group_gone(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENODEV))
}

/// Read the current population from an already opened events file.
pub fn populated(mut events: &File) -> io::Result<bool> {
    let mut text = String::new();
    match events
        .rewind()
        .and_then(|()| events.read_to_string(&mut text))
    {
        Ok(_) => {
            let empty = text.lines().any(|line| line == "populated 0");
            let full = text.lines().any(|line| line == "populated 1");
            match (empty, full) {
                (true, false) => Ok(false),
                (false, true) => Ok(true),
                _ => Err(io::Error::other(
                    "cgroup.events has no unambiguous populated line",
                )),
            }
        }
        Err(error) if group_gone(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn open(path: &Path, flags: libc::c_int) -> io::Result<File> {
    // Linux openat2 uses three consecutive u64 fields: flags, mode, resolve.
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    let how = [
        (flags | libc::O_RDONLY | libc::O_CLOEXEC) as u64,
        0,
        RESOLVE_NO_SYMLINKS,
    ];
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is NUL-terminated and how is a live open_how buffer of the given size.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            how.as_ptr(),
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat2 returns a new owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd as libc::c_int) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt as _, symlink},
    };

    const NAME: &str = "app-hgl_ai_cap_1_0_2.slice";
    const GROUP: &str = "/app.slice/app-hgl_ai_cap_1_0_2.slice";

    fn record() -> SliceRecord {
        SliceRecord::new(NAME.into(), GROUP.into(), "this".into()).unwrap()
    }

    #[test]
    fn prepares_the_user_cpu_weight_command() {
        let slice = "app-hgl_ai_author.slice";
        for (configured, expected) in [
            (Some("/run/example"), "/run/example"),
            (Some(""), "/run/user/1001"),
            (None, "/run/user/1001"),
        ] {
            let runtime = runtime_dir(configured.map(OsString::from), 1001);
            let command = cpu_weight_command(slice, 25, runtime).unwrap();
            assert_eq!(command.get_program(), "systemctl");
            assert!(command.get_args().eq([
                "--user",
                "set-property",
                "--runtime",
                slice,
                "CPUWeight=25",
            ]));
            assert!(command.get_envs().any(|(key, value)| {
                key == "XDG_RUNTIME_DIR" && value == Some(std::ffi::OsStr::new(expected))
            }));
        }
        assert!(cpu_weight_command("--bad.slice", 25, PathBuf::new()).is_err());
    }

    #[test]
    fn reads_records_and_distinguishes_pre_launch_from_missing() {
        let scratch = OwnedDir::new("kit-slice").unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let path = root.join("record");
        assert_eq!(
            SliceRecord::read_optional(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::write(&path, "").unwrap();
        assert_eq!(SliceRecord::read_optional(&path).unwrap(), None);
        assert!(SliceRecord::read(&path).is_err());

        let mut text = serde_json::to_vec(&record()).unwrap();
        text.resize(RECORD_LIMIT - 1, b' ');
        fs::write(&path, &text).unwrap();
        assert_eq!(SliceRecord::read(&path).unwrap(), record());
        for _ in 0..2 {
            text.push(b' ');
            fs::write(&path, &text).unwrap();
            assert!(SliceRecord::read(&path).is_err());
        }
    }

    #[test]
    fn rejects_links_and_non_files() {
        let scratch = OwnedDir::new("kit-slice").unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let path = root.join("record");
        fs::write(&path, serde_json::to_vec(&record()).unwrap()).unwrap();
        let parent = root.join("parent");
        symlink(&root, &parent).unwrap();
        let link = root.join("link");
        symlink(&path, &link).unwrap();
        let dangling = root.join("dangling");
        symlink("missing", &dangling).unwrap();
        for path in [parent.join("record"), link, dangling, root] {
            assert_ne!(
                SliceRecord::read_optional(&path).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    }

    #[test]
    fn only_accepts_the_group_of_one_cap() {
        let outside = format!("/..{GROUP}");
        for (slice, cgroup) in [
            ("app.slice", "/app.slice"),
            (NAME, "/"),
            (NAME, "/app.slice"),
            (NAME, &GROUP[1..]),
            (NAME, outside.as_str()),
            (
                "bad name-hgl_ai_cap_1.slice",
                "/bad name-hgl_ai_cap_1.slice",
            ),
        ] {
            let json = serde_json::json!({"slice": slice, "cgroup": cgroup, "boot_id": "this"});
            assert!(serde_json::from_value::<SliceRecord>(json).is_err());
        }
    }

    #[test]
    fn reports_empty_only_with_evidence() {
        let scratch = OwnedDir::new("kit-slice").unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let record = record();
        let state = || record.state_in(&root, Some("this"));
        assert!(matches!(state(), SliceState::Unknown(_)));
        assert!(matches!(
            record.state_in(&root, None),
            SliceState::Unknown(_)
        ));
        assert_eq!(record.state_in(&root, Some("another")), SliceState::Empty);
        let controllers = root.join("cgroup.controllers");
        fs::write(&controllers, "").unwrap();
        fs::set_permissions(&controllers, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(state(), SliceState::Empty);

        let group = root.join(&GROUP[1..]);
        fs::create_dir_all(&group).unwrap();
        assert!(matches!(state(), SliceState::Unknown(_)));
        let events = group.join("cgroup.events");
        fs::create_dir(&events).unwrap();
        assert!(matches!(state(), SliceState::Unknown(_)));
        fs::remove_dir(&events).unwrap();
        for text in ["", "populated 0\npopulated 1\n"] {
            fs::write(&events, text).unwrap();
            assert!(matches!(state(), SliceState::Unknown(_)));
        }
        fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
        assert_eq!(state(), SliceState::Populated(group));
        fs::remove_file(controllers).unwrap();
        fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(state(), SliceState::Empty);
    }
}
