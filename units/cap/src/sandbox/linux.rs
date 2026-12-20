//! Linux filesystem policy. Build and pin every grant in the supervisor.
//! Require Landlock ABI 3 (including truncate), or fail before starting the command.
use super::{LaunchOptions, Role};
use linux_raw_sys::landlock::*;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

const READ: u32 =
    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_DIR;
const WRITE: u32 = LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE;
// The filesystem rights of ABI 3 occupy consecutive bits through TRUNCATE.
const ALL: u32 = (LANDLOCK_ACCESS_FS_TRUNCATE << 1) - 1;

pub(super) struct Rules(OwnedFd);

impl Rules {
    pub(super) fn new(opts: &LaunchOptions) -> io::Result<Self> {
        let attr = landlock_ruleset_attr {
            handled_access_fs: ALL.into(),
            handled_access_net: 0,
            scoped: 0,
        };
        // SAFETY: attr is initialized and live. Only the filesystem field is used.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr,
                size_of::<u64>(),
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: create_ruleset returned a new descriptor.
        let rules = Self(unsafe { OwnedFd::from_raw_fd(fd as i32) });
        for dir in [
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/etc",
            "/sys/fs/cgroup",
            "/proc",
        ] {
            if Path::new(dir).is_dir() {
                rules.grant(Path::new(dir), READ)?;
            }
        }
        for path in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
            rules.grant(
                Path::new(path),
                LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE,
            )?;
        }
        if opts.role != Role::Fetch
            && let Some(home) = std::env::var_os("HOME")
        {
            for path in [
                ".cargo/bin",
                ".local/bin",
                ".rustup",
                ".local/share/claude/versions",
            ] {
                let path = Path::new(&home).join(path);
                if path.is_dir() && !path.is_symlink() {
                    rules.grant(&path, READ)?;
                }
            }
        }
        for path in opts.read.iter().chain(&opts.host) {
            rules.grant(path, READ)?;
        }
        for path in &opts.writable {
            rules.grant(path, ALL)?;
        }
        Ok(rules)
    }

    fn grant(&self, path: &Path, access: u32) -> io::Result<()> {
        let flags = if access == ALL {
            libc::O_DIRECTORY | libc::O_NOFOLLOW
        } else {
            0
        };
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | flags)
            .open(path)?;
        let rights = if file.metadata()?.is_dir() {
            access
        } else {
            access & !LANDLOCK_ACCESS_FS_READ_DIR
        };
        let rule = landlock_path_beneath_attr {
            allowed_access: rights.into(),
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: the ruleset and path descriptors stay open while the kernel copies rule.
        if unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                self.0.as_raw_fd(),
                landlock_rule_type::LANDLOCK_RULE_PATH_BENEATH as u32,
                &rule,
                0,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn apply(
        &self,
        cmd: &mut Command,
        report: Option<&tempfile::NamedTempFile>,
    ) -> io::Result<()> {
        if let Some(report) = report {
            // Only the supervisor's already-created scope counter file, never its directory.
            self.grant(report.path(), WRITE)?;
        }
        let fd = self.0.try_clone()?;
        // SAFETY: only raw system calls in the child. The descriptor is held
        // through restrict_self and closed on exec. No fallback to an unconfined run.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                    || libc::syscall(libc::SYS_landlock_restrict_self, fd.as_raw_fd(), 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }
}
