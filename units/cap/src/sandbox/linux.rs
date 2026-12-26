//! Linux filesystem, signal and socket policy. Build and pin every grant in the supervisor.
//! Require Landlock ABI 6 (signal scope), or fail before starting the command.
//! The command enters its scope first. A hidden step of cap ([`confine_and_exec`]) then
//! applies the policy to itself and becomes the command, so the command needs no bus.
use super::{LaunchOptions, Role, Root, broker, broker::Served, filter, filter::Sockets};
use linux_raw_sys::landlock::*;
use rustix::fs::{Mode, OFlags};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const READ: u32 =
    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_DIR;
// The filesystem rights of ABI 3 occupy consecutive bits through TRUNCATE.
const ALL: u32 = (LANDLOCK_ACCESS_FS_TRUNCATE << 1) - 1;
// Upper bound on a snapshotted host file so a misconfigured path cannot fill temp storage.
const HOST_FILE_MAX: u64 = 4 << 20;

struct GitView {
    _dir: tempfile::TempDir,
    direct: Option<(PathBuf, PathBuf)>,
    path: Option<OsString>,
}

struct HostSnapshot {
    _dir: tempfile::TempDir,
    path: PathBuf,
    // The caller passed `--host-file`, so the winning flag must also name the snapshot.
    rewrite_flag: bool,
}

pub(super) struct Rules {
    fd: OwnedFd,
    scratch: tempfile::TempDir,
    // Projected read-only Git views kept alive until the run ends.
    git_view: Option<GitView>,
    // Private read-only snapshot of the seat's host file kept alive until the run ends.
    host_snapshot: Option<HostSnapshot>,
    // What the supervisor does for the run while it runs.
    served: Option<Arc<Served>>,
    // Whether the run may make the network's sockets.
    network: bool,
}

/// Query the kernel's Landlock ABI version without creating a ruleset.
pub(crate) fn landlock_abi() -> io::Result<u32> {
    // SAFETY: NULL attr with size 0 and LANDLOCK_CREATE_RULESET_VERSION queries
    // the highest supported ABI version without modifying process state.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<landlock_ruleset_attr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION as libc::c_uint,
        )
    };
    if abi < 0 {
        return Err(io::Error::last_os_error());
    }
    u32::try_from(abi).map_err(|_| io::Error::other("invalid Landlock ABI version"))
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

// Copy the seat's host file into a private per-run read-only file so atomic
// replacement of the live host.toml never breaks a running turn.
fn snapshot_host_file(
    source: &Path,
    temp_root: &Path,
    rewrite_flag: bool,
    max_bytes: u64,
    check_dir: impl FnOnce(&Root) -> io::Result<()>,
) -> io::Result<(HostSnapshot, File)> {
    let dir = tempfile::Builder::new()
        .prefix("cap-host-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(temp_root)?;
    let snap_root = Root::open(dir.path())?;
    check_dir(&snap_root)?;
    let src_fd = rustix::fs::open(
        source,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let src = File::from(src_fd);
    if !src.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular host file"));
    }
    let dst_fd = rustix::fs::openat(
        &snap_root.dir,
        "host.toml",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR,
    )?;
    let mut dst = File::from(dst_fd);
    let copied = io::copy(&mut src.take(max_bytes.saturating_add(1)), &mut dst)?;
    if copied > max_bytes {
        return Err(io::Error::other("host file exceeds maximum snapshot size"));
    }
    dst.flush()?;
    dst.set_permissions(std::fs::Permissions::from_mode(0o400))?;
    drop(dst);
    let pinned_fd = rustix::fs::openat(
        &snap_root.dir,
        "host.toml",
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let path = snap_root.path.join("host.toml");
    Ok((
        HostSnapshot {
            _dir: dir,
            path,
            rewrite_flag,
        },
        File::from(pinned_fd),
    ))
}

impl Rules {
    pub(super) fn new(opts: &LaunchOptions, program: &Path) -> io::Result<Self> {
        if opts.sockets.is_some() {
            broker::supported()?;
        }
        let attr = landlock_ruleset_attr {
            handled_access_fs: ALL.into(),
            handled_access_net: 0,
            // Every seat of a host is one account, so its user ID stops no signal. The run
            // reaches its own processes and those of a sandbox inside it (hgl-ai#3067).
            scoped: LANDLOCK_SCOPE_SIGNAL.into(),
        };
        // SAFETY: attr is initialized and live, and the size is its own.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr,
                size_of::<landlock_ruleset_attr>(),
                0,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            // An older kernel does not know the field that holds the scope.
            return Err(if error.raw_os_error() == Some(libc::E2BIG) {
                io::Error::other("the sandbox needs Linux 6.12 or later (Landlock ABI 6)")
            } else {
                error
            });
        }
        // SAFETY: create_ruleset returned a new descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let temp_root = std::env::temp_dir().canonicalize()?;
        let scratch = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&temp_root)?;
        let private = Root::open(scratch.path())?;
        opts.check_readable(&private)?;
        // Landlock does not restrict a change of mode or times (hgl-ai#3573).
        let served = if opts.role == Role::Source {
            let mut roots = vec![private.again()?];
            for root in &opts.writable {
                roots.push(root.again()?);
            }
            Some(Served::Metadata(roots))
        } else {
            opts.sockets.clone().map(Served::Sockets)
        };
        let mut rules = Self {
            fd,
            scratch,
            git_view: None,
            host_snapshot: None,
            served: served.map(Arc::new),
            network: opts.role != Role::Source,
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
        // A pseudo-terminal's other end is made below /dev/pts, so the run's own cannot be
        // told from the account's others. No listing (hgl-ai#3633).
        if opts.terminal {
            for path in ["/dev/ptmx", "/dev/pts"] {
                rules.grant(
                    Path::new(path),
                    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE,
                )?;
            }
        }
        if opts.home_tools()
            && let Some(home) = std::env::var_os("HOME")
        {
            for path in [
                ".cargo/bin",
                ".local/bin",
                ".rustup",
                ".local/share/claude/versions",
                // The Rust of a Mac build home (hgl-ai#4540).
                "toolchain",
            ] {
                let path = Path::new(&home).join(path);
                if path.is_dir() && !path.is_symlink() {
                    rules.grant(&path, READ)?;
                }
            }
        }
        for path in &opts.read {
            if opts.pinned_cwds.iter().any(|root| root.path == *path) {
                continue;
            }
            rules.grant(path, READ)?;
        }
        if let Some(host) = &opts.host {
            if temp_root.parent().is_some() {
                opts.check_scratch_parent(Some(&Root::open(&temp_root)?))?;
            }
            let check = |dir: &Root| opts.check_host_snapshot(dir, &private);
            let (snapshot, pinned) =
                snapshot_host_file(host, &temp_root, opts.host_flag, HOST_FILE_MAX, check)?;
            rules.grant_fd(&pinned, LANDLOCK_ACCESS_FS_READ_FILE)?;
            rules.host_snapshot = Some(snapshot);
        }
        for root in &opts.pinned_cwds {
            rules.grant_fd(&root.dir, READ)?;
        }
        let grants: Vec<_> = opts.git.iter().filter_map(|g| g.grant.as_ref()).collect();
        if !grants.is_empty() {
            let (direct_git, path_git) = super::git::resolve_git_executables(program)?;
            if direct_git.is_some() || path_git.is_some() {
                let exe = std::env::current_exe()?;
                let view_tmp = tempfile::Builder::new()
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(&temp_root)?;
                let view = super::git::materialize_all(
                    view_tmp.path(),
                    &grants,
                    &exe,
                    direct_git.as_deref(),
                    path_git.as_deref(),
                )?;
                let view_root = Root::open(&view.root)?;
                rules.grant_fd(&view_root.dir, READ)?;
                rules.grant(&exe, READ)?;
                if let Some(path_git) = &path_git {
                    rules.grant(path_git, READ)?;
                }
                for grant in &grants {
                    for dir in &grant.dirs {
                        rules.grant_fd(&dir.dir, READ)?;
                    }
                    for file in &grant.files {
                        rules.grant_fd(file, LANDLOCK_ACCESS_FS_READ_FILE)?;
                    }
                }
                let direct = direct_git.zip(view.direct_shim);
                let path = view
                    .bin_dir
                    .as_deref()
                    .map(super::git::prepend_path)
                    .transpose()?;
                rules.git_view = Some(GitView {
                    _dir: view_tmp,
                    direct,
                    path,
                });
            }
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

    pub(super) fn direct_git_shim(&self, program: &Path) -> Option<&Path> {
        self.git_view
            .as_ref()
            .and_then(|view| view.direct.as_ref())
            .filter(|(selected, _)| selected == program)
            .map(|(_, shim)| shim.as_path())
    }

    /// The hidden step for one start of the command. It inherits the ruleset and the
    /// refusal pipe, and opens nothing by name.
    pub(super) fn step(&self) -> io::Result<Step> {
        let mut ends = [0; 2];
        // SAFETY: ends has room for the two descriptors.
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 returned two new descriptors.
        let [read, write] = ends.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let served = match &self.served {
            Some(served) => {
                let (ours, its) = UnixStream::pair()?;
                Some((above_shell(&its.into())?, ours, served.clone()))
            }
            None => None,
        };
        let host_file = self.host_snapshot.as_ref().map(|s| s.path.clone());
        let rewrite_host_flag = self.host_snapshot.as_ref().is_some_and(|s| s.rewrite_flag);
        Ok(Step {
            program: std::env::current_exe()?,
            ruleset: above_shell(&self.fd)?,
            refused: above_shell(&write)?,
            refusal: Refusal {
                pipe: read.into(),
                calls: Arc::default(),
            },
            scratch: self.scratch.path().into(),
            git_path: self.git_view.as_ref().and_then(|view| view.path.clone()),
            host_file,
            rewrite_host_flag,
            served,
            network: self.network,
        })
    }
}

// The scope's shell uses descriptors 3 and 9. Keep clear of any it could pick.
fn above_shell(fd: &OwnedFd) -> io::Result<OwnedFd> {
    // SAFETY: duplicates a live descriptor.
    let new = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64) };
    if new < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

pub(crate) struct Step {
    program: PathBuf,
    ruleset: OwnedFd,
    refused: OwnedFd,
    refusal: Refusal,
    scratch: PathBuf,
    git_path: Option<OsString>,
    host_file: Option<PathBuf>,
    rewrite_host_flag: bool,
    // The step's end of the line, the supervisor's, and what it serves.
    served: Option<(OwnedFd, UnixStream, Arc<Served>)>,
    network: bool,
}

impl Step {
    /// The step's command line, with the command after it.
    pub(crate) fn wrap(
        &self,
        program: OsString,
        mut args: Vec<OsString>,
    ) -> (OsString, Vec<OsString>) {
        if self.rewrite_host_flag
            && let Some(host) = &self.host_file
        {
            super::rewrite_host_file_arg(&mut args, host);
        }
        let mut line: Vec<OsString> = vec![
            STEP.into(),
            "--ruleset".into(),
            self.ruleset.as_raw_fd().to_string().into(),
            "--refused".into(),
            self.refused.as_raw_fd().to_string().into(),
        ];
        if let Some((its, ..)) = &self.served {
            line.extend(["--supervisor".into(), its.as_raw_fd().to_string().into()]);
        }
        if !self.network {
            line.push("--no-network".into());
        }
        line.extend(["--".into(), program]);
        line.extend(args);
        (self.program.clone().into(), line)
    }

    /// Call after the supervisor has created its scope report, so that the report and the
    /// caller's other files stay outside the child's scratch.
    pub(crate) fn inherit(&self, cmd: &mut Command) {
        cmd.env("TMPDIR", &self.scratch)
            .env("CLAUDE_CODE_TMPDIR", &self.scratch);
        if let Some(path) = &self.git_path {
            cmd.env("PATH", path);
        }
        // Point the seat and any command it runs at the private read-only snapshot,
        // never at the live host.toml inode.
        if let Some(host) = &self.host_file {
            cmd.env(hgl_ai_kit::settings::HOST_FILE_ENV, host);
        }
        let its = self.served.as_ref().map(|(its, ..)| its.as_raw_fd());
        let fds = [
            Some(self.ruleset.as_raw_fd()),
            Some(self.refused.as_raw_fd()),
            its,
        ];
        // SAFETY: only fcntl in the child. This Step keeps the descriptors open.
        unsafe {
            cmd.pre_exec(move || {
                for fd in fds.into_iter().flatten() {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }

    /// Once the command is spawned: close this process's copies, serve the run
    /// and keep the read end.
    pub(crate) fn started(self) -> Refusal {
        if let Some((its, ours, served)) = self.served {
            drop(its);
            // Without the thread the line closes, and the step refuses to start.
            let _ = broker::serve(served, ours, self.refusal.calls.clone());
        }
        self.refusal
    }
}

/// Why the step did not start the command, if it did not, and what the supervisor of its
/// sockets refused.
pub(crate) struct Refusal {
    pipe: File,
    calls: Arc<broker::Refused>,
}

impl Refusal {
    /// The socket calls that a limit refused, and the limit.
    pub(crate) fn calls(&self) -> Option<String> {
        self.calls.text()
    }

    /// The exit status and the message. Call once the run has ended.
    pub(crate) fn read(mut self) -> Option<(i32, String)> {
        // One write of the step, below the size a pipe keeps whole.
        let mut buf = [0; REFUSAL_MAX];
        let n = self.pipe.read(&mut buf).ok().filter(|n| *n > 0)?;
        let text = String::from_utf8_lossy(&buf[..n]);
        let (code, message) = text.split_once(' ')?;
        Some((code.parse().ok()?, message.to_owned()))
    }
}

const REFUSAL_MAX: usize = 4096;

/// The hidden command's name.
pub const STEP: &str = "cap-step";

/// Confine this process with the inherited ruleset and the socket filter, then become the
/// command. It can only take rights away: without a ruleset there is no command. Returns
/// the exit status when the command did not start; the supervisor reports why.
pub fn confine_and_exec(
    ruleset: RawFd,
    refused: RawFd,
    supervisor: Option<RawFd>,
    no_network: bool,
    command: &[OsString],
) -> i32 {
    let (code, message) = match start(ruleset, supervisor, no_network, command) {
        Ok(never) => match never {},
        Err(refusal) => refusal,
    };
    let text = format!("{code} {message}");
    let text = &text.as_bytes()[..text.len().min(REFUSAL_MAX)];
    // SAFETY: writes a live buffer; a bad descriptor is only an error.
    let sent =
        refused > 2 && unsafe { libc::write(refused, text.as_ptr().cast(), text.len()) } >= 0;
    if !sent {
        eprintln!("{}: {message}", crate::PREFIX);
    }
    code
}

fn start(
    ruleset: RawFd,
    supervisor: Option<RawFd>,
    no_network: bool,
    command: &[OsString],
) -> Result<std::convert::Infallible, (i32, String)> {
    let sandbox = |e: io::Error| (1, format!("cannot apply the sandbox: {e}"));
    let (program, args) = command
        .split_first()
        .ok_or_else(|| (2, "no command to run".to_owned()))?;
    // The command gets standard input, output and error only. The filter does not stop it
    // using a socket that the caller left open.
    // SAFETY: only marks descriptors, for this process, to close at exec.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } < 0
    {
        return Err(sandbox(io::Error::last_os_error()));
    }
    let (allow, asks) = match (no_network, supervisor) {
        (true, Some(line)) => (Sockets::None, Some((line, filter::metadata()))),
        // Nobody would check the changes of mode and times.
        (true, None) => return Err(sandbox(io::Error::other("no supervisor"))),
        (false, Some(line)) => (Sockets::Asked, Some((line, filter::addresses()))),
        (false, None) => (Sockets::Network, None),
    };
    let asks = match asks {
        Some((line, asks)) => Some((line, asks.map_err(sandbox)?)),
        None => None,
    };
    let filter = filter::sockets(allow).map_err(sandbox)?;
    restrict(ruleset, asks, &filter).map_err(sandbox)?;
    let mut error = Command::new(program).args(args).exec();
    if error.raw_os_error() == Some(libc::ENOEXEC) {
        // A script with no `#!` line: run it as a shell does.
        error = Command::new("/bin/sh").arg(program).args(args).exec();
    }
    let (code, reason) = crate::exec_error(&error);
    Err((
        code,
        format!("{}: {reason}", program.to_string_lossy().escape_debug()),
    ))
}

/// Confine the calling thread and what it starts. No fallback to an unconfined run.
fn restrict(
    ruleset: RawFd,
    asks: Option<(RawFd, Vec<libc::sock_filter>)>,
    filter: &[libc::sock_filter],
) -> io::Result<()> {
    // SAFETY: only raw system calls on a live descriptor and a live filter.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
            || libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if let Some((line, asks)) = asks {
        broker::ask(line, &asks)?;
    }
    filter::install(filter)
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
    let rules = Rules::new(&opts, program).unwrap();
    let mut cmd = Command::new(program);
    cmd.current_dir("/").arg("-ec").arg(
        r#"cd "$1"
        cat moved/read/file moved/write/file
        echo ok > moved/write/new
        if cat checked/read/file 2>/dev/null; then exit 11; fi
        if (echo no > checked/write/new) 2>/dev/null; then exit 12; fi"#,
    );
    cmd.arg("sh").arg(&root);
    let filter = filter::sockets(Sockets::Network).unwrap();
    let fd = rules.fd.as_raw_fd();
    // SAFETY: only raw system calls in the child. `rules` outlives it.
    unsafe {
        cmd.pre_exec(move || restrict(fd, None, &filter));
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"checkedchecked");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn snapshot_host_file_is_private_read_only_and_survives_atomic_replace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let live = root.join("host.toml");
        fs::write(&live, "v1\n").unwrap();

        let ok = |_: &Root| Ok(());
        let res = snapshot_host_file(&live, &root, true, HOST_FILE_MAX, ok);
        let (snapshot, pinned) = res.unwrap();
        assert!(snapshot.rewrite_flag);
        let dir_mode = snapshot.path.parent().unwrap().metadata().unwrap().mode() & 0o777;
        let file_mode = snapshot.path.metadata().unwrap().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o400);
        let snap_ino = snapshot.path.metadata().unwrap().ino();
        assert_eq!(pinned.metadata().unwrap().ino(), snap_ino);
        assert_ne!(snap_ino, live.metadata().unwrap().ino());

        let next = root.join("host.toml.next");
        fs::write(&next, "v2\n").unwrap();
        fs::rename(&next, &live).unwrap();
        assert_eq!(fs::read_to_string(&snapshot.path).unwrap(), "v1\n");

        let path = snapshot.path.clone();
        let dir = path.parent().unwrap().to_path_buf();
        drop(snapshot);
        assert!(!path.exists());
        assert!(!dir.exists());
    }

    #[test]
    fn snapshot_host_file_rejects_symlinks_directories_and_oversized_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let live = root.join("host.toml");
        fs::write(&live, "0123456789abcdefX").unwrap();
        let ok = |_: &Root| Ok(());

        let link = root.join("link.toml");
        symlink(&live, &link).unwrap();
        assert!(snapshot_host_file(&link, &root, false, HOST_FILE_MAX, ok).is_err());

        let sub = root.join("dir");
        fs::create_dir(&sub).unwrap();
        assert!(snapshot_host_file(&sub, &root, false, HOST_FILE_MAX, ok).is_err());

        assert!(snapshot_host_file(&live, &root, false, 16, ok).is_err());
        assert!(snapshot_host_file(&live, &root, false, 17, ok).is_ok());
    }

    #[test]
    fn snapshot_host_file_rejects_directory_overlapping_a_writable_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let writable = root.join("writable");
        let sub = writable.join("sub");
        let scratch = root.join("scratch");
        for dir in [&sub, &scratch] {
            fs::create_dir_all(dir).unwrap();
        }
        let live = root.join("host.toml");
        fs::write(&live, "v1\n").unwrap();
        let program = root.join("seat-agy");
        fs::write(&program, []).unwrap();

        let opts = LaunchOptions::with_home(
            crate::sandbox::Profile::Reviewer,
            std::slice::from_ref(&writable),
            &program,
            &["--host-file".into(), live.clone().into(), "run".into()],
            Some(root.clone()),
        )
        .unwrap();
        let scratch_root = Root::open(&scratch).unwrap();
        let check = |dir: &Root| opts.check_host_snapshot(dir, &scratch_root);

        for parent in [&writable, &sub, &scratch] {
            let res = snapshot_host_file(&live, parent, true, HOST_FILE_MAX, check);
            let err = res.err().unwrap().to_string();
            assert_eq!(
                err,
                "host file snapshot directory overlaps a writable directory"
            );
        }
        assert!(fs::read_dir(&sub).unwrap().next().is_none());
        assert!(fs::read_dir(&scratch).unwrap().next().is_none());
    }
}
