//! Linux filesystem policy. Build and pin every grant in the supervisor.
//! Require Landlock ABI 3 (including truncate), or fail before starting the command.
use super::{LaunchOptions, Role, Root};
use linux_raw_sys::landlock::*;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

const READ: u32 =
    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_DIR;
const WRITE: u32 = LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE;
// The filesystem rights of ABI 3 occupy consecutive bits through TRUNCATE.
const ALL: u32 = (LANDLOCK_ACCESS_FS_TRUNCATE << 1) - 1;

pub(super) struct Rules {
    fd: OwnedFd,
    scratch: tempfile::TempDir,
    // The granted file the flag named. The child's environment names the same one.
    host_file: Option<std::path::PathBuf>,
}

// Pin the regular file itself. A replacement link must not redirect the grant.
pub(super) fn open_login_file(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular login file"));
    }
    Ok(file)
}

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
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let scratch = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let private = Root::open(scratch.path())?;
        opts.check_readable(&private)?;
        let host_file = opts.host.clone().filter(|_| opts.host_flag);
        let rules = Self {
            fd,
            scratch,
            host_file,
        };
        rules.grant_fd(&private.dir, ALL)?;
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
        // O_PATH follows the resolver link to the file systemd-resolved
        // maintains outside /etc. Grant just the file, not its parent.
        let resolver = Path::new("/etc/resolv.conf");
        if resolver.is_file() {
            rules.grant(resolver, LANDLOCK_ACCESS_FS_READ_FILE)?;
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
        if let Some(path) = &opts.credential {
            rules.grant_fd(&open_login_file(path)?, LANDLOCK_ACCESS_FS_READ_FILE)?;
        }
        if let Some(login) = &opts.agy {
            for file in &login.files {
                rules.grant_fd(file, LANDLOCK_ACCESS_FS_READ_FILE)?;
            }
        }
        // Grant the directories that were checked. A swapped parent must not
        // redirect either kind.
        for root in &opts.writable {
            rules.grant_fd(&root.dir, ALL)?;
        }
        for root in &opts.readable {
            rules.grant_fd(&root.dir, READ)?;
        }
        Ok(rules)
    }

    fn grant(&self, path: &Path, access: u32) -> io::Result<()> {
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)?;
        let rights = if file.metadata()?.is_dir() {
            access
        } else {
            access & !LANDLOCK_ACCESS_FS_READ_DIR
        };
        self.grant_fd(&file, rights)
    }

    fn grant_fd(&self, file: &File, rights: u32) -> io::Result<()> {
        let rule = landlock_path_beneath_attr {
            allowed_access: rights.into(),
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: the ruleset and path descriptors stay open while the kernel copies rule.
        if unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                self.fd.as_raw_fd(),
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
        // Set these only after the supervisor has created its scope report.
        // Keep the report and the caller's other files outside child scratch.
        cmd.env("TMPDIR", self.scratch.path())
            .env("CLAUDE_CODE_TMPDIR", self.scratch.path());
        // The seat reads this file; any hgl-ai command it runs must too, not the
        // default the grant leaves denied.
        if let Some(host) = &self.host_file {
            cmd.env(hgl_ai_kit::settings::HOST_FILE_ENV, host);
        }
        let fd = self.fd.try_clone()?;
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

#[cfg(all(test, feature = "integration"))]
#[test]
fn a_parent_changed_after_the_check_does_not_redirect_a_grant() {
    use super::Profile;
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for tree in ["checked", "other"] {
        for name in ["read", "write"] {
            fs::create_dir_all(root.join(tree).join(name)).unwrap();
            fs::write(root.join(tree).join(name).join("file"), tree).unwrap();
        }
    }
    let program = Path::new("/bin/sh");
    let writable = [root.join("checked/write")];
    let opts = LaunchOptions::new(Profile::Build, &writable, program, &[])
        .unwrap()
        .readable(&[root.join("checked/read")])
        .unwrap();
    fs::rename(root.join("checked"), root.join("moved")).unwrap();
    fs::rename(root.join("other"), root.join("checked")).unwrap();
    let rules = Rules::new(&opts).unwrap();
    let mut cmd = Command::new(program);
    cmd.current_dir("/").arg("-ec").arg(
        r#"cd "$1"
        cat moved/read/file moved/write/file
        echo ok > moved/write/new
        if cat checked/read/file 2>/dev/null; then exit 11; fi
        if (echo no > checked/write/new) 2>/dev/null; then exit 12; fi"#,
    );
    cmd.arg("sh").arg(&root);
    rules.apply(&mut cmd, None).unwrap();
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"checkedchecked");
}
