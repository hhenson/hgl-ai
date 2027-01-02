//! Assemble the #404 Seatbelt fragments in memory. Profile text never comes
//! from the checkout. All variable paths are sandbox-exec parameters.
pub mod compiler;
pub mod probe;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

macro_rules! part {
    ($part:literal) => {
        include_str!(concat!("profiles/", $part, ".sb"))
    };
}

pub const EXEC: &str = "/usr/bin/sandbox-exec";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Seat,
    BuilderStep,
    /// The builder's dependency fetch (hgl-ai#555): network, the checkout read only,
    /// and writes to the fetch cache and its own scratch only.
    Fetch,
    /// A recipe source's listing and extraction (hgl-ai#3097): its run directory, read
    /// and write, and no network.
    Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    MultiUser,
    SingleUser,
}

/// The directory of the service's HOME that only a single-user install makes.
pub const SINGLE_USER_DIR: &str = "single-user";
/// Set by roles in every turn: the loopback address of the turn's bridge.
pub const ENDPOINT_ENV: &str = "HGL_AI_NOTE_ENDPOINT";
/// Kernel-inherited `mach-lookup` markers queried via `sandbox_check` by nested macOS
/// caps to distinguish an admission-off host (`shares_dir` unset) from an outer cap
/// holding a share, without files on disk and surviving `env -i`.
#[cfg(any(target_os = "macos", test))]
pub(crate) const ADMISSION_UNSET_MARKER: &str = "org.hgl-ai.cap.admission-unset";
#[cfg(any(target_os = "macos", test))]
pub(crate) const ADMISSION_HELD_MARKER: &str = "org.hgl-ai.cap.admission-held";

/// What the rules of a run depend on beside its profile (hgl-ai#5423).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stack {
    pub mode: Mode,
    /// The hub port of a seat's rules. Under [`Mode::SingleUser`] it is the only
    /// loopback port that a seat can connect to.
    pub seat_port: u16,
}

impl Stack {
    pub const MULTI_USER: Self = Self {
        mode: Mode::MultiUser,
        seat_port: 443,
    };

    /// The stack whose service has `home`. Only a home that is there and has no
    /// [`SINGLE_USER_DIR`] is multi-user: whatever leaves that open is an error, never
    /// the weaker rules. `endpoint` is the value of [`ENDPOINT_ENV`].
    pub fn detect(home: &Path, endpoint: Option<&OsStr>) -> io::Result<Self> {
        let unclear = |why: &str| {
            io::Error::other(format!(
                "cannot tell whether this is a single-user stack: {why}"
            ))
        };
        let home_dir = fs::metadata(home).map_err(|e| unclear(&format!("service HOME: {e}")))?;
        if !home_dir.is_dir() {
            return Err(unclear("service HOME is no directory"));
        }
        match fs::symlink_metadata(home.join(SINGLE_USER_DIR)) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(unclear("single-user in the service HOME is no directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::MULTI_USER),
            Err(e) => {
                return Err(unclear(&format!("single-user in the service HOME: {e}")));
            }
        }
        let seat_port = match endpoint {
            None => Self::MULTI_USER.seat_port,
            Some(address) => address
                .to_str()
                .and_then(|a| a.parse::<std::net::SocketAddr>().ok())
                .filter(|a| a.ip().is_loopback())
                .ok_or_else(|| io::Error::other(format!("{ENDPOINT_ENV} is no loopback address")))?
                .port(),
        };
        Ok(Self {
            mode: Mode::SingleUser,
            seat_port,
        })
    }
}

#[derive(Clone, Copy)]
pub enum Network {
    Seat(u16),
    LoopbackSeat(u16),
    Local(u16),
    Proxy(u16),
    /// The dependency fetch: HTTPS to non-loopback hosts, and DNS.
    Fetch,
    /// No network at all, loopback included (a recipe source's extraction).
    None,
}

impl Network {
    /// Use the same address parser as the client. A local hub needs no remote grant.
    pub fn seat(url: &str) -> io::Result<Self> {
        let addr = url
            .parse::<async_nats::ServerAddr>()
            .map_err(|_| io::Error::other("invalid seat hub address"))?;
        let host = addr.host().trim_matches(['[', ']']);
        Ok(
            if host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            {
                Self::LoopbackSeat(addr.port())
            } else {
                Self::Seat(addr.port())
            },
        )
    }
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Seat => "seat",
            Self::BuilderStep => "builder-step",
            Self::Fetch => "fetch",
            Self::Source => "source",
        }
    }
}

pub fn service_home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("service HOME is missing"))
}
fn escape_ere(path: &str) -> String {
    let mut literal = String::new();
    for c in path.chars() {
        if r"[]\.^$*+?(){}|".contains(c) {
            literal.push('\\');
        }
        literal.push(c);
    }
    literal
}

/// A checkout's .git entries, at any depth, as an extended regular expression.
pub(crate) fn git_entries(checkout: &Path) -> io::Result<OsString> {
    let utf8 = checkout
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF8 checkout path"))?;
    Ok(format!("{}/(.*/)?\\.git", escape_ere(utf8)).into())
}

/// Installed role supervisors apply a fresh profile for every child. Foreground
/// tools and test services can inherit a sandbox confirmed by the kernel.
pub fn needs_profile(required: bool) -> io::Result<bool> {
    profile_policy(cfg!(target_os = "macos"), required, probe::is_confined)
}

fn profile_policy(
    macos: bool,
    required: bool,
    confined: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    if !macos || required {
        return Ok(macos);
    }
    Ok(!confined()?)
}

fn check_canonical(path: &Path) -> io::Result<()> {
    use std::path::Component;
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(io::Error::other("a resolved grant must be canonical"));
    }
    Ok(())
}

/// Resolve the supervisor's parent, but never follow a writable grant itself
/// to a different tree between launches.
pub(crate) fn writable_root(path: &Path) -> io::Result<PathBuf> {
    let invalid = || io::Error::other("expected a real Seatbelt grant directory");
    let pinned = match path.file_name() {
        Some(name) => path
            .parent()
            .ok_or_else(invalid)?
            .canonicalize()?
            .join(name),
        // A final `..` names a real directory, never a link.
        None => path.canonicalize()?,
    };
    if pinned.parent().is_none() || !fs::symlink_metadata(&pinned)?.is_dir() {
        return Err(invalid());
    }
    Ok(pinned)
}

/// Retain the unique scratch directory until the child has exited.
pub struct Launch {
    _scratch: TempDir,
    home_dir: fs::File,
    profile: String,
    final_rules: String,
    params: Vec<(String, OsString)>,
    pub env: Vec<(OsString, OsString)>,
}

impl Launch {
    pub fn prepare(
        role: Role,
        network: Network,
        mode: Mode,
        work: &Path,
        cache: &Path,
        scratch_parent: &Path,
        cli_state: Option<&Path>,
    ) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::OpenOptionsExt;
        let work = writable_root(work)?;
        let cache = writable_root(cache)?;
        let parent = writable_root(scratch_parent)?;
        let dir = tempfile::Builder::new()
            .prefix("seatbelt-")
            .tempdir_in(parent)?;
        let tmp = dir.path().to_path_buf();
        let home = tmp.join("home");
        // Hold the directory while initializing it. A concurrent rename inside
        // a shared checkout must not redirect supervisor writes elsewhere.
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let tmp_dir = fs::File::options()
            .read(true)
            .custom_flags(flags)
            .open(&tmp)?;
        // SAFETY: tmp_dir stays open and "home" is a single, terminated name.
        if unsafe { libc::mkdirat(tmp_dir.as_raw_fd(), c"home".as_ptr(), 0o700) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { libc::openat(tmp_dir.as_raw_fd(), c"home".as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat just returned this owned directory descriptor.
        let home_dir = unsafe { fs::File::from_raw_fd(fd) };
        let mut launch = Self {
            _scratch: dir,
            home_dir,
            profile: format!(
                "{}\n{}\n",
                // The fetch composes its own base, not common.sb (invariants B). The
                // extraction needs no more than that.
                if matches!(role, Role::Fetch | Role::Source) {
                    part!("fetch-base")
                } else {
                    part!("common")
                },
                match role {
                    Role::Seat => part!("role-seat"),
                    Role::BuilderStep => part!("role-builder-step"),
                    Role::Fetch => part!("role-fetch"),
                    Role::Source => part!("role-source"),
                }
            ),
            final_rules: format!(
                "{}\n{}",
                match network {
                    Network::Seat(_) | Network::LoopbackSeat(_) => part!("net-seat"),
                    Network::Local(_) => part!("net-local"),
                    Network::Proxy(_) => part!("net-proxy"),
                    Network::Fetch => part!("net-fetch"),
                    Network::None => part!("net-none"),
                },
                part!("deny-last")
            ),
            params: Vec::new(),
            env: Vec::new(),
        };
        if mode == Mode::SingleUser {
            launch.final_rules.push_str(part!("single-user"));
            if role == Role::Seat {
                launch.final_rules.push_str(part!("single-user-seat"));
            }
        }
        let state = cli_state
            .map(writable_root)
            .transpose()?
            .unwrap_or_else(|| home.clone());
        // The contract grants only named roots, never the account's shared caches.
        for (key, path) in [
            ("SYSTEM_LIBRARY", PathBuf::from("/Library")),
            ("WORK", work.clone()),
            ("CACHE", cache),
            ("TMP", tmp.clone()),
            ("DARWIN_TMP", tmp.clone()),
            ("DARWIN_CACHE", tmp.clone()),
            ("CLI_STATE", state),
            ("HUB_CONFIG", home.clone()),
        ] {
            launch.params.push((key.into(), path.into_os_string()));
        }
        if role == Role::Fetch {
            // Never read by a fetch.
            launch
                .params
                .push(("WORK_GIT_RE".into(), git_entries(&work)?));
        }
        match network {
            Network::Seat(port) | Network::LoopbackSeat(port) => {
                if matches!(port, 0 | 22) {
                    return Err(io::Error::other("hub port conflicts with Seatbelt policy"));
                }
                let scope = if matches!(network, Network::LoopbackSeat(_)) {
                    "localhost"
                } else {
                    "*"
                };
                launch
                    .params
                    .push(("HUB_REMOTE".into(), format!("{scope}:{port}").into()));
                launch
                    .params
                    .push(("HUB_PORT".into(), port.to_string().into()));
            }
            Network::Local(port) => {
                launch
                    .params
                    .push(("PROXY_PORT".into(), port.to_string().into()));
            }
            Network::Proxy(_) | Network::Fetch | Network::None => {}
        }
        launch.set_env("HOME", &home);
        launch.set_env("TMPDIR", &tmp);
        launch.set_env("CLAUDE_CODE_TMPDIR", &tmp);
        Ok(launch)
    }

    /// Keep this launch's scratch when it is dropped: its run directory is removed as a
    /// whole, through a directory handle, by the fetch supervisor (hgl-ai#559 A3), never
    /// by path after the child has had it.
    pub fn keep_scratch(self) {
        let _ = self._scratch.keep();
    }

    fn link_home(&self, relative: &Path, target: &Path) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, mkdirat, openat, symlinkat};
        use std::path::Component;
        let mut parent = self.home_dir.try_clone()?;
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("invalid temporary home path"));
            };
            if parts.peek().is_none() {
                return Ok(symlinkat(target, &parent, name)?);
            }
            match mkdirat(&parent, name, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
            parent = openat(
                &parent,
                name,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into();
        }
        Err(io::Error::other("empty temporary home path"))
    }

    /// Preserve home-relative paths while keeping their XDG parents private to this run.
    pub fn map_seat_home(
        &mut self,
        home: &Path,
        paths: impl IntoIterator<Item = PathBuf>,
        github_token: Option<&Path>,
    ) -> io::Result<()> {
        for path in paths {
            if let Ok(rel) = path.strip_prefix(home) {
                self.link_home(rel, &path.canonicalize()?)?;
            }
        }
        if let Some(token) = github_token {
            let real = token.canonicalize()?;
            if !real.is_file() {
                return Err(io::Error::other("GitHub token must be a regular file"));
            }
            if let Ok(rel) = token.strip_prefix(home) {
                self.link_home(rel, &real)?;
            }
            if token != real {
                // An absolute configured alias is opened verbatim by the seat.
                self.read_alias(token);
            }
            self.params
                .push(("GITHUB_TOKEN_FILE".into(), real.into_os_string()));
            self.profile.push_str("(allow file-read* (literal (param \"GITHUB_TOKEN_FILE\")))\n(allow file-read-metadata (path-ancestors (param \"GITHUB_TOKEN_FILE\")))\n");
        }
        Ok(())
    }

    fn read_alias(&mut self, alias: &Path) {
        let key = format!("ALIAS{}", self.params.len());
        self.params.push((key.clone(), alias.as_os_str().into()));
        self.profile.push_str(&format!("(allow file-read-metadata (literal (param \"{key}\")) (path-ancestors (param \"{key}\")))\n"));
    }

    pub fn grant_program(&mut self, program: &Path) -> io::Result<PathBuf> {
        let path = if program.file_name() == Some(program.as_os_str()) {
            std::env::var_os("PATH")
                .and_then(|paths| {
                    std::env::split_paths(&paths)
                        .filter(|dir| dir.is_absolute())
                        .map(|dir| dir.join(program))
                        .find(|p| p.is_file())
                })
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "runtime executable not found")
                })?
        } else {
            if !program.is_absolute() {
                return Err(io::Error::other(
                    "runtime executable must be on PATH or absolute",
                ));
            }
            program.to_owned()
        };
        let real = path.canonicalize()?;
        if !real.is_file() {
            return Err(io::Error::other("expected a runtime executable"));
        }
        if real != path {
            self.read_alias(&path);
        }
        self.grant(&real, false)
    }

    /// Deny access to a provider's credential file even if a broader root is granted.
    pub fn deny_file(&mut self, path: &Path) -> io::Result<()> {
        self.deny_file_operations(path, "file-read* file-write*")
    }

    /// Let a turn read its task record while reserving mutations for the bridge.
    pub fn deny_file_write(&mut self, path: &Path) -> io::Result<()> {
        self.deny_file_operations(path, "file-write*")
    }

    fn deny_file_operations(&mut self, path: &Path, operations: &str) -> io::Result<()> {
        let real = path.canonicalize()?;
        for path in [Some(path), (real != path).then_some(real.as_path())]
            .into_iter()
            .flatten()
        {
            let key = format!("DENY{}", self.params.len());
            self.params.push((key.clone(), path.as_os_str().to_owned()));
            self.final_rules.push_str(&format!(
                "(deny {operations} (literal (param \"{key}\")))\n"
            ));
        }
        Ok(())
    }

    /// Keep the bridge's lock files private even if a seat is granted all clones.
    pub fn deny_work_locks(&mut self, work_root: &Path) -> io::Result<()> {
        self.deny_tree(&work_root.join("clones/.locks"))
    }

    /// Deny a credential directory after all broad grants.
    pub fn deny_tree(&mut self, path: &Path) -> io::Result<()> {
        let real = path.canonicalize()?;
        for path in [Some(path), (real != path).then_some(real.as_path())]
            .into_iter()
            .flatten()
        {
            let key = format!("DENY{}", self.params.len());
            self.params.push((key.clone(), path.as_os_str().to_owned()));
            self.final_rules.push_str(&format!(
                "(deny file-read* file-write* (subpath (param \"{key}\")))\n"
            ));
        }
        Ok(())
    }

    /// Deny a canonical subtree after all grants, whether or not it exists yet.
    #[cfg(target_os = "macos")]
    pub(crate) fn deny_resolved_tree(&mut self, path: &Path) -> io::Result<()> {
        check_canonical(path)?;
        let key = format!("DENY{}", self.params.len());
        self.params.push((key.clone(), path.as_os_str().to_owned()));
        self.final_rules.push_str(&format!(
            "(deny file-read* file-write* (subpath (param \"{key}\")))\n"
        ));
        if let Ok(real) = path.canonicalize()
            && real != path
        {
            let key = format!("DENY{}", self.params.len());
            self.params.push((key.clone(), real.into_os_string()));
            self.final_rules.push_str(&format!(
                "(deny file-read* file-write* (subpath (param \"{key}\")))\n"
            ));
        }
        Ok(())
    }

    pub fn set_env(&mut self, key: &str, val: impl AsRef<OsStr>) {
        self.env.push((key.into(), val.as_ref().to_owned()));
    }

    /// prepare resolves its roots again. A changed parent must not replace the
    /// directories checked for overlap, or the session whose login was checked.
    pub fn check_roots(&self, work: &Path, cache: &Path, state: Option<&Path>) -> io::Result<()> {
        for (key, value) in &self.params {
            let expected = match key.as_str() {
                "WORK" => Some(work),
                "CACHE" => Some(cache),
                "CLI_STATE" => state,
                _ => None,
            };
            if expected.is_some_and(|path| path.as_os_str() != value) {
                return Err(io::Error::other("redirected grant directory"));
            }
        }
        Ok(())
    }

    /// A read-only grant of `path` as given, already canonical: an absolute path with no
    /// `.` or `..`. The sandbox matches resolved paths, so a link put in it later
    /// grants nothing.
    fn grant_resolved(&mut self, path: &Path) -> io::Result<()> {
        self.resolved_root(path, "file-read*")
    }

    /// A directory the caller named to read, resolved when it was checked.
    pub fn grant_readable(&mut self, path: &Path) -> io::Result<()> {
        self.grant_resolved(path)
    }

    /// Hide a checkout's .git from a fetch after every grant. role-fetch denies
    /// WORK's before them, and one checkout can stand inside another's .git.
    pub fn deny_git(&mut self, checkout: &Path) -> io::Result<()> {
        let key = format!("GIT_RE{}", self.params.len());
        self.params.push((key.clone(), git_entries(checkout)?));
        self.final_rules.push_str(&format!(
            "\n(deny file-read* file-write*\n  (regex (string-append \"^\" (param \"{key}\") \"(/|$)\")))\n"
        ));
        Ok(())
    }

    /// The supervisor resolved this step's scratch parent and created the
    /// directory before dispatch. Never re-resolve it through a later symlink.
    pub fn grant_prepared_scratch(&mut self, path: &Path) -> io::Result<()> {
        self.resolved_root(path, "file-read* file-write*")
    }

    fn resolved_root(&mut self, path: &Path, ops: &str) -> io::Result<()> {
        check_canonical(path)?;
        self.push_root(path, ops);
        Ok(())
    }

    /// A read-only grant of one literal path, already canonical (no `.` or `..`).
    #[cfg(target_os = "macos")]
    pub(crate) fn grant_resolved_file(&mut self, path: &Path) -> io::Result<()> {
        check_canonical(path)?;
        let key = format!("FILE{}", self.params.len());
        self.params.push((key.clone(), path.as_os_str().into()));
        self.profile.push_str(&format!(
            "(allow file-read* (literal (param \"{key}\")))\n\
             (allow file-read-metadata (path-ancestors (param \"{key}\")))\n",
        ));
        Ok(())
    }

    /// Extra tool, credential or checkout paths supplied by the supervisor.
    pub fn grant(&mut self, path: &Path, writable: bool) -> io::Result<PathBuf> {
        let (path, ops) = if writable {
            (writable_root(path)?, "file-read* file-write*")
        } else {
            (path.canonicalize()?, "file-read*")
        };
        self.push_root(&path, ops);
        Ok(path)
    }

    fn push_root(&mut self, path: &Path, ops: &str) {
        let name = format!("ROOT{}", self.params.len());
        self.params
            .push((name.clone(), path.as_os_str().to_owned()));
        self.profile.push_str(&format!("(allow {ops} (subpath (param \"{name}\")))\n(allow file-read-metadata (path-ancestors (param \"{name}\")))\n"));
    }

    /// Match only the checked login path, without resolving a replacement link.
    #[cfg(target_os = "macos")]
    pub(crate) fn grant_login_file(&mut self, path: &Path) {
        let key = format!("LOGIN_FILE{}", self.params.len());
        self.params.push((key.clone(), path.as_os_str().into()));
        self.profile.push_str(&format!(
            "(allow file-read* (literal (param \"{key}\")))\n\
             (allow file-read-metadata (path-ancestors (param \"{key}\")))\n",
        ));
    }

    /// Open a directory itself and stat its entries, without reading any entry's
    /// data: a seat opens its configuration directory for the shared client-relabel
    /// lock and stats the journal beside the file (hgl-ai#843). `file-read-data` on
    /// the literal directory, `file-read-metadata` on its subtree; every file inside
    /// still needs its own grant.
    pub fn grant_dir_open(&mut self, dir: &Path) -> io::Result<PathBuf> {
        let dir = dir.canonicalize()?;
        if !dir.is_dir() {
            return Err(io::Error::other("expected a configuration directory"));
        }
        let name = format!("DIR{}", self.params.len());
        self.params.push((name.clone(), dir.as_os_str().to_owned()));
        self.profile.push_str(&format!(
            "(allow file-read-data (literal (param \"{name}\")))\n(allow file-read-metadata (subpath (param \"{name}\")))\n"
        ));
        Ok(dir)
    }

    /// The builder names its writable roots. Its caches and fetch layout
    /// are prepared by the builder before dispatch.
    pub fn builder_step(mut self, macos_debug: bool) -> Self {
        if macos_debug {
            // Follow deny-last's blanket task-port denial with the scoped exception.
            self.final_rules
                .push_str("\n(allow mach-priv-task-port (target same-sandbox))\n");
        }
        self
    }
    /// A file the supervisor opened as the child's stdout or stderr. node fstat()s
    /// fds 0-2 at startup and aborts when that fails with EPERM (hgl-ai#583). Grant
    /// its metadata only: the child writes through the inherited descriptor and
    /// cannot open the file. The file need not exist yet.
    pub fn stdio_file(&mut self, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("stdio file has no name"))?;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let key = format!("STDIO{}", self.params.len());
        self.params
            .push((key.clone(), dir.join(name).into_os_string()));
        self.profile.push_str(&format!(
            "(allow file-read-metadata (literal (param \"{key}\")))\n"
        ));
        Ok(())
    }

    /// Read-only installed tools; do not grant the account's Cargo home (tokens).
    pub fn toolchain(&mut self, home: &Path) -> io::Result<()> {
        let rustup = home
            .join(".rustup")
            .canonicalize()
            .ok()
            .filter(|p| p.is_dir());
        self.toolchain_with(home, rustup.as_deref())
    }

    /// [`Launch::toolchain`] with the rustup home already resolved, canonical,
    /// granted as that literal path, not resolved again,
    /// so a link moved since grants nothing new (hgl-ai#617). A fetch passes the home it
    /// planned with, the one its children's `RUSTUP_HOME` names.
    pub fn toolchain_with(&mut self, home: &Path, rustup_home: Option<&Path>) -> io::Result<()> {
        self.grant(&std::env::current_exe()?, false)?;
        if let Some(rustup) = rustup_home {
            self.grant_resolved(rustup)?;
            self.set_env("RUSTUP_HOME", rustup);
        }
        let cargo = home.join(".cargo");
        for path in [
            cargo.join("bin"),
            home.join(".local/bin"),
            home.join(".local/share/claude/versions"),
        ] {
            if path.is_dir() {
                self.grant(&path, false)?;
            }
        }
        // The Rust of a Mac build home (hgl-ai#4540): a real directory, read only.
        // A link is not followed: it grants nothing.
        let plain = home.join("toolchain");
        if plain.is_dir() && !plain.is_symlink() {
            self.grant(&plain, false)?;
        }
        Ok(())
    }

    /// Record the outer cap's macOS admission state in this Seatbelt profile so nested
    /// caps can query it via `sandbox_check` even when `HOME` or `HGL_AI_HOST_FILE` is
    /// hidden and `env -i` strips environment variables.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn mark_admission(&mut self, state: crate::host::SandboxAdmission) {
        let marker = match state {
            crate::host::SandboxAdmission::None => return,
            crate::host::SandboxAdmission::Unset => ADMISSION_UNSET_MARKER,
            crate::host::SandboxAdmission::Held => ADMISSION_HELD_MARKER,
        };
        self.profile
            .push_str(&format!("(allow mach-lookup (global-name \"{marker}\"))\n"));
    }

    pub fn command(&self, program: impl AsRef<OsStr>) -> io::Result<Command> {
        self.with_launcher(Path::new(EXEC), program.as_ref())
    }

    /// `cmd` (program, arguments, working directory) under this profile. Its
    /// environment is not carried: a fetch command is `env -i` with its own.
    pub fn wrap(&self, cmd: &Command) -> io::Result<Command> {
        let mut wrapped = self.command(cmd.get_program())?;
        wrapped.args(cmd.get_args());
        if let Some(dir) = cmd.get_current_dir() {
            wrapped.current_dir(dir);
        }
        Ok(wrapped)
    }

    fn with_launcher(&self, launcher: &Path, program: &OsStr) -> io::Result<Command> {
        if !launcher.is_file() || self.profile.is_empty() || self.final_rules.is_empty() {
            return Err(io::Error::other("missing Seatbelt launcher or profile"));
        }
        let mut cmd = Command::new(launcher);
        for (key, value) in &self.params {
            let mut def = OsString::from(format!("{key}="));
            def.push(value);
            cmd.arg("-D").arg(def);
        }
        cmd.arg("-p")
            .arg(format!("{}\n{}", self.profile, self.final_rules))
            .arg(program);
        cmd.envs(self.env.iter().cloned());
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    fn fixture(root: &Path, role: Role, mode: Mode) -> Launch {
        Launch::prepare(
            role,
            match role {
                Role::Seat => Network::Seat(5123),
                Role::BuilderStep => Network::Local(3918),
                Role::Fetch => Network::Fetch,
                Role::Source => Network::None,
            },
            mode,
            root,
            root,
            root,
            None,
        )
        .unwrap()
    }

    #[test]
    fn installed_jobs_apply_a_role_and_nested_harnesses_only_inherit_confirmed_confinement() {
        assert!(
            profile_policy(true, true, || panic!(
                "installed daemon must apply its role"
            ))
            .unwrap()
        );
        assert!(profile_policy(true, false, || Ok(false)).unwrap());
        assert!(!profile_policy(true, false, || Ok(true)).unwrap());
        assert!(profile_policy(true, false, || Err(io::Error::other("unknown"))).is_err());
        assert!(!profile_policy(false, false, || panic!("no Seatbelt")).unwrap());
    }
    #[test]
    fn shared_prefix_grants_only_the_runtime_and_supervisor_executables() {
        let root = tempfile::tempdir().unwrap();
        let mut run = fixture(root.path(), Role::Seat, Mode::MultiUser);
        let bin = root.path().join("custom-cli");
        fs::write(&bin, []).unwrap();
        run.grant_program(&bin).unwrap();
        run.toolchain(root.path()).unwrap();
        for file in [bin, std::env::current_exe().unwrap()] {
            assert!(
                run.params
                    .iter()
                    .any(|(k, v)| k.starts_with("ROOT") && *v == file.canonicalize().unwrap())
            );
        }
        assert!(run.grant_program(root.path()).is_err());
    }

    #[test]
    fn the_rust_of_a_build_home_is_read_only_and_a_link_grants_nothing() {
        let granted = |home: &Path| {
            let root = tempfile::tempdir().unwrap();
            let mut run = fixture(root.path(), Role::BuilderStep, Mode::MultiUser);
            // Only what `toolchain` adds: the fixture's profile holds writes already.
            let (before, at) = (run.params.len(), run.profile.len());
            run.toolchain(home).unwrap();
            let plain = home.join("toolchain");
            let seen = plain.canonicalize().ok();
            let hit = run
                .params
                .iter()
                .skip(before)
                .any(|(_, v)| Some(PathBuf::from(v)) == seen);
            (hit, run.profile[at..].to_string())
        };
        let home = tempfile::tempdir().unwrap();
        assert!(!granted(home.path()).0);
        fs::create_dir_all(home.path().join("toolchain/bin")).unwrap();
        let (hit, profile) = granted(home.path());
        assert!(hit);
        assert!(profile.contains("file-read*"), "{profile}");
        assert!(!profile.contains("file-write*"), "{profile}");
        let other = tempfile::tempdir().unwrap();
        fs::create_dir(other.path().join("real")).unwrap();
        symlink(other.path().join("real"), other.path().join("toolchain")).unwrap();
        assert!(!granted(other.path()).0);
    }

    #[test]
    fn configured_network_grants_match_the_role_and_hub_scope() {
        let dir = tempfile::tempdir().unwrap();

        let launch = |role, network| {
            Launch::prepare(
                role,
                network,
                Mode::MultiUser,
                dir.path(),
                dir.path(),
                dir.path(),
                None,
            )
        };
        for (url, remote) in [
            ("nats://hub.example.test:5119", "*:5119"),
            ("nats://[::1]:5119", "localhost:5119"),
        ] {
            let seat = launch(Role::Seat, Network::seat(url).unwrap()).unwrap();
            assert!(seat.params.contains(&("HUB_REMOTE".into(), remote.into())));
            assert!(
                seat.final_rules
                    .contains("(remote tcp (param \"HUB_REMOTE\"))")
            );
        }
        let url = "nats://hub.example.test:22";
        assert!(launch(Role::Seat, Network::seat(url).unwrap()).is_err());
        let step = launch(Role::BuilderStep, Network::Local(3918)).unwrap();
        assert!(step.params.contains(&("PROXY_PORT".into(), "3918".into())));
        assert!(
            step.final_rules
                .contains("(deny network-outbound\n  (remote tcp \"localhost:22\")")
        );
        let fetch = launch(Role::Fetch, Network::Fetch).unwrap();
        assert!(
            !fetch.params.iter().any(|(name, _)| name == "PROXY_PORT"
                || name.starts_with("HUB_") && name != "HUB_CONFIG")
        );
        assert!(fetch.final_rules.contains("(remote tcp \"*:443\")"));
        assert!(
            fetch
                .final_rules
                .contains("(deny network-outbound (remote ip \"localhost:*\"))")
        );
    }

    #[test]
    fn a_source_writes_its_run_directory_and_has_no_network() {
        let dir = tempfile::tempdir().unwrap();
        let run = fixture(dir.path(), Role::Source, Mode::MultiUser);
        let text = format!("{}\n{}", run.profile, run.final_rules);
        let rules: Vec<_> = text
            .lines()
            .filter(|l| !l.trim_start().starts_with(';'))
            .collect();
        let rules = rules.join("\n");
        assert!(rules.contains("(deny default)"));
        assert!(rules.contains(r#"(allow file-read* file-write* (subpath (param "WORK")))"#));
        // No rule for the network but the one that denies all of it.
        assert_eq!(rules.matches("network").count(), 1);
        assert!(rules.contains("(deny network*)"));
        for other in [part!("common"), part!("role-fetch"), part!("net-local")] {
            assert!(!text.contains(other));
        }
        assert!(text.contains(part!("deny-last")));
    }

    // The last matching rule wins, so every .git denial follows every grant.
    #[test]
    fn a_fetch_hides_git_wherever_one_checkout_stands_in_another() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap();
        let inner = outer.join(".git/modules/inner");
        fs::create_dir_all(&inner).unwrap();
        for checkouts in [[&outer, &inner], [&inner, &outer]] {
            let mut run = fixture(checkouts[0], Role::Fetch, Mode::MultiUser);
            for checkout in checkouts {
                run.grant_readable(checkout).unwrap();
                run.deny_git(checkout).unwrap();
            }
            let cmd = run.with_launcher(Path::new("/bin/sh"), OsStr::new("sh"));
            let cmd = cmd.unwrap();
            let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
            let rules = args[args.len() - 2];
            let last_grant = rules.rfind("(allow file-read*").unwrap();
            for checkout in checkouts {
                let git = git_entries(checkout).unwrap();
                assert!(
                    run.params.iter().any(|(key, value)| *value == git
                        && rules
                            .rfind(&format!("(param \"{key}\") \"(/|$)\""))
                            .is_some_and(|denial| denial > last_grant)),
                    "{checkout:?} of {checkouts:?}"
                );
            }
        }
    }

    #[test]
    fn launcher_binds_real_paths_and_places_process_denials_last() {
        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("work alias");
        symlink(tmp.path(), &alias).unwrap();
        let canary = tmp.path().join("quoted \"tool\" (path)");
        fs::write(&canary, b"").unwrap();
        fs::create_dir(tmp.path().join("work")).unwrap();
        let run = &mut fixture(&alias.join("work"), Role::Seat, Mode::MultiUser);
        assert!(run.grant(&alias, true).is_err());
        run.grant(&canary, false).unwrap();
        let cmd = run.with_launcher(&canary, OsStr::new("cli")).unwrap();
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        let profile = args[args.len() - 2];
        assert_eq!(args.last(), Some(&"cli"));
        assert!(
            args.contains(
                &format!(
                    "WORK={}",
                    tmp.path().join("work").canonicalize().unwrap().display()
                )
                .as_str()
            )
        );
        assert!(args.contains(&"HUB_PORT=5123"));
        assert!(
            args.iter()
                .filter(|s| s.starts_with("ROOT"))
                .any(|p| p.ends_with("quoted \"tool\" (path)"))
        );
        assert!(!profile.contains("quoted"));
        assert!(profile.trim_end().ends_with(
            "(deny process-info*)\n(allow process-info* (target same-sandbox))\n(allow process-info-listpids)"
        ));
        assert!(!profile.contains("(deny process-info-pidinfo)"));
        assert!(
            run.with_launcher(&alias.join("absent"), OsStr::new("cli"))
                .is_err()
        );
        run.final_rules.clear();
        assert!(run.with_launcher(&canary, OsStr::new("cli")).is_err());
    }

    #[test]
    fn no_profile_starts_the_keychain_tool() {
        let tmp = tempfile::tempdir().unwrap();
        for role in [Role::Seat, Role::BuilderStep, Role::Fetch, Role::Source] {
            for mode in [Mode::MultiUser, Mode::SingleUser] {
                let run = fixture(tmp.path(), role, mode);
                let text = format!("{}\n{}", run.profile, run.final_rules);
                let deny = text
                    .find("\n(deny process-exec* (literal \"/usr/bin/security\"))\n")
                    .unwrap();
                // The last matching rule wins.
                assert!(text.rfind("(allow process-exec").unwrap() < deny);
            }
        }
        // A seat's TLS keeps its service (hgl-ai#404 check 6.2).
        let seat = fixture(tmp.path(), Role::Seat, Mode::MultiUser);
        let service = "(global-name \"com.apple.SecurityServer\")";
        assert!(
            seat.profile
                .contains(&format!("(allow mach-lookup {service})"))
        );
        assert!(!seat.final_rules.contains(service));
    }

    #[test]
    fn admission_markers_survive_final_rules_in_every_profile_and_mode() {
        let tmp = tempfile::tempdir().unwrap();
        for role in [Role::Seat, Role::BuilderStep, Role::Fetch, Role::Source] {
            for mode in [Mode::MultiUser, Mode::SingleUser] {
                for (state, marker) in [
                    (crate::host::SandboxAdmission::Unset, ADMISSION_UNSET_MARKER),
                    (crate::host::SandboxAdmission::Held, ADMISSION_HELD_MARKER),
                ] {
                    let mut run = fixture(tmp.path(), role, mode);
                    assert!(!run.profile.contains(marker));
                    run.mark_admission(state);
                    let rule = format!("(allow mach-lookup (global-name \"{marker}\"))");
                    assert!(run.profile.contains(&rule), "{rule}");
                    assert!(!run.final_rules.contains(marker));
                }
            }
        }
    }

    #[test]
    fn a_failed_query_is_no_answer_about_the_profile() {
        let op = c"process-exec*";
        assert!(probe::denied(1, op).unwrap());
        assert!(!probe::denied(0, op).unwrap());
        for failed in [-1, 2] {
            let e = probe::denied(failed, op).unwrap_err().to_string();
            assert!(e.contains("process-exec*"), "{e}");
        }
    }

    #[test]
    fn only_a_refused_start_proves_the_denial() {
        let failed = |code| Err::<(), _>(io::Error::from_raw_os_error(code));
        assert!(probe::start_denied(failed(libc::EPERM)).unwrap());
        assert!(!probe::start_denied(Ok(())).unwrap());
        for code in [libc::ENOENT, libc::EACCES, libc::ENOEXEC, libc::EAGAIN] {
            let e = probe::start_denied(failed(code)).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(code));
        }
    }

    #[test]
    fn seat_denies_the_lock_directory_even_with_a_writable_clones_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let clones = root.join("clones");
        fs::create_dir(&clones).unwrap();
        let mut run = fixture(&root, Role::Seat, Mode::MultiUser);
        fs::create_dir(clones.join(".locks")).unwrap();
        run.deny_work_locks(&root).unwrap();
        run.grant(&clones, true).unwrap();
        let (key, _) = run
            .params
            .iter()
            .find(|(_, path)| path == clones.join(".locks").as_os_str())
            .unwrap();
        assert!(run.final_rules.contains(&format!(
            r#"(deny file-read* file-write* (subpath (param "{key}")))"#
        )));
    }

    #[test]
    fn credential_denials_follow_broad_grants() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("secret");
        let state = tmp.path().join("state");
        fs::write(&secret, "fixture").unwrap();
        fs::create_dir(&state).unwrap();
        let run = &mut fixture(tmp.path(), Role::Seat, Mode::MultiUser);
        run.deny_file(&secret).unwrap();
        run.deny_tree(&state).unwrap();
        assert!(
            !run.profile
                .contains("(deny file-read* file-write* (literal (param \"DENY")
        );
        assert!(
            run.final_rules
                .contains("(deny file-read* file-write* (literal (param \"DENY")
        );
        assert!(
            run.final_rules
                .contains("(deny file-read* file-write* (subpath (param \"DENY")
        );
    }

    #[test]
    fn builder_step_log_outside_the_grants_exposes_only_its_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("logs alias");
        fs::create_dir(tmp.path().join("logs")).unwrap();
        symlink(tmp.path().join("logs"), &alias).unwrap();
        fs::create_dir(tmp.path().join("work")).unwrap();
        let run = &mut fixture(&tmp.path().join("work"), Role::BuilderStep, Mode::MultiUser);
        run.stdio_file(&alias.join("web.log")).unwrap();
        let real = tmp.path().canonicalize().unwrap().join("logs/web.log");
        let (key, _) = run
            .params
            .iter()
            .find(|(k, v)| k.starts_with("STDIO") && *v == real.as_os_str())
            .expect("the log's real path is a parameter");
        let key = key.as_str();
        let rules: Vec<_> = run.profile.lines().filter(|l| l.contains(key)).collect();
        assert_eq!(
            rules,
            [format!(
                "(allow file-read-metadata (literal (param \"{key}\")))"
            )]
        );
        assert!(run.stdio_file(Path::new("/")).is_err());
        assert!(run.stdio_file(&tmp.path().join("absent/web.log")).is_err());
    }

    #[test]
    fn builder_step_debugging_is_opt_in_and_stays_in_the_same_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let build = |debug| fixture(root, Role::BuilderStep, Mode::MultiUser).builder_step(debug);
        let ordinary = build(false);
        let debug = build(true);
        let allow = "\n(allow mach-priv-task-port (target same-sandbox))\n";
        assert!(ordinary.final_rules.contains("(deny mach-priv-task-port)"));
        assert!(!ordinary.final_rules.contains("(allow mach-priv-task-port"));
        assert_eq!(
            debug.final_rules.strip_suffix(allow),
            Some(ordinary.final_rules.as_str())
        );
    }

    #[test]
    fn seat_maps_home_relative_github_token_with_an_exact_read_only_grant() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let home = dir.path().join("service");
        let config = home.join(".config/hgl-ai");
        fs::create_dir_all(&config).unwrap();
        let token = config.join("github.token");
        let real = home.join("credential-file");
        fs::write(&real, b"fixture only").unwrap();
        symlink(&real, &token).unwrap();
        let mut seat = fixture(&work, Role::Seat, Mode::MultiUser);
        seat.map_seat_home(&home, [], Some(&token)).unwrap();
        let cli_home = Path::new(&seat.env.iter().find(|(k, _)| k == "HOME").unwrap().1);
        assert!(!cli_home.join(".config").is_symlink());
        fs::create_dir(cli_home.join(".config/other")).unwrap();
        assert!(!home.join(".config/other").exists());
        assert_eq!(
            fs::read_link(cli_home.join(".config/hgl-ai/github.token")).unwrap(),
            real.canonicalize().unwrap()
        );
        assert_eq!(
            cli_home
                .join(".config/hgl-ai/github.token")
                .canonicalize()
                .unwrap(),
            token.canonicalize().unwrap()
        );
        assert_eq!(
            seat.params
                .iter()
                .find(|(k, _)| k == "GITHUB_TOKEN_FILE")
                .unwrap()
                .1,
            token.canonicalize().unwrap().as_os_str()
        );
        assert_eq!(
            seat.profile
                .lines()
                .filter(|l| l.contains("GITHUB_TOKEN_FILE"))
                .collect::<Vec<_>>(),
            [
                r#"(allow file-read* (literal (param "GITHUB_TOKEN_FILE")))"#,
                r#"(allow file-read-metadata (path-ancestors (param "GITHUB_TOKEN_FILE")))"#,
            ]
        );
        let mut other = fixture(&work, Role::Seat, Mode::MultiUser);
        assert!(other.map_seat_home(&home, [], Some(&config)).is_err());
    }

    /// hgl-ai#843: the seat opens its configuration directory for the shared
    /// relabel lock; the grant covers the directory handle and entry metadata,
    /// never an entry's data.
    #[test]
    fn seat_opens_the_configuration_directory_without_reading_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("config dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("secret"), "fixture").unwrap();
        let mut run = fixture(tmp.path(), Role::Seat, Mode::MultiUser);
        let granted = run.grant_dir_open(&dir).unwrap();
        assert_eq!(granted, dir.canonicalize().unwrap());
        let (key, _) = run
            .params
            .iter()
            .rev()
            .find(|(k, _)| k.starts_with("DIR"))
            .expect("the directory is a parameter");
        let key = key.as_str();
        let rules: Vec<_> = run.profile.lines().filter(|l| l.contains(key)).collect();
        assert_eq!(
            rules,
            [
                format!("(allow file-read-data (literal (param \"{key}\")))"),
                format!("(allow file-read-metadata (subpath (param \"{key}\")))"),
            ]
        );
        assert!(run.grant_dir_open(&dir.join("secret")).is_err());
        assert!(run.grant_dir_open(&tmp.path().join("absent")).is_err());
    }

    #[test]
    fn ere_preserves_hyphens_and_escapes_only_posix_metacharacters() {
        assert_eq!(
            escape_ere("/a-b/#&~/.x[0](1)+$"),
            r"/a-b/#&~/\.x\[0\]\(1\)\+\$"
        );
    }

    #[test]
    fn simultaneous_runs_have_distinct_homes_and_single_user_is_explicit() {
        let tmp = tempfile::tempdir().unwrap();
        let multi = fixture(tmp.path(), Role::BuilderStep, Mode::MultiUser);
        let single = fixture(tmp.path(), Role::Seat, Mode::SingleUser);
        let env_home = |run: &Launch| -> PathBuf {
            run.env
                .iter()
                .find(|(k, _)| k == "HOME")
                .unwrap()
                .1
                .clone()
                .into()
        };
        let first = env_home(&multi);
        let second = env_home(&single);
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        assert!(single.final_rules.contains("(deny process-info-pidinfo)"));
        drop(multi);
        assert!(!first.exists() && second.is_dir());
    }

    /// Single-user rules grant no file (hgl-ai#6440): nothing of the person's account, such as
    /// its Darwin temporary directory, is granted because the run has the same uid.
    #[test]
    fn a_single_user_run_has_no_grant_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        for role in [Role::Seat, Role::BuilderStep, Role::Fetch, Role::Source] {
            let [multi, single] =
                [Mode::MultiUser, Mode::SingleUser].map(|mode| fixture(tmp.path(), role, mode));
            assert_eq!(single.profile, multi.profile, "{}", role.name());
            let names = |run: &Launch| -> Vec<String> {
                run.params.iter().map(|(name, _)| name.clone()).collect()
            };
            assert_eq!(names(&single), names(&multi), "{}", role.name());
            let added = single.final_rules.strip_prefix(&multi.final_rules).unwrap();
            assert!(added.contains("(deny ") && !added.contains("(allow file"));
        }
    }

    #[test]
    fn only_a_home_without_the_directory_is_multi_user() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let detect = |endpoint: Option<&str>| Stack::detect(&home, endpoint.map(OsStr::new));
        // No answer is an error, not the weaker rules.
        assert!(detect(None).is_err());
        fs::write(&home, []).unwrap();
        assert!(detect(None).is_err());
        fs::remove_file(&home).unwrap();
        fs::create_dir(&home).unwrap();
        assert_eq!(detect(None).unwrap(), Stack::MULTI_USER);
        // A multi-user seat has all of loopback: the endpoint changes nothing.
        assert_eq!(detect(Some("127.0.0.1:4711")).unwrap(), Stack::MULTI_USER);

        let dir = home.join(SINGLE_USER_DIR);
        fs::write(&dir, []).unwrap();
        assert!(detect(None).is_err());
        fs::remove_file(&dir).unwrap();
        symlink(tmp.path(), &dir).unwrap();
        assert!(detect(None).is_err());
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        for (endpoint, port) in [
            (None, 443),
            (Some("127.0.0.1:4711"), 4711),
            (Some("[::1]:4712"), 4712),
        ] {
            let stack = detect(endpoint).unwrap();
            assert_eq!((stack.mode, stack.seat_port), (Mode::SingleUser, port));
        }
        for bad in ["", "127.0.0.1", "localhost:9", "10.0.0.1:9", "0.0.0.0:9"] {
            assert!(detect(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn doctor_rejects_every_missing_or_permitted_observation() {
        for role in [Role::Seat, Role::BuilderStep, Role::Fetch] {
            let names = probe::observations(role, true);
            let good: Vec<_> = names.iter().map(|check| format!("{check} ok")).collect();
            assert!(probe::verify(good.join("\n").as_bytes(), role, true).is_ok());
            for (i, name) in names.iter().enumerate() {
                let mut bad = good.clone();
                bad[i] = format!("{name} failed: private fixture");
                assert_eq!(
                    probe::verify(bad.join("\n").as_bytes(), role, true)
                        .unwrap_err()
                        .to_string(),
                    format!("Seatbelt probe failed: {name}")
                );
                bad.remove(i);
                assert!(probe::verify(bad.join("\n").as_bytes(), role, true).is_err());
            }
            assert!(probe::verify(b"", role, true).is_err());
        }
        // A fetch probe must also show the checkout read-only and the cache writable.
        let base: Vec<_> = probe::OBSERVATIONS
            .iter()
            .map(|c| format!("{c} ok"))
            .collect();
        assert!(probe::verify(base.join("\n").as_bytes(), Role::Fetch, false).is_err());
        // A builder-step probe must also show a step cannot read the fetch runs (A6).
        assert!(probe::verify(base.join("\n").as_bytes(), Role::BuilderStep, false).is_err());
        assert!(probe::verify(base.join("\n").as_bytes(), Role::Seat, false).is_ok());
    }

    /// hgl-ai#559 invariants B: the composed fetch profile is fetch-base (not common.sb),
    /// role-fetch, net-fetch and deny-last. It reads the checkout but not its `.git`,
    /// writes only the run directory, reaches only 443 with loopback denied after the
    /// allow, never reads account preferences, and keeps every denial of deny-last.sb.
    #[test]
    fn the_fetch_profile_writes_only_its_cache_and_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("checkout");
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&checkout).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let run = Launch::prepare(
            Role::Fetch,
            Network::Fetch,
            Mode::MultiUser,
            &checkout,
            &cache,
            &cache,
            None,
        )
        .unwrap();
        let param = |k: &str| -> PathBuf {
            run.params
                .iter()
                .find(|(n, _)| n == k)
                .unwrap()
                .1
                .clone()
                .into()
        };
        let scratch = param("TMP");
        assert!(scratch.starts_with(cache.canonicalize().unwrap()));
        assert_eq!(param("DARWIN_TMP"), scratch);
        assert_eq!(param("DARWIN_CACHE"), scratch);
        assert_eq!(param("WORK"), checkout.canonicalize().unwrap());
        let text = format!("{}\n{}", run.profile, run.final_rules);
        assert!(text.starts_with(part!("fetch-base")));
        assert!(text.contains(part!("role-fetch")));
        assert!(text.contains(part!("net-fetch")));
        for other in [
            part!("common"),
            part!("role-builder-step"),
            part!("net-local"),
            part!("net-seat"),
        ] {
            assert!(!text.contains(other));
        }
        // The checkout's .git at any depth, as a parameter, never profile text.
        let git = param("WORK_GIT_RE").display().to_string();
        assert_eq!(
            git,
            format!(
                "{}/(.*/)?\\.git",
                escape_ere(checkout.canonicalize().unwrap().to_str().unwrap())
            )
        );
        // WORK is read, never written; CACHE is both.
        let rules: Vec<&str> = text
            .lines()
            .filter(|l| !l.trim_start().starts_with(';'))
            .collect();
        let rules = rules.join("\n");
        assert!(rules.contains("(allow file-read* (subpath (param \"WORK\")))"));
        assert!(!rules.contains("file-write* (subpath (param \"WORK\"))"));
        assert!(rules.contains("(allow file-read* file-write* (subpath (param \"CACHE\")))"));
        let git_deny = rules
            .find("(regex (string-append \"^\" (param \"WORK_GIT_RE\")")
            .unwrap();
        assert!(
            git_deny
                > rules
                    .find("(allow file-read* (subpath (param \"WORK\")))")
                    .unwrap()
        );
        // No account preferences, no /opt/homebrew/var, no blanket /private/etc.
        for absent in [
            "cfprefsd",
            "user-preference-read",
            "\"/opt/homebrew/var",
            "(subpath \"/private/etc\")",
            "(subpath \"/opt/homebrew\")",
            "(subpath \"/opt/homebrew/etc/openssl@3\")",
            "(subpath \"/opt/homebrew/etc/ca-certificates\")",
            "*:80",
            "network-bind",
            "network-inbound",
        ] {
            assert!(!rules.contains(absent), "{absent}");
        }
        // 443 is allowed, and loopback denied after it.
        let allow = rules.find("(remote tcp \"*:443\")").unwrap();
        let deny = rules
            .find("(deny network-outbound (remote ip \"localhost:*\"))")
            .unwrap();
        assert!(deny > allow);
        assert!(text.trim_end().ends_with(part!("deny-last").trim_end()));
    }

    crate::integration_items!("src_seatbelt_mod_tests.rs");
}
