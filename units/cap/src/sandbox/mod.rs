//! The caller selects the worker's tree and binding. No login-wide grant.
use crate::{
    CapChild,
    seatbelt::{self, Role},
};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

mod agy;
#[cfg(target_os = "linux")]
mod broker;
#[cfg(target_os = "linux")]
mod filter;
mod git;
pub use git::{SHIM as GIT_SHIM, run_shim as run_git_shim};
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod metadata;
mod places;
#[cfg(target_os = "linux")]
pub(crate) use broker::supported as sockets_supported;
#[cfg(target_os = "linux")]
pub(crate) use filter::{
    SeccompProbe, arch_supported as seccomp_arch_supported,
    probe_filter_install as seccomp_filter_installable,
    probe_listener_install as seccomp_listener_installable,
};
#[cfg(target_os = "linux")]
pub(crate) use linux::{Refusal, landlock_abi};
#[cfg(target_os = "linux")]
pub use linux::{STEP, confine_and_exec};
mod root;
use root::Root;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    Seat,
    Implementor,
    Reviewer,
    TestWriter,
    Debugger,
    #[value(alias = "builder", alias = "builder-step")]
    Build,
    #[value(alias = "tester")]
    Test,
    Fetch,
    /// A recipe source's listing and extraction: its run directory, and no network.
    Source,
}

impl Profile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Seat => "seat",
            Self::Implementor => "implementor",
            Self::Reviewer => "reviewer",
            Self::TestWriter => "test-writer",
            Self::Debugger => "debugger",
            Self::Build => "build",
            Self::Test => "test",
            Self::Fetch => "fetch",
            Self::Source => "source",
        }
    }

    fn role(self) -> Role {
        match self {
            Self::Build | Self::Test => Role::BuilderStep,
            Self::Fetch => Role::Fetch,
            Self::Source => Role::Source,
            _ => Role::Seat,
        }
    }
}

pub fn executable(name: &OsStr) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut error = io::ErrorKind::NotFound;
    let check = |path: &Path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let program = Path::new(name);
    if program.file_name() == Some(name) {
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if check(&candidate) {
                return std::path::absolute(candidate);
            }
            if candidate.exists() {
                error = io::ErrorKind::PermissionDenied;
            }
        }
    } else if check(program) {
        return std::path::absolute(program);
    } else if program.exists() {
        error = io::ErrorKind::PermissionDenied;
    }
    Err(error.into())
}

struct GrantedFile {
    path: PathBuf,
    parent: Root,
    #[cfg(target_os = "linux")]
    file: std::fs::File,
}

struct LaunchOptions {
    role: Role,
    reviewer: bool,
    writable: Vec<Root>,
    // The directories the caller named to read. For fetch, the checkouts.
    readable: Vec<Root>,
    // Individual regular files the caller named with `--grant-read`.
    grant_read: Vec<GrantedFile>,
    // Named Unix sockets may be below this directory, and nowhere else.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    sockets: Option<std::sync::Arc<Root>>,
    // The run may open pseudo-terminals. The macOS profiles allow them already.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    terminal: bool,
    read: Vec<PathBuf>,
    // The directory of the units' protected places, as the host file names it.
    unit_places: Option<PathBuf>,
    // Pinned `--cwd` directories for a reviewer, granted by descriptor on Linux.
    pinned_cwds: Vec<Root>,
    // Registered linked-worktree boundaries and optional read-only Git grants.
    git: Vec<git::ResolvedGit>,
    credential: Option<PathBuf>,
    agy: Option<agy::Login>,
    host: Option<PathBuf>,
    // The flag named `host`, not the default. On Linux the winning `--host-file`
    // argument is also pointed at the per-run snapshot.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    host_flag: bool,
}

// Take out the kit's global options wherever they stand, as
// `hgl_ai_kit::command::parse` does: `--json`, and `--host-file` or `--request`
// with an inline or the next value. The last host file wins. A missing value
// is the adaptor's usage error, so nothing after it counts.
struct KitArgs<'a> {
    host_file: Option<&'a OsStr>,
    words: Vec<&'a OsStr>,
}

fn kit_args(args: &[OsString]) -> KitArgs<'_> {
    let mut parsed = KitArgs {
        host_file: None,
        words: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let bytes = arg.as_bytes();
        let (flag, inline) = match bytes.iter().position(|&b| b == b'=') {
            Some(i) => (&bytes[..i], Some(OsStr::from_bytes(&bytes[i + 1..]))),
            None => (bytes, None),
        };
        match flag {
            b"--json" if inline.is_none() => {}
            b"--host-file" | b"--request" => {
                let Some(value) = inline.or_else(|| args.next().map(OsString::as_os_str)) else {
                    break;
                };
                if flag == b"--host-file" {
                    parsed.host_file = Some(value);
                }
            }
            _ => parsed.words.push(arg),
        }
    }
    parsed
}

/// Replace the winning `--host-file` value in `args` (parsed with the same rules
/// as [`kit_args`]) with `replacement`.
#[cfg(any(target_os = "linux", test))]
pub(super) fn rewrite_host_file_arg(args: &mut [OsString], replacement: &Path) {
    let mut last: Option<(usize, bool)> = None;
    let mut i = 0;
    while i < args.len() {
        let bytes = args[i].as_bytes();
        let (flag, has_inline) = match bytes.iter().position(|&b| b == b'=') {
            Some(eq) => (&bytes[..eq], true),
            None => (bytes, false),
        };
        match flag {
            b"--json" if !has_inline => i += 1,
            b"--host-file" | b"--request" => {
                if has_inline {
                    if flag == b"--host-file" {
                        last = Some((i, true));
                    }
                    i += 1;
                } else if i + 1 < args.len() {
                    if flag == b"--host-file" {
                        last = Some((i + 1, false));
                    }
                    i += 2;
                } else {
                    break;
                }
            }
            _ => i += 1,
        }
    }
    if let Some((index, inline)) = last {
        if inline {
            let mut value = OsString::from("--host-file=");
            value.push(replacement);
            args[index] = value;
        } else {
            args[index] = replacement.as_os_str().to_owned();
        }
    }
}

// Match the adaptors' verb_of without reading a request file or stdin.
fn is_seat_run(args: &[OsString]) -> bool {
    kit_args(args)
        .words
        .first()
        .is_some_and(|verb| *verb == "run")
}

// Derive the grant from the selected binding's parent, never from the link.
fn login_file(binding: &Path, program: &Path, args: &[OsString]) -> Option<PathBuf> {
    let sessions = binding.parent()?;
    let name = if program.file_name()? == "seat-codex" {
        if !is_seat_run(args) {
            return None;
        }
        "auth.json"
    } else {
        ".credentials.json"
    };
    let file = sessions.parent()?.join(name);
    let target = binding.join(name).read_link().ok()?;
    (target.as_os_str() == file.as_os_str() && file.symlink_metadata().ok()?.is_file())
        .then_some(file)
}

// Open and pin one `--grant-read FILE` without following any symlink at any component.
// Missing files give no grant, unless an existing ancestor is inside a writable directory.
fn open_grant_read(path: &Path, writable: &[Root], uid: u32) -> io::Result<Option<GrantedFile>> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() {
        return Err(io::Error::other("granted file must be an absolute path"));
    }
    if bytes
        .split(|&b| b == b'/')
        .any(|part| part == b"." || part == b"..")
    {
        return Err(io::Error::other(
            "granted file must not contain `.` or `..`",
        ));
    }
    if bytes.ends_with(b"/") {
        return Err(io::Error::other("granted file must be a regular file"));
    }
    let (Some(parent_path), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("granted file must be a regular file"));
    };
    let parent = match Root::open_strict(parent_path) {
        Ok(root) => root,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut cur = parent_path;
            while let Some(anc) = cur.parent() {
                match Root::open_strict(anc) {
                    Ok(root) => {
                        if writable.iter().any(|w| root.within(w)) {
                            return Err(io::Error::other(
                                "a granted file is inside a writable one",
                            ));
                        }
                        return Ok(None);
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => cur = anc,
                    Err(err) => return Err(err),
                }
            }
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if writable.iter().any(|w| parent.within(w)) {
        return Err(io::Error::other("a granted file is inside a writable one"));
    }
    open_grant_file(parent, name, uid)
}

fn open_grant_file(parent: Root, name: &OsStr, uid: u32) -> io::Result<Option<GrantedFile>> {
    use rustix::fs::{FileType, Mode, OFlags};

    #[cfg(target_os = "linux")]
    let file: std::fs::File = match rustix::fs::openat(
        &parent.dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd.into(),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(io::Error::from(e)),
    };
    #[cfg(target_os = "macos")]
    let file: std::fs::File = match rustix::fs::openat(
        &parent.dir,
        name,
        OFlags::from_bits_retain(libc::O_EVTONLY as _) | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd.into(),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(io::Error::other("granted file is a symbolic link"));
        }
        Err(e) => return Err(io::Error::from(e)),
    };
    let stat = rustix::fs::fstat(&file)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => {}
        FileType::Symlink => {
            return Err(io::Error::other("granted file is a symbolic link"));
        }
        _ => {
            return Err(io::Error::other("granted file must be a regular file"));
        }
    }
    if stat.st_nlink != 1 {
        return Err(io::Error::other("granted file has another link"));
    }
    if stat.st_uid != uid {
        return Err(io::Error::other("granted file is owned by another account"));
    }
    #[cfg(target_os = "macos")]
    let path = root::named(&file)?;
    #[cfg(not(target_os = "macos"))]
    let path = parent.path.join(name);
    Ok(Some(GrantedFile {
        path,
        parent,
        #[cfg(target_os = "linux")]
        file,
    }))
}

impl LaunchOptions {
    // Grants add up, so a wider writable one would cancel a readable one.
    // A step may write a build directory inside its source. A fetch may not
    // write any part of a checkout, the per-run scratch directory included.
    fn check_readable(&self, scratch: &Root) -> io::Result<()> {
        self.check_readable_with(Some(scratch))
    }

    fn check_readable_with(&self, scratch: Option<&Root>) -> io::Result<()> {
        let fetch = self.role == Role::Fetch;
        for read in &self.readable {
            for write in self.writable.iter().chain(scratch) {
                let inside = read.within(write);
                if fetch && (inside || write.within(read)) {
                    return Err(io::Error::other("fetch writes overlap the checkout"));
                }
                if inside {
                    return Err(io::Error::other(
                        "a readable directory is inside a writable one",
                    ));
                }
            }
        }
        for git in &self.git {
            for write in self.writable.iter().chain(scratch) {
                if git.boundary.overlaps(write) {
                    return Err(io::Error::other(
                        "a writable directory overlaps the reviewer Git store",
                    ));
                }
            }
        }
        for granted in &self.grant_read {
            for write in self.writable.iter().chain(scratch) {
                if granted.parent.within(write) {
                    return Err(io::Error::other("a granted file is inside a writable one"));
                }
            }
        }
        Ok(())
    }

    /// Check whether creating a private scratch or host-snapshot directory inside `parent`
    /// would overlap a fetch checkout, a reviewer Git store, or (for a Linux seat host
    /// snapshot) a writable grant, without creating any directory.
    fn check_scratch_parent(&self, parent: Option<&Root>) -> io::Result<()> {
        let Some(parent) = parent else {
            return Ok(());
        };
        if self.role == Role::Fetch {
            for read in &self.readable {
                if parent.within(read) {
                    return Err(io::Error::other("fetch writes overlap the checkout"));
                }
            }
        }
        for git in &self.git {
            if git.boundary.overlaps_child_in(parent) {
                return Err(io::Error::other(
                    "a writable directory overlaps the reviewer Git store",
                ));
            }
        }
        #[cfg(target_os = "linux")]
        if self.host.is_some() {
            for write in &self.writable {
                if parent.within(write) {
                    return Err(io::Error::other(
                        "host file snapshot directory overlaps a writable directory",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Check that a Linux host-file snapshot directory does not overlap any writable root
    /// or the run's writable scratch directory.
    #[cfg(target_os = "linux")]
    fn check_host_snapshot(&self, snapshot: &Root, scratch: &Root) -> io::Result<()> {
        for write in self.writable.iter().chain([scratch]) {
            if snapshot.within(write) || write.within(snapshot) {
                return Err(io::Error::other(
                    "host file snapshot directory overlaps a writable directory",
                ));
            }
        }
        Ok(())
    }

    // Whether the run may read the tools installed under the service's home.
    fn home_tools(&self) -> bool {
        !matches!(self.role, Role::Fetch | Role::Source)
    }

    // The `bin` of each unit's protected place, for the profiles that may start programs
    // there. None where the places cannot be used.
    fn unit_programs(&self) -> Vec<std::fs::File> {
        match &self.unit_places {
            Some(places) if self.home_tools() => places::programs(places).unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn readable(mut self, dirs: &[PathBuf]) -> io::Result<Self> {
        self.readable = dirs
            .iter()
            .map(|dir| Root::open(dir))
            .collect::<io::Result<_>>()?;
        if self.reviewer {
            for root in &self.readable {
                if let Some(git) = git::resolve(root) {
                    let dir = git.boundary.worktree_dir();
                    if !self.git.iter().any(|g| g.boundary.worktree_dir() == dir) {
                        self.git.push(git);
                    }
                }
            }
        }
        Ok(self)
    }

    fn grant_read(self, files: &[PathBuf]) -> io::Result<Self> {
        self.grant_read_as(files, rustix::process::geteuid().as_raw())
    }

    fn grant_read_as(mut self, files: &[PathBuf], uid: u32) -> io::Result<Self> {
        for path in files {
            if let Some(granted) = open_grant_read(path, &self.writable, uid)? {
                self.grant_read.push(granted);
            }
        }
        Ok(self)
    }

    // The run makes its sockets there, so it must be able to write there.
    fn sockets(mut self, dir: Option<&Path>) -> io::Result<Self> {
        let Some(dir) = dir else {
            return Ok(self);
        };
        if cfg!(not(target_os = "linux")) {
            return Err(io::Error::other("--sockets is for Linux only"));
        }
        if self.role == Role::Source {
            return Err(io::Error::other("the source profile has no sockets"));
        }
        let root = Root::open(dir)?;
        if !self.writable.iter().any(|write| root.within(write)) {
            return Err(io::Error::other(
                "the sockets directory is not inside a writable one",
            ));
        }
        self.sockets = Some(root.into());
        Ok(self)
    }

    fn terminal(mut self, asked: bool) -> io::Result<Self> {
        if asked {
            match self.role {
                Role::Source => {
                    return Err(io::Error::other("the source profile has no terminals"));
                }
                Role::Fetch => {
                    return Err(io::Error::other("the fetch profile has no terminals"));
                }
                Role::Seat | Role::BuilderStep => {}
            }
        }
        self.terminal = asked;
        Ok(self)
    }

    fn new(
        profile: Profile,
        writable: &[PathBuf],
        program: &Path,
        args: &[OsString],
    ) -> io::Result<Self> {
        Self::with_home(
            profile,
            writable,
            program,
            args,
            seatbelt::service_home().ok(),
        )
    }

    fn with_home(
        profile: Profile,
        writable: &[PathBuf],
        program: &Path,
        args: &[OsString],
        home: Option<PathBuf>,
    ) -> io::Result<Self> {
        let role = profile.role();
        let is_agy = role == Role::Seat && program.file_name() == Some(OsStr::new("seat-agy"));
        let agy_run = is_agy && is_seat_run(args);
        let session_index = match (profile, writable) {
            (Profile::Reviewer | Profile::Seat, [_]) => 0,
            _ => 1,
        };
        let writable = writable
            .iter()
            .enumerate()
            .map(|(index, dir)| {
                let root = Root::open(dir)?;
                if agy_run && index == session_index && root.path != std::path::absolute(dir)? {
                    return Err(io::Error::other("redirected Agy session directory"));
                }
                Ok(root)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut read = vec![program.canonicalize()?];
        let mut pinned_cwds = Vec::new();
        let mut credential = None;
        let mut agy = None;
        let mut host = None;
        let mut host_flag = false;
        let reviewer = matches!(profile, Profile::Reviewer);
        // The seat adaptor needs its binding document and checkout. A reviewer's
        // checkout can differ from the writable test tree.
        if role == Role::Seat
            && program
                .file_name()
                .is_some_and(|s| s.as_encoded_bytes().starts_with(b"seat-"))
        {
            let session = writable
                .get(session_index)
                .map(|root| root.path.as_path())
                .filter(|dir| {
                    dir.parent().and_then(Path::file_name) == Some(OsStr::new("sessions"))
                });
            if agy_run {
                let home = home.ok_or_else(|| io::Error::other("service HOME is missing"))?;
                agy = Some(agy::Login::new(home, session));
            } else if !is_agy {
                credential = session.and_then(|dir| login_file(dir, program, args));
            }
            // Scan only the unit's words, so a kit option's value is never
            // taken for a path and `--host-file h --binding b` still grants b.
            let kit = kit_args(args);
            let mut words = kit.words.into_iter();
            while let Some(arg) = words.next() {
                if arg == "--" {
                    break;
                }
                let (is_cwd, value) = if arg == "--binding" {
                    (false, words.next())
                } else if arg == "--cwd" {
                    (true, words.next())
                } else {
                    let bytes = arg.as_bytes();
                    if let Some(value) = bytes.strip_prefix(b"--binding=") {
                        (false, Some(OsStr::from_bytes(value)))
                    } else if let Some(value) = bytes.strip_prefix(b"--cwd=") {
                        (true, Some(OsStr::from_bytes(value)))
                    } else {
                        (false, None)
                    }
                };
                if let Some(path) = value {
                    let path = Path::new(path).canonicalize()?;
                    if is_cwd
                        && reviewer
                        && let Ok(root) = Root::open(&path)
                    {
                        read.push(root.path.clone());
                        pinned_cwds.push(root);
                    } else {
                        read.push(path);
                    }
                }
            }
            // The adaptor reads an explicit host file instead of the default.
            // A missing one is the adaptor's own error.
            let path = match kit.host_file {
                Some(path) => Some(PathBuf::from(path)),
                None => hgl_ai_kit::settings::default_path().ok(),
            };
            if let Some(path) = path
                && path.is_file()
            {
                host = Some(path.canonicalize()?);
                host_flag = kit.host_file.is_some();
            }
        }
        let mut git: Vec<git::ResolvedGit> = Vec::new();
        if reviewer {
            for root in &pinned_cwds {
                if let Some(resolved) = git::resolve(root) {
                    let dir = resolved.boundary.worktree_dir();
                    if !git.iter().any(|g| g.boundary.worktree_dir() == dir) {
                        git.push(resolved);
                    }
                }
            }
        }
        Ok(Self {
            role,
            reviewer,
            writable,
            readable: Vec::new(),
            grant_read: Vec::new(),
            sockets: None,
            terminal: false,
            read,
            unit_places: None,
            pinned_cwds,
            git,
            credential,
            agy,
            host,
            host_flag,
        })
    }
}

/// Lossless representation of a Unix path or argument.
///
/// Valid UTF-8 serializes as a plain JSON string. Non-UTF-8 byte sequences serialize as
/// `{"utf8_lossy": "...", "bytes_hex": "..."}` so arbitrary Unix bytes remain distinct
/// from literal `U+FFFD` replacement characters.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum UnixString {
    Utf8(String),
    NonUtf8 {
        utf8_lossy: String,
        bytes_hex: String,
    },
}

impl UnixString {
    pub fn from_os_str(os: &OsStr) -> Self {
        use std::fmt::Write as _;
        match os.to_str() {
            Some(s) => Self::Utf8(s.to_owned()),
            None => {
                let bytes = os.as_bytes();
                let mut bytes_hex = String::with_capacity(bytes.len() * 2);
                for &b in bytes {
                    let _ = write!(bytes_hex, "{b:02x}");
                }
                Self::NonUtf8 {
                    utf8_lossy: os.to_string_lossy().into_owned(),
                    bytes_hex,
                }
            }
        }
    }

    pub fn from_path(path: &Path) -> Self {
        Self::from_os_str(path.as_os_str())
    }

    /// Format a resolved path for human-readable output with unambiguous quoting and escaping.
    /// UTF-8 paths render as `"..."`; non-UTF-8 paths render as `b"..."`.
    pub fn format_path(&self) -> String {
        self.format_arg()
    }

    /// Format an argv element for human-readable output with unambiguous quoting and escaping.
    /// UTF-8 strings render as `"..."`; non-UTF-8 strings render as `b"..."`.
    pub fn format_arg(&self) -> String {
        match self {
            Self::Utf8(s) => format!("{s:?}"),
            Self::NonUtf8 { bytes_hex, .. } => format_hex_bytes_literal(bytes_hex),
        }
    }
}

fn format_hex_bytes_literal(hex: &str) -> String {
    let mut out = String::from("b\"");
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        if let Ok(text) = std::str::from_utf8(pair)
            && let Ok(byte) = u8::from_str_radix(text, 16)
        {
            for escaped in std::ascii::escape_default(byte) {
                out.push(escaped as char);
            }
        }
    }
    out.push('"');
    out
}

/// Resolved sandbox plan produced without creating tempdirs or OS sandbox state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SandboxPlan {
    pub profile: Profile,
    pub role: &'static str,
    pub writable: Vec<UnixString>,
    pub readable: Vec<UnixString>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub grant_read: Vec<UnixString>,
    pub sockets: Option<UnixString>,
    /// Whether `--terminal` was passed.
    pub terminal_flag: bool,
    /// Whether the effective sandbox policy allows terminal access.
    pub terminal: bool,
    pub network: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_file: Option<UnixString>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_read: Vec<UnixString>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub git_worktrees: Vec<UnixString>,
}

fn unix_path(path: impl AsRef<Path>) -> UnixString {
    UnixString::from_path(path.as_ref())
}

pub(crate) fn effective_terminal(role: Role, flag: bool, is_macos: bool) -> bool {
    if is_macos {
        matches!(role, Role::Seat | Role::BuilderStep)
    } else {
        flag
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn check_macos_fetch_paths(role: Role, readable: &[&Path]) -> io::Result<()> {
    if role == Role::Fetch {
        for path in readable {
            seatbelt::git_entries(path)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_preflight(opts: &LaunchOptions) -> io::Result<seatbelt::Stack> {
    if seatbelt::probe::is_confined()? {
        return Err(io::Error::other("cannot apply a nested Seatbelt profile"));
    }
    let endpoint = std::env::var_os(seatbelt::ENDPOINT_ENV);
    let stack = seatbelt::Stack::detect(&seatbelt::service_home()?, endpoint.as_deref())?;
    let readable: Vec<&Path> = opts.readable.iter().map(|r| r.path.as_path()).collect();
    check_macos_fetch_paths(opts.role, &readable)?;
    Ok(stack)
}

/// Validate sandbox options with the same rules as [`Launch::prepare`] and return the
/// resolved plan without creating tempdirs or OS sandbox state.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    profile: Option<Profile>,
    writable: &[PathBuf],
    readable: &[PathBuf],
    grant_read: &[PathBuf],
    sockets: Option<&Path>,
    terminal: bool,
    program: &Path,
    args: &[OsString],
) -> io::Result<Option<SandboxPlan>> {
    plan_with(
        profile, writable, readable, grant_read, sockets, terminal, program, args, None, true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_with(
    profile: Option<Profile>,
    writable: &[PathBuf],
    readable: &[PathBuf],
    grant_read: &[PathBuf],
    sockets: Option<&Path>,
    terminal: bool,
    program: &Path,
    args: &[OsString],
    scratch_parent: Option<&Path>,
    check_live_platform: bool,
) -> io::Result<Option<SandboxPlan>> {
    if profile.is_none()
        && writable.is_empty()
        && readable.is_empty()
        && grant_read.is_empty()
        && sockets.is_none()
        && !terminal
    {
        return Ok(None);
    }
    let profile = profile.unwrap_or(Profile::Seat);
    let opts = LaunchOptions::new(profile, writable, program, args)?
        .readable(readable)?
        .grant_read(grant_read)?
        .sockets(sockets)?
        .terminal(terminal)?;
    let _ = check_live_platform;
    #[cfg(target_os = "macos")]
    if check_live_platform {
        macos_preflight(&opts)?;
    } else {
        let readable: Vec<&Path> = opts.readable.iter().map(|r| r.path.as_path()).collect();
        check_macos_fetch_paths(opts.role, &readable)?;
    }
    #[cfg(target_os = "linux")]
    if check_live_platform && opts.sockets.is_some() {
        broker::supported()?;
    }
    opts.check_readable_with(None)?;
    let owned_temp;
    let parent_path = match scratch_parent {
        Some(dir) => dir,
        None => {
            owned_temp = std::env::temp_dir().canonicalize()?;
            owned_temp.as_path()
        }
    };
    let parent_root = if parent_path.parent().is_some() {
        Some(Root::open(parent_path)?)
    } else {
        None
    };
    opts.check_scratch_parent(parent_root.as_ref())?;
    let network = if opts.role == Role::Source {
        "none"
    } else if cfg!(target_os = "macos") {
        match opts.role {
            Role::Seat => "seat",
            Role::BuilderStep => "local",
            Role::Fetch => "fetch",
            Role::Source => "none",
        }
    } else {
        "allowed"
    };
    let terminal = effective_terminal(opts.role, opts.terminal, cfg!(target_os = "macos"));
    Ok(Some(SandboxPlan {
        profile,
        role: opts.role.name(),
        writable: opts.writable.iter().map(|r| unix_path(&r.path)).collect(),
        readable: opts.readable.iter().map(|r| unix_path(&r.path)).collect(),
        grant_read: opts.grant_read.iter().map(|g| unix_path(&g.path)).collect(),
        sockets: opts.sockets.as_ref().map(|r| unix_path(&r.path)),
        terminal_flag: opts.terminal,
        terminal,
        network,
        host_file: opts.host.as_ref().map(unix_path),
        extra_read: opts.read.iter().skip(1).map(unix_path).collect(),
        git_worktrees: opts
            .git
            .iter()
            .map(|g| unix_path(g.boundary.worktree_dir()))
            .collect(),
    }))
}

pub struct Launch {
    #[cfg(target_os = "linux")]
    rules: linux::Rules,
    #[cfg(target_os = "macos")]
    launch: seatbelt::Launch,
    #[cfg(target_os = "macos")]
    tree: crate::procs::macos::StepTree,
    #[cfg(target_os = "macos")]
    direct_git: Option<(PathBuf, PathBuf)>,
    #[cfg(target_os = "macos")]
    _control: tempfile::TempDir,
}

impl Launch {
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        profile: Option<Profile>,
        writable: &[PathBuf],
        readable: &[PathBuf],
        grant_read: &[PathBuf],
        sockets: Option<&Path>,
        terminal: bool,
        program: &Path,
        args: &[OsString],
    ) -> io::Result<Option<Self>> {
        // The reviewer example names its grants without an explicit profile.
        // A flag of the sandbox never starts an unsandboxed run, so each alone applies one.
        if profile.is_none()
            && writable.is_empty()
            && readable.is_empty()
            && grant_read.is_empty()
            && sockets.is_none()
            && !terminal
        {
            return Ok(None);
        }
        let mut opts =
            LaunchOptions::new(profile.unwrap_or(Profile::Seat), writable, program, args)?
                .readable(readable)?
                .grant_read(grant_read)?
                .sockets(sockets)?
                .terminal(terminal)?;
        let host_file = hgl_ai_kit::settings::default_path().ok();
        opts.unit_places = crate::settings::unit_places(host_file.as_deref());
        // A parent Seatbelt profile can grant the whole checkout. It cannot
        // stand in for the requested narrower grants, and profiles cannot nest.
        #[cfg(target_os = "linux")]
        let launch = Self {
            rules: linux::Rules::new(&opts, program)?,
        };
        #[cfg(target_os = "macos")]
        let launch = {
            let stack = macos_preflight(&opts)?;
            Self::seat(&opts, program, stack)?
        };
        Ok(Some(launch))
    }

    #[cfg(target_os = "macos")]
    pub fn set_admission(&mut self, state: crate::host::SandboxAdmission) {
        self.launch.mark_admission(state);
    }

    pub fn command(&self, program: &Path) -> io::Result<Command> {
        #[cfg(target_os = "linux")]
        {
            let target = self.rules.direct_git_shim(program).unwrap_or(program);
            Ok(Command::new(target))
        }
        #[cfg(target_os = "macos")]
        {
            let target = self
                .direct_git
                .as_ref()
                .filter(|(selected, _)| selected == program)
                .map_or(program, |(_, shim)| shim.as_path());
            self.launch.command(target)
        }
    }

    pub(crate) fn track(&self, _child: &mut CapChild) {
        #[cfg(target_os = "macos")]
        _child.track_step(self.tree.clone());
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn step(&self) -> io::Result<linux::Step> {
        self.rules.step()
    }

    #[cfg(target_os = "macos")]
    fn seat(opts: &LaunchOptions, program: &Path, stack: seatbelt::Stack) -> io::Result<Self> {
        use seatbelt::Network;
        let control = tempfile::tempdir()?;
        let root = control.path().canonicalize()?;
        let marker = root.join("marker");
        let record = root.join("record");
        std::fs::write(&marker, [])?;
        std::fs::write(&record, [])?;
        let tree = crate::procs::macos::StepTree::new(&marker, &record)?;
        // A denied placeholder must never contain the child's HOME or TMPDIR.
        let placeholder = root.join("work");
        let scratch = root.join("scratch");
        std::fs::create_dir(&scratch)?;
        // WORK is the read-only checkout of a fetch, else the first writable tree.
        let fetch = opts.role == Role::Fetch;
        let (first, state) = if fetch {
            (opts.readable.first(), None)
        } else {
            (opts.writable.first(), opts.writable.get(1))
        };
        let [first, state] = [first, state].map(|root| root.map(|root| root.path.as_path()));
        if first.is_none() {
            std::fs::create_dir(&placeholder)?;
        }
        let work = first.unwrap_or(&placeholder);
        opts.check_readable(&Root::open(&scratch)?)?;
        let cache: &Path = if fetch { &scratch } else { work };
        let network = match opts.role {
            Role::Seat => Network::LoopbackSeat(stack.seat_port),
            // net-local excludes SSH and v2's default egress proxy port.
            Role::BuilderStep => Network::Local(3128),
            Role::Fetch => Network::Fetch,
            Role::Source => Network::None,
        };
        let mut run = seatbelt::Launch::prepare(
            opts.role, network, stack.mode, work, cache, &scratch, state,
        )?;
        run.check_roots(work, cache, state)?;
        if opts.role == Role::BuilderStep {
            run = run.builder_step(false);
        }
        if first.is_none() {
            run.deny_tree(&placeholder)?;
        }
        run.grant_program(program)?;
        if opts.home_tools()
            && let Ok(home) = seatbelt::service_home()
        {
            run.toolchain(&home)?;
        }
        // Without usable places the run starts all the same, with no grant for them.
        for bin in places::names(&opts.unit_programs()) {
            run.grant_readable(&bin)?;
        }
        let mut path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        // The builder and the tester give their steps the tools that they chose.
        let named = std::env::var_os("DEVELOPER_DIR");
        let selected = Path::new(seatbelt::compiler::SELECTED);
        if opts.role == Role::Seat
            && let Some(tools) = run.compiler(named.as_deref(), selected)
        {
            let sdkroot = std::env::var_os("SDKROOT");
            path = run.use_compiler(&tools, &path, sdkroot.as_deref())?;
            run.set_env("PATH", &path);
        }
        for path in &opts.read {
            if opts.pinned_cwds.iter().any(|root| root.path == *path) {
                continue;
            }
            run.grant(path, false)?;
        }
        for root in &opts.pinned_cwds {
            run.grant_readable(&root.path)?;
        }
        if let Some(path) = &opts.credential {
            run.grant_login_file(path);
        }
        if let Some(login) = &opts.agy {
            // Only the adaptor sees the original HOME. HUB_CONFIG and the
            // scratch grants still refer to Seatbelt's private directory.
            run.set_env("HOME", &login.home);
            for path in &login.files {
                run.grant_login_file(path);
            }
        }
        for granted in &opts.grant_read {
            run.grant_resolved_file(&granted.path)?;
        }
        // An explicit --host-file still wins in the adaptor. The variable names
        // the same file for any hgl-ai command the seat runs.
        if let Some(host) = &opts.host {
            let granted = run.grant(host, false)?;
            run.set_env(hgl_ai_kit::settings::HOST_FILE_ENV, granted);
        }
        for root in opts.writable.iter().skip(usize::from(!fetch)) {
            run.grant_prepared_scratch(&root.path)?;
        }
        for root in opts.readable.iter().skip(usize::from(fetch)) {
            run.grant_readable(&root.path)?;
        }
        for resolved in &opts.git {
            run.deny_resolved_tree(&resolved.boundary.locks)?;
        }
        let grants: Vec<_> = opts.git.iter().filter_map(|g| g.grant.as_ref()).collect();
        let mut direct_git_shim = None;
        if !grants.is_empty() {
            let (direct_git, path_git) = git::resolve_git_executables(program)?;
            if direct_git.is_some() || path_git.is_some() {
                let exe = std::env::current_exe()?;
                let view_dir = root.join("git");
                std::fs::create_dir(&view_dir)?;
                let view = git::materialize_all(
                    &view_dir,
                    &grants,
                    &exe,
                    direct_git.as_deref(),
                    path_git.as_deref(),
                )?;
                run.grant_readable(&view.root)?;
                run.grant(&exe, false)?;
                if let Some(path_git) = &path_git {
                    run.grant(path_git, false)?;
                }
                for grant in &grants {
                    for dir in &grant.dirs {
                        run.grant_readable(&dir.path)?;
                    }
                    for dir in &grant.absent_dirs {
                        run.grant_readable(dir)?;
                    }
                    for file in &grant.files {
                        run.grant_resolved_file(file)?;
                    }
                }
                if let Some(bin_dir) = &view.bin_dir {
                    run.set_env("PATH", git::prepend_path(bin_dir, &path)?);
                }
                direct_git_shim = direct_git.zip(view.direct_shim);
            }
        }
        if fetch {
            for root in &opts.readable {
                run.deny_git(&root.path)?;
            }
        }
        run.stdio_file(&marker)?;
        run.deny_file(&record)?;
        Ok(Self {
            launch: run,
            tree,
            direct_git: direct_git_shim,
            _control: control,
        })
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_grants_reviewer_linked_git_read_only_and_denies_locks_and_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    let common = work.join("clones/demo");
    let gitdir = common.join("worktrees/src");
    let other_gitdir = common.join("worktrees/other");
    let locks = work.join("clones/.locks");
    let src = work.join(".tasks/demo#1/demo#1/src");
    let mine = root.join("sessions/mine");
    for path in [
        &gitdir,
        &gitdir.join("logs"),
        &gitdir.join("modules"),
        &gitdir.join("refs"),
        &other_gitdir,
        &common.join("objects"),
        &common.join("refs"),
        &common.join("info"),
        &locks,
        &work.join("clones/other"),
        &src,
        &mine,
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    let cfg = "[core]\n\tbare = true\n\
               [remote \"origin\"]\n\turl = https://user:secret@forge.invalid/demo.git\n\
               [http]\n\textraHeader = Authorization: Bearer secret\n";
    std::fs::write(common.join("config"), cfg).unwrap();
    std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(common.join("credential"), "secret").unwrap();
    std::fs::write(locks.join("demo.lock"), "lock").unwrap();
    let dot_git = src.join(".git");
    let head = "0123456789abcdef0123456789abcdef01234567\n";
    std::fs::write(gitdir.join("HEAD"), head).unwrap();
    std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    std::fs::write(gitdir.join("gitdir"), format!("{}\n", dot_git.display())).unwrap();
    std::fs::write(gitdir.join("index"), "DIRC").unwrap();
    std::fs::write(gitdir.join("shallow"), head).unwrap();
    std::fs::write(
        gitdir.join("FETCH_HEAD"),
        "0123456789abcdef0123456789abcdef01234567\t\tbranch of https://u:secret@forge.invalid/\n",
    )
    .unwrap();
    std::fs::write(
        gitdir.join("config.worktree"),
        "[http]\n\textraHeader = Authorization: Bearer secret\n",
    )
    .unwrap();
    std::fs::write(&dot_git, format!("gitdir: {}\n", gitdir.display())).unwrap();
    let program = root.join("seat-agy");
    std::fs::write(&program, []).unwrap();
    let cwd = src.clone().into_os_string();
    let args = ["run".into(), "--cwd".into(), cwd];
    let opts = LaunchOptions::with_home(
        Profile::Reviewer,
        std::slice::from_ref(&mine),
        &program,
        &args,
        Some(root.clone()),
    )
    .unwrap();
    let launch = Launch::seat(&opts, &program, seatbelt::Stack::MULTI_USER).unwrap();
    let command = launch.command(&program).unwrap();
    let view_root = launch._control.path().canonicalize().unwrap().join("git");
    let projected = std::fs::read_to_string(view_root.join("repos/0/common/config")).unwrap();
    assert!(projected.contains("bare = true"));
    assert!(!projected.contains("secret") && !projected.contains("extraHeader"));
    assert!(view_root.join("bin/git").is_file());
    let bin_prefix = format!("{}:", view_root.join("bin").display());
    assert!(command.get_envs().any(|(k, v)| {
        k == "PATH"
            && v.and_then(OsStr::to_str)
                .is_some_and(|p| p.starts_with(&bin_prefix))
    }));
    // Global GIT_DIR / GIT_WORK_TREE are never exported; discovery stays scoped.
    let has_git_env = command
        .get_envs()
        .any(|(k, _)| k == "GIT_DIR" || k == "GIT_WORK_TREE");
    assert!(!has_git_env);
    let argv: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    let (params, tail) = argv.split_at(argv.iter().position(|arg| *arg == "-p").unwrap());
    let profile = tail[1];
    let key_for = |target: &Path| -> Vec<&str> {
        params
            .iter()
            .filter_map(|arg| arg.split_once('='))
            .filter(|(_, value)| Path::new(value) == target)
            .map(|(key, _)| key)
            .collect()
    };
    for subpath in [
        view_root.as_path(),
        common.join("objects").as_path(),
        common.join("refs").as_path(),
        common.join("info").as_path(),
        gitdir.join("logs").as_path(),
        gitdir.join("modules").as_path(),
        gitdir.join("refs").as_path(),
    ] {
        let keys = key_for(subpath);
        assert_eq!(keys.len(), 1, "{subpath:?}");
        let key = keys[0];
        assert!(profile.contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#)));
        assert!(!profile.contains(&format!(r#"file-write* (subpath (param "{key}"))"#)));
    }
    for literal in [
        common.join("packed-refs"),
        common.join("HEAD"),
        common.join("shallow"),
        gitdir.join("index"),
        gitdir.join("shallow"),
    ] {
        let keys = key_for(&literal);
        assert_eq!(keys.len(), 1, "{literal:?}");
        let key = keys[0];
        assert!(profile.contains(&format!(r#"(allow file-read* (literal (param "{key}")))"#)));
        assert!(!profile.contains(&format!(r#"file-write* (literal (param "{key}"))"#)));
    }
    let deny_keys = key_for(&locks);
    assert_eq!(deny_keys.len(), 1);
    let deny_key = deny_keys[0];
    let deny_rule = format!(r#"(deny file-read* file-write* (subpath (param "{deny_key}")))"#);
    let last_allow = profile.rfind("(allow file-read*").unwrap();
    assert!(profile.rfind(&deny_rule).unwrap() > last_allow);
    // Neither `<common>/config`, `<gitdir>` itself, `<gitdir>/FETCH_HEAD`,
    // nor any forbidden sibling/credential has a grant.
    for forbidden in [
        work.join("clones"),
        common.clone(),
        common.join("config"),
        common.join("worktrees"),
        gitdir.clone(),
        gitdir.join("FETCH_HEAD"),
        gitdir.join("config.worktree"),
        gitdir.join("HEAD"),
        gitdir.join("commondir"),
        gitdir.join("gitdir"),
        other_gitdir,
        work.join("clones/other"),
        common.join("credential"),
    ] {
        assert!(key_for(&forbidden).is_empty(), "{forbidden:?}");
    }

    // A direct explicit `/custom/git` uses a shim targeting that exact binary,
    // not whichever `git` stands first on `PATH`.
    let custom_dir = root.join("custom");
    std::fs::create_dir(&custom_dir).unwrap();
    let custom_git = custom_dir.join("git");
    std::fs::write(&custom_git, "#!/bin/sh\n").unwrap();
    let direct_opts = LaunchOptions::with_home(
        Profile::Reviewer,
        std::slice::from_ref(&mine),
        &custom_git,
        &[],
        Some(root.clone()),
    )
    .unwrap()
    .readable(std::slice::from_ref(&src))
    .unwrap();
    let direct_launch =
        Launch::seat(&direct_opts, &custom_git, seatbelt::Stack::MULTI_USER).unwrap();
    let direct_view = direct_launch._control.path().canonicalize().unwrap();
    let direct_shim = direct_view.join("git/direct-git");
    let direct_cmd = direct_launch.command(&custom_git).unwrap();
    assert_eq!(direct_cmd.get_args().last(), Some(direct_shim.as_os_str()));
    let shim_text = std::fs::read_to_string(&direct_shim).unwrap();
    let custom_str = custom_git.to_str().unwrap();
    assert!(shim_text.contains(custom_str), "{shim_text}");
}

#[cfg(test)]
#[test]
fn every_profile_but_source_and_fetch_takes_the_terminal_flag() {
    use clap::ValueEnum;
    for profile in Profile::value_variants() {
        let options = || LaunchOptions::new(*profile, &[], Path::new("/bin/sh"), &[]).unwrap();
        let refused = matches!(profile, Profile::Source | Profile::Fetch);
        assert_eq!(options().terminal(true).is_err(), refused);
        assert!(options().terminal(false).is_ok_and(|opts| !opts.terminal));
    }
}

#[cfg(test)]
#[test]
fn seat_login_grants_follow_the_verb_after_kit_options() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let mine = home.join("sessions/mine");
    let agy = home.join("seat-agy");
    let codex = home.join("seat-codex");
    fs::write(&agy, []).unwrap();
    fs::write(&codex, []).unwrap();
    for name in [
        "auth.json",
        ".gemini/antigravity-cli/antigravity-oauth-token",
    ] {
        let file = home.join(name);
        let link = mine.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(&file, "fixture").unwrap();
        symlink(file, link).unwrap();
    }

    for (args, run) in [
        (&["run"][..], true),
        (&["--json", "run"], true),
        (&["--host-file", "host", "run"], true),
        (&["--host-file=host", "run"], true),
        (&["--request", "req", "run"], true),
        (&["--request=req", "run"], true),
        (
            &["--request=req", "--host-file", "host", "run", "--json"],
            true,
        ),
        (&["--json", "usage", "run"], false),
        (&["--request=req", "login"], false),
        (&["--host-file", "run", "login"], false),
        (&["--request", "run"], false),
        (&["--host-file"], false),
        (&["--json", "--request"], false),
        (&["--json=true", "run"], false),
        (&["--", "run"], false),
        (&["--unknown", "run"], false),
        (&[], false),
    ] {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let options = |program: &Path| {
            LaunchOptions::with_home(
                Profile::Reviewer,
                std::slice::from_ref(&mine),
                program,
                &args,
                Some(home.clone()),
            )
            .unwrap()
        };
        let opts = options(&agy);
        assert_eq!(
            opts.agy.map(|login| login.files.len()),
            run.then_some(1),
            "{args:?}"
        );
        assert_eq!(
            options(&codex).credential,
            run.then(|| home.join("auth.json")),
            "{args:?}"
        );
    }
}

#[cfg(test)]
#[test]
fn an_explicit_host_file_is_the_seat_grant_wherever_the_kit_takes_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mine = root.join("sessions/mine");
    let task = root.join("task");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&task).unwrap();
    let binding = root.join("binding.json");
    let host = root.join("host.toml");
    let link = root.join("host-link.toml");
    std::fs::write(&binding, []).unwrap();
    std::fs::write(&host, []).unwrap();
    std::os::unix::fs::symlink(&host, &link).unwrap();
    let (b, t, h, l) = (
        binding.to_str().unwrap(),
        task.to_str().unwrap(),
        host.to_str().unwrap(),
        link.to_str().unwrap(),
    );
    let inline = format!("--host-file={h}");
    let missing = root.join("missing.toml");
    let missing = missing.to_str().unwrap();
    for adaptor in ["seat-agy", "seat-codex", "seat-claude"] {
        let program = root.join(adaptor);
        std::fs::write(&program, []).unwrap();
        for (args, read) in [
            (
                &["--host-file", h, "run", "--binding", b, "--cwd", t][..],
                true,
            ),
            (&[inline.as_str(), "run", "--binding", b, "--cwd", t], true),
            (
                &[
                    "--json",
                    "--host-file",
                    l,
                    "run",
                    "--cwd",
                    t,
                    "--binding",
                    b,
                ],
                true,
            ),
            (&["--host-file", missing, "--host-file", h, "run"], false),
            (&["run", "--binding", b, "--host-file", h, "--cwd", t], true),
            (&["run", "--binding", "--host-file", h, b, "--cwd", t], true),
            (&["--request", "req", "--host-file", h, "run"], false),
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            assert!(is_seat_run(&args), "{args:?}");
            let opts = LaunchOptions::with_home(
                Profile::Reviewer,
                std::slice::from_ref(&mine),
                &program,
                &args,
                Some(root.clone()),
            )
            .unwrap();
            assert_eq!(opts.host.as_ref(), Some(&host), "{adaptor} {args:?}");
            assert!(opts.host_flag, "{adaptor} {args:?}");
            let mut expected = vec![program.clone()];
            if read {
                expected.extend([binding.clone(), task.clone()]);
            }
            let mut actual = opts.read.clone();
            actual[1..].sort();
            assert_eq!(actual, expected, "{adaptor} {args:?}");
        }
        // The adaptor ignores the default when the flag names another file.
        let args: Vec<_> = ["--host-file", missing, "run"].map(OsString::from).into();
        let opts = LaunchOptions::with_home(
            Profile::Reviewer,
            std::slice::from_ref(&mine),
            &program,
            &args,
            Some(root.clone()),
        )
        .unwrap();
        assert_eq!(opts.host, None);
        assert!(!opts.host_flag);
        // Without the flag, whatever default is granted is not the flag's.
        let opts = LaunchOptions::with_home(
            Profile::Reviewer,
            std::slice::from_ref(&mine),
            &program,
            &["run".into()],
            Some(root.clone()),
        )
        .unwrap();
        assert!(!opts.host_flag);
    }
}

#[cfg(test)]
#[test]
fn rewrite_host_file_arg_replaces_only_the_winning_host_file() {
    for (input, expected) in [
        ("--host-file a run", "--host-file /s run"),
        ("--host-file=a run", "--host-file=/s run"),
        (
            "--host-file a --host-file b run",
            "--host-file a --host-file /s run",
        ),
        (
            "--host-file=a --host-file b run",
            "--host-file=a --host-file /s run",
        ),
        ("--host-file --binding run", "--host-file /s run"),
        ("--request --host-file r", "--request --host-file r"),
        (
            "run --binding --host-file a b",
            "run --binding --host-file /s b",
        ),
        (
            "--host-file a run --host-file",
            "--host-file /s run --host-file",
        ),
        ("run --cwd t", "run --cwd t"),
    ] {
        let mut args: Vec<OsString> = input.split(' ').map(OsString::from).collect();
        rewrite_host_file_arg(&mut args, Path::new("/s"));
        let actual: Vec<String> = args.into_iter().map(|a| a.into_string().unwrap()).collect();
        let expected: Vec<&str> = expected.split(' ').collect();
        assert_eq!(actual, expected, "{input}");
    }
}

// A kit option's value is never a unit flag, nor the next word its value.
// Neither "run" nor "--binding" exists, so taking either for a path fails.
#[cfg(test)]
#[test]
fn kit_option_values_are_not_scanned_for_unit_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let program = root.join("seat-claude");
    std::fs::write(&program, []).unwrap();
    for args in [
        &["--host-file", "--binding", "run"][..],
        &["--host-file", "--cwd", "run"],
        &["--request", "--cwd", "run"],
        &["--request", "--binding", "run"],
        &[
            "--json",
            "--request",
            "--binding",
            "--host-file",
            "--cwd",
            "run",
        ],
        &["run", "--host-file", "--binding"],
        &["run", "--request", "--cwd"],
    ] {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        assert!(is_seat_run(&args), "{args:?}");
        let opts = LaunchOptions::with_home(Profile::Seat, &[], &program, &args, None)
            .unwrap_or_else(|e| panic!("{args:?}: {e}"));
        assert_eq!(opts.read, std::slice::from_ref(&program), "{args:?}");
    }
    let words = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let kit = kit_args(&args);
        let words: Vec<_> = kit
            .words
            .iter()
            .map(|w| w.to_str().unwrap().to_owned())
            .collect();
        (kit.host_file.map(|h| h.to_str().unwrap().to_owned()), words)
    };
    assert_eq!(
        words(&["--host-file", "--binding", "run", "--binding", "b"]),
        (
            Some("--binding".into()),
            vec!["run".into(), "--binding".into(), "b".into()]
        )
    );
    assert_eq!(
        words(&["--host-file=", "--json=x", "run", "--host-file"]),
        (Some("".into()), vec!["--json=x".into(), "run".into()])
    );
}

#[cfg(test)]
#[test]
fn seats_only_read_a_regular_login_file_linked_from_their_binding() {
    check_login_file("seat-example", ".credentials.json");
    check_login_file("seat-codex", "auth.json");
}

#[cfg(test)]
fn check_login_file(adaptor: &str, name: &str) {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let login = dir.path().canonicalize().unwrap();
    let program = login.join(adaptor);
    let credential = login.join(name);
    let mine = login.join("sessions/mine");
    let other = login.join("sessions/other");
    let tree = login.join("trees/mine");
    for path in [&mine, &other, &tree] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(&program, []).unwrap();
    fs::write(&credential, "fixture").unwrap();
    let link = mine.join(name);
    symlink(&credential, &link).unwrap();
    symlink(&credential, tree.join(name)).unwrap();
    let reads = |profile, grants: &[PathBuf]| {
        let opts = LaunchOptions::new(profile, grants, &program, &["run".into()]).unwrap();
        assert_eq!(opts.read, std::slice::from_ref(&program));
        opts.credential
    };
    let sole = std::slice::from_ref(&mine);
    let both = &[tree.clone(), mine.clone()];
    let selected = |expected| {
        assert_eq!(reads(Profile::Reviewer, sole), expected);
        assert_eq!(reads(Profile::Reviewer, both), expected);
        assert_eq!(reads(Profile::Seat, sole), expected);
        assert_eq!(reads(Profile::Seat, both), expected);
        assert_eq!(reads(Profile::Implementor, both), expected);
    };
    selected(Some(credential.clone()));
    assert_eq!(reads(Profile::Implementor, sole), None);
    for profile in [Profile::Reviewer, Profile::Seat] {
        assert_eq!(reads(profile, &[mine.clone(), tree.clone()]), None);
    }
    assert_eq!(reads(Profile::Reviewer, &[tree]), None);
    if adaptor == "seat-codex" {
        assert_eq!(login_file(&mine, &program, &["usage".into()]), None);
        assert_eq!(reads(Profile::Build, both), None);
    }

    let sibling = other.join(name);
    fs::write(&sibling, "other").unwrap();
    fs::remove_file(&link).unwrap();
    selected(None);
    symlink(&sibling, &link).unwrap();
    selected(None);
    fs::remove_file(&link).unwrap();
    symlink(login.join("sessions/..").join(name), &link).unwrap();
    selected(None);
    fs::remove_file(&link).unwrap();
    symlink(&credential, &link).unwrap();
    #[cfg(target_os = "linux")]
    let checked = reads(Profile::Reviewer, sole).unwrap();
    fs::remove_file(&credential).unwrap();
    symlink(&sibling, &credential).unwrap();
    selected(None);
    #[cfg(target_os = "linux")]
    assert!(linux::open_login_file(&checked).is_err());
    fs::remove_file(&credential).unwrap();
    fs::create_dir(&credential).unwrap();
    selected(None);

    // The same login file granted explicitly via --grant-read works without
    // a binding link and alongside one, and rejects unsafe targets.
    fs::remove_dir(&credential).unwrap();
    fs::write(&credential, "fixture").unwrap();
    fs::remove_file(&link).unwrap();
    let granted = |profile, grants: &[PathBuf], files: &[PathBuf]| {
        LaunchOptions::new(profile, grants, &program, &["run".into()])
            .unwrap()
            .grant_read(files)
    };
    let paths = |opts: LaunchOptions| -> Vec<PathBuf> {
        opts.grant_read.into_iter().map(|g| g.path).collect()
    };
    let file_slice = std::slice::from_ref(&credential);
    for (profile, grants) in [
        (Profile::Reviewer, sole),
        (Profile::Reviewer, both),
        (Profile::Seat, sole),
        (Profile::Seat, both),
        (Profile::Implementor, both),
        (Profile::Implementor, sole),
    ] {
        assert_eq!(
            paths(granted(profile, grants, file_slice).unwrap()),
            vec![credential.clone()],
            "{profile:?}"
        );
    }
    // Both mechanisms active together keep both grants intact.
    symlink(&credential, &link).unwrap();
    let combined = granted(Profile::Reviewer, sole, file_slice).unwrap();
    assert_eq!(combined.credential.as_ref(), Some(&credential));
    assert_eq!(paths(combined), vec![credential.clone()]);
    fs::remove_file(&link).unwrap();
    // Missing file gives no grant and succeeds; symlink, directory, hard link
    // or file inside a writable binding are refused.
    fs::remove_file(&credential).unwrap();
    assert!(paths(granted(Profile::Seat, sole, file_slice).unwrap()).is_empty());
    symlink(&sibling, &credential).unwrap();
    assert!(granted(Profile::Seat, sole, file_slice).is_err());
    fs::remove_file(&credential).unwrap();
    fs::hard_link(&sibling, &credential).unwrap();
    assert!(granted(Profile::Seat, sole, file_slice).is_err());
    fs::remove_file(&credential).unwrap();
    fs::create_dir(&credential).unwrap();
    assert!(granted(Profile::Seat, sole, file_slice).is_err());
    let in_mine = mine.join("key");
    fs::write(&in_mine, "writable").unwrap();
    let err = granted(Profile::Seat, sole, &[in_mine]).err().unwrap();
    assert_eq!(err.to_string(), "a granted file is inside a writable one");
}

#[cfg(test)]
#[test]
fn grant_read_validates_files_skips_missing_and_rejects_unsafe_paths() {
    use clap::ValueEnum;
    use std::fs;
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let login = root.join("login");
    let sub = login.join("nested");
    let writable = root.join("writable");
    let writable_sub = writable.join("sub");
    let readable = root.join("readable");
    let scratch = root.join("scratch");
    for dir in [&sub, &writable_sub, &readable, &scratch] {
        fs::create_dir_all(dir).unwrap();
    }
    let token_a = login.join("token-a");
    let token_b = sub.join("token-b");
    let sibling = login.join("sibling");
    let readable_file = readable.join("data");
    let writable_file = writable.join("key");
    let writable_nested_file = writable_sub.join("key");
    for file in [
        &token_a,
        &token_b,
        &sibling,
        &readable_file,
        &writable_file,
        &writable_nested_file,
    ] {
        fs::write(file, "fixture").unwrap();
    }
    let missing_file = login.join("absent");
    let missing_deep = root.join("no-such-dir/sub/absent");
    let program = Path::new("/bin/sh");

    // Repeatable --grant-read works for every profile, skips missing files, and
    // allows files inside a --readable directory (including for fetch).
    for profile in Profile::value_variants() {
        let opts = LaunchOptions::new(*profile, &[], program, &[])
            .unwrap()
            .readable(std::slice::from_ref(&readable))
            .unwrap()
            .grant_read(&[
                token_a.clone(),
                missing_file.clone(),
                token_b.clone(),
                missing_deep.clone(),
                readable_file.clone(),
            ])
            .unwrap();
        opts.check_readable(&Root::open(&scratch).unwrap()).unwrap();
        let got: Vec<&Path> = opts.grant_read.iter().map(|g| g.path.as_path()).collect();
        assert_eq!(
            got,
            vec![
                token_a.as_path(),
                token_b.as_path(),
                readable_file.as_path()
            ],
            "{profile:?}"
        );
    }

    // Syntax refusals: relative path, `.` / `..` segments, root, trailing `/`.
    let base = || LaunchOptions::new(Profile::Seat, std::slice::from_ref(&writable), program, &[]);
    for bad in [
        PathBuf::from(""),
        PathBuf::from("relative"),
        PathBuf::from("login/token-a"),
        PathBuf::from("./token-a"),
        PathBuf::from("../token-a"),
        PathBuf::from("/"),
        PathBuf::from(format!("{}/", token_a.display())),
        PathBuf::from(format!("{}/.", login.display())),
        login.join(".").join("token-a"),
        sub.join("..").join("token-a"),
    ] {
        assert!(
            base()
                .unwrap()
                .grant_read(std::slice::from_ref(&bad))
                .is_err(),
            "{bad:?}"
        );
    }

    // Symlink file, symlinked parent (existing and missing file), directory,
    // regular file as parent component, hard link, and another account's file.
    let link_file = login.join("link-file");
    symlink(&token_a, &link_file).unwrap();
    let link_dir = root.join("link-dir");
    symlink(&login, &link_dir).unwrap();
    let dangling_dir = root.join("dangling-dir");
    symlink(root.join("nowhere"), &dangling_dir).unwrap();
    let hard_link = login.join("hard-link");
    fs::hard_link(&sibling, &hard_link).unwrap();

    for bad in [
        link_file,
        link_dir.join("token-a"),
        link_dir.join("absent"),
        link_dir.join("no-such-sub/absent"),
        dangling_dir.join("absent"),
        login.clone(),
        token_a.join("child"),
        hard_link,
        sibling.clone(),
    ] {
        assert!(
            base()
                .unwrap()
                .grant_read(std::slice::from_ref(&bad))
                .is_err(),
            "{bad:?}"
        );
    }

    // Owned by another account: deterministic check via uid parameter, plus live
    // root-owned file when running unprivileged.
    let other_uid = rustix::process::geteuid().as_raw().wrapping_add(1);
    let err = base()
        .unwrap()
        .grant_read_as(std::slice::from_ref(&token_a), other_uid)
        .err()
        .unwrap();
    assert!(err.to_string().contains("another account"), "{err}");
    if rustix::process::geteuid().as_raw() != 0
        && let Ok(hosts) = Path::new("/etc/hosts").canonicalize()
        && hosts.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        let err = base().unwrap().grant_read(&[hosts]).err().unwrap();
        assert!(err.to_string().contains("another account"), "{err}");
    }

    // Inside a writable directory: existing, nested, missing child, missing nested child.
    for inside in [
        writable_file,
        writable_nested_file,
        writable.join("missing"),
        writable.join("missing-dir/missing"),
        writable_sub.join("missing-dir/missing"),
    ] {
        let err = base()
            .unwrap()
            .grant_read(std::slice::from_ref(&inside))
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "a granted file is inside a writable one",
            "{inside:?}"
        );
    }

    // Renamed parent still triggers the writable-overlap check by directory identity.
    let old = root.join("old");
    let new = root.join("new");
    fs::create_dir(&old).unwrap();
    let in_old = old.join("secret");
    fs::write(&in_old, "x").unwrap();
    let opts = LaunchOptions::new(Profile::Seat, std::slice::from_ref(&old), program, &[]).unwrap();
    fs::rename(&old, &new).unwrap();
    let err = opts.grant_read(&[new.join("secret")]).err().unwrap();
    fs::rename(&new, &old).unwrap();
    assert_eq!(err.to_string(), "a granted file is inside a writable one");

    // A granted file inside scratch is rejected by check_readable.
    let in_scratch = scratch.join("secret");
    fs::write(&in_scratch, "x").unwrap();
    let opts = LaunchOptions::new(Profile::Seat, &[], program, &[])
        .unwrap()
        .grant_read(&[in_scratch])
        .unwrap();
    let err = opts
        .check_readable(&Root::open(&scratch).unwrap())
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "a granted file is inside a writable one");

    // On Linux the pinned O_PATH descriptor keeps the original inode even if the
    // path is replaced with a symlink afterwards.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let pinned_ino = token_a.metadata().unwrap().ino();
        let opts = LaunchOptions::new(Profile::Seat, &[], program, &[])
            .unwrap()
            .grant_read(std::slice::from_ref(&token_a))
            .unwrap();
        fs::remove_file(&token_a).unwrap();
        symlink(&token_b, &token_a).unwrap();
        assert_eq!(
            opts.grant_read[0].file.metadata().unwrap().ino(),
            pinned_ino
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_grants_only_granted_read_files_across_profiles() {
    use clap::ValueEnum;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let login = root.join("login");
    let work = root.join("work");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let token = login.join("Token.json");
    let sibling = login.join("sibling.json");
    let missing = login.join("absent.json");
    std::fs::write(&token, "secret").unwrap();
    std::fs::write(&sibling, "other").unwrap();
    let program = Path::new("/bin/sh");

    for profile in Profile::value_variants() {
        let fetch = matches!(profile, Profile::Fetch);
        let (writable, readable) = if fetch {
            (&[][..], std::slice::from_ref(&work))
        } else {
            (std::slice::from_ref(&work), &[][..])
        };
        let opts = LaunchOptions::new(*profile, writable, program, &[])
            .unwrap()
            .readable(readable)
            .unwrap()
            .grant_read(&[token.clone(), missing.clone()])
            .unwrap();
        let launch = Launch::seat(&opts, program, seatbelt::Stack::MULTI_USER).unwrap();
        let command = launch.command(program).unwrap();
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        let (params, tail) = args.split_at(args.iter().position(|a| *a == "-p").unwrap());
        let rules = tail[1];
        let keys = |path: &Path| -> Vec<&str> {
            params
                .iter()
                .filter_map(|a| a.split_once('='))
                .filter(|(_, value)| Path::new(value) == path)
                .map(|(key, _)| key)
                .collect()
        };
        let token_keys = keys(&token);
        assert_eq!(token_keys.len(), 1, "{profile:?}");
        let key = token_keys[0];
        assert!(rules.contains(&format!(r#"(allow file-read* (literal (param "{key}")))"#)));
        assert!(rules.contains(&format!(
            r#"(allow file-read-metadata (path-ancestors (param "{key}")))"#
        )));
        assert!(!rules.contains(&format!(r#"file-write* (literal (param "{key}"))"#)));
        assert!(!rules.contains(&format!(r#"(subpath (param "{key}"))"#)));
        assert!(keys(&login).is_empty(), "{profile:?}");
        assert!(keys(&sibling).is_empty(), "{profile:?}");
        assert!(keys(&missing).is_empty(), "{profile:?}");
    }

    // On a case-insensitive volume, a different-case spelling resolves to the volume's name.
    let alias = login.join("token.json");
    if alias.exists() {
        let opts = LaunchOptions::new(Profile::Seat, &[], program, &[])
            .unwrap()
            .grant_read(&[alias])
            .unwrap();
        assert_eq!(opts.grant_read[0].path, token);
    }
}

// Inspect the actual sandbox-exec arguments even in a confined builder step,
// where the kernel will not let the test apply a second profile.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_grants_only_the_login_file_and_keeps_review_checkouts_read_only() {
    for (program, name) in [
        ("seat-example", ".credentials.json"),
        ("seat-codex", "auth.json"),
        (
            "seat-agy",
            ".gemini/antigravity-cli/antigravity-oauth-token-unified",
        ),
        (
            "seat-agy",
            ".gemini/antigravity-cli/antigravity-oauth-token",
        ),
    ] {
        check_seatbelt(program, name, Profile::Reviewer, false);
        check_seatbelt(program, name, Profile::Reviewer, true);
        check_seatbelt(program, name, Profile::Implementor, true);
    }
    check_seatbelt("seat-example", ".credentials.json", Profile::Seat, false);
    check_seatbelt("seat-codex", "auth.json", Profile::Seat, false);
}

#[cfg(all(test, target_os = "macos"))]
fn check_seatbelt(adaptor: &str, name: &str, role: Profile, with_tree: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let task = root.join("task");
    let test = root.join("task-test");
    let sessions = root.join("sessions");
    let mine = sessions.join("mine");
    let other = sessions.join("other");
    for path in [&task, &test, &mine, &other] {
        std::fs::create_dir_all(path).unwrap();
    }
    let program = root.join(adaptor);
    std::fs::write(&program, []).unwrap();
    let credential = root.join(name);
    let link = mine.join(name);
    let sibling = other.join(name);
    for path in [&credential, &link, &sibling] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    let mut files = vec![credential.clone()];
    if name.ends_with("-unified") {
        files.push(root.join(format!("{name}-session")));
    }
    for file in &files {
        std::fs::write(file, "fixture").unwrap();
        std::os::unix::fs::symlink(file, mine.join(file.strip_prefix(&root).unwrap())).unwrap();
    }
    let reviewer = matches!(role, Profile::Reviewer);
    let grants = [if reviewer { test } else { task.clone() }, mine.clone()];
    let writable = if with_tree { &grants[..] } else { &grants[1..] };
    let flags = [
        "--json".into(),
        "run".into(),
        "--cwd".into(),
        task.clone().into_os_string(),
    ];
    let options =
        || LaunchOptions::with_home(role, writable, &program, &flags, Some(root.clone())).unwrap();
    let mut opts = options();
    let host = root.join("host.toml");
    std::fs::write(&host, []).unwrap();
    opts.host = Some(host.clone());
    // A swap after validation must not change the literal Seatbelt grant.
    std::fs::write(&sibling, "other").unwrap();
    std::fs::remove_file(&credential).unwrap();
    std::os::unix::fs::symlink(&sibling, &credential).unwrap();
    let launch = Launch::seat(&opts, &program, seatbelt::Stack::MULTI_USER).unwrap();
    let command = launch.command(&program).unwrap();
    let original_home = command
        .get_envs()
        .any(|(key, value)| key == "HOME" && value == Some(root.as_os_str()));
    assert_eq!(original_home, adaptor == "seat-agy");
    assert!(
        command
            .get_envs()
            .any(|(k, v)| k == hgl_ai_kit::settings::HOST_FILE_ENV && v == Some(host.as_os_str()))
    );
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    let (params, tail) = args.split_at(args.iter().position(|arg| *arg == "-p").unwrap());
    let profile = tail[1];
    let mut readable = Vec::new();
    let (pairs, remainder) = params.as_chunks::<2>();
    assert!(remainder.is_empty());
    for &[flag, assignment] in pairs {
        assert_eq!(flag, "-D");
        let (key, value) = assignment.split_once('=').unwrap();
        let path = Path::new(value);
        assert!(path != root && path != sessions && !path.starts_with(&other));
        if adaptor == "seat-agy" {
            assert!(path != root.join(".gemini") && path != root.join(".gemini/antigravity-cli"));
        }
        if files.iter().any(|file| path == file) {
            readable.push(path);
            assert!(profile.contains(&format!(r#"(allow file-read* (literal (param "{key}")))"#)));
            assert_eq!(profile.matches(&format!(r#"(param "{key}")"#)).count(), 2);
        } else if path == host || (path == task && reviewer) {
            readable.push(path);
            assert!(profile.contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#)));
        }
    }
    assert_eq!(readable.contains(&task.as_path()), reviewer);
    for path in files.iter().chain([&host]) {
        assert!(
            readable.contains(&path.as_path()),
            "missing read grant for {path:?}"
        );
    }
    let work = &writable[0];
    let state = if with_tree {
        mine
    } else {
        let tmp = params
            .iter()
            .find_map(|arg| arg.strip_prefix("TMP="))
            .unwrap();
        Path::new(tmp).join("home")
    };
    for (key, path) in [("WORK", work), ("CACHE", work), ("CLI_STATE", &state)] {
        let param = format!("{key}={}", path.display());
        assert!(params.contains(&param.as_str()));
    }

    std::fs::remove_file(&credential).unwrap();
    std::fs::write(&credential, "fixture").unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&sibling, link).unwrap();
    let mut opts = options();
    opts.host = Some(host);
    let launch = Launch::seat(&opts, &program, seatbelt::Stack::MULTI_USER).unwrap();
    let command = launch.command(&program).unwrap();
    for arg in command.get_args().filter_map(OsStr::to_str) {
        assert!(!arg.contains("LOGIN_FILE"));
        assert!(!arg.contains(credential.to_str().unwrap()));
        assert!(!arg.contains(other.to_str().unwrap()));
    }
}

// The flag's file is the one Seatbelt grants and HGL_AI_HOST_FILE names,
// so the adaptor and any command it runs read the same host file.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_grants_and_names_an_explicit_host_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mine = root.join("sessions/mine");
    let task = root.join("task");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&task).unwrap();
    let host = root.join("host.toml");
    std::fs::write(&host, []).unwrap();
    let inline = format!("--host-file={}", host.display());
    for adaptor in ["seat-agy", "seat-codex", "seat-claude"] {
        let program = root.join(adaptor);
        std::fs::write(&program, []).unwrap();
        for leading in [
            vec!["--host-file".to_owned(), host.display().to_string()],
            vec![inline.clone()],
            vec!["--host-file".to_owned(), "--binding".to_owned()],
        ] {
            let explicit = leading.len() == 1 || leading[1] != "--binding";
            let mut args: Vec<OsString> = leading.into_iter().map(OsString::from).collect();
            args.extend(["run".into(), "--cwd".into(), task.clone().into_os_string()]);
            let opts = LaunchOptions::with_home(
                Profile::Reviewer,
                std::slice::from_ref(&mine),
                &program,
                &args,
                Some(root.clone()),
            )
            .unwrap();
            assert!(opts.read.contains(&task), "{adaptor} {args:?}");
            if !explicit {
                // No file is named --binding, and the default is not the
                // adaptor's host file: no host grant at all.
                assert_eq!(opts.host, None, "{adaptor} {args:?}");
                continue;
            }
            assert_eq!(opts.host.as_ref(), Some(&host), "{adaptor} {args:?}");
            let launch = Launch::seat(&opts, &program, seatbelt::Stack::MULTI_USER).unwrap();
            let command = launch.command(&program).unwrap();
            assert!(
                command.get_envs().any(|(k, v)| {
                    k == hgl_ai_kit::settings::HOST_FILE_ENV && v == Some(host.as_os_str())
                }),
                "{adaptor} {args:?}"
            );
            let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
            let profile = args[args.iter().position(|a| *a == "-p").unwrap() + 1];
            let key = args
                .iter()
                .filter_map(|a| a.split_once('='))
                .find(|(_, value)| Path::new(value) == host)
                .map(|(key, _)| key)
                .unwrap_or_else(|| panic!("no host grant: {adaptor} {args:?}"));
            assert!(profile.contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#)));
        }
    }
}

// The generated grants, which a confined builder step cannot apply.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_reads_but_never_writes_a_readable_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let [src, clone, build, cache] = ["src", "clone", "src/build", "cache"].map(|d| root.join(d));
    for dir in [&build, &clone, &cache] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let program = Path::new("/bin/sh");
    for (profile, writable) in [
        (Profile::Build, vec![build]),
        (Profile::Build, vec![]),
        (Profile::Fetch, vec![cache.clone()]),
        (Profile::Fetch, vec![]),
    ] {
        let fetch = matches!(profile, Profile::Fetch);
        let opts = LaunchOptions::new(profile, &writable, program, &[])
            .unwrap()
            .readable(&[src.clone(), clone.clone()])
            .unwrap();
        let launch = Launch::seat(&opts, program, seatbelt::Stack::MULTI_USER).unwrap();
        let command = launch.command(program).unwrap();
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        let rules = args[args.iter().position(|a| *a == "-p").unwrap() + 1];
        let keys = |path: &Path| -> Vec<&str> {
            args.iter()
                .filter_map(|a| a.split_once('='))
                .filter(|(_, value)| Path::new(value) == path)
                .map(|(key, _)| key)
                .collect()
        };
        for path in [&src, &clone] {
            let keys = keys(path);
            assert_eq!(keys.len(), 1, "{path:?}");
            let key = keys[0];
            assert!(rules.contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#)));
            assert!(!rules.contains(&format!(r#"file-write* (subpath (param "{key}"))"#)));
            // A fetch has the network: no checkout's .git, at any depth.
            let git = seatbelt::git_entries(path).unwrap();
            let git = args
                .iter()
                .filter_map(|a| a.split_once('='))
                .find(|(_, value)| OsStr::new(value) == git)
                .map(|(key, _)| key);
            assert_eq!(git.is_some(), fetch, "{path:?}");
            if let Some(key) = git {
                assert!(rules.contains(&format!(r#"(string-append "^" (param "{key}") "(/|$)")"#)));
            }
        }
        if fetch {
            for path in &writable {
                let key = keys(path)[0];
                let rule = format!(r#"(allow file-read* file-write* (subpath (param "{key}")))"#);
                assert!(rules.contains(&rule));
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_reads_only_the_bin_of_each_protected_place() {
    use clap::ValueEnum;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let places = root.join("units");
    for unit in ["tree", "roles", ".new-cap", "open"] {
        for name in ["bin", "stage", "private"] {
            std::fs::create_dir_all(places.join(unit).join(name)).unwrap();
        }
    }
    for (path, mode) in [
        ("", 0o755),
        ("tree", 0o755),
        ("tree/bin", 0o755),
        ("roles", 0o755),
        ("roles/bin", 0o755),
        ("open", 0o777),
    ] {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(places.join(path), mode).unwrap();
    }
    std::os::unix::fs::symlink("tree", places.join("linked")).unwrap();
    let bins = ["roles/bin", "tree/bin"].map(|bin| places.join(bin));
    let program = Path::new("/bin/sh");
    for profile in Profile::value_variants() {
        for (named, usable) in [
            (Some(places.clone()), true),
            (Some(root.join("absent")), false),
            (None, false),
        ] {
            let mut opts = LaunchOptions::new(*profile, &[], program, &[]).unwrap();
            opts.unit_places = named;
            let launch = Launch::seat(&opts, program, seatbelt::Stack::MULTI_USER).unwrap();
            let command = launch.command(program).unwrap();
            let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
            let rules = args[args.iter().position(|a| *a == "-p").unwrap() + 1];
            let mut granted = Vec::new();
            for (key, value) in args.iter().filter_map(|a| a.split_once('=')) {
                if !Path::new(value).starts_with(&places) {
                    continue;
                }
                let read = format!(r#"(allow file-read* (subpath (param "{key}")))"#);
                assert!(rules.contains(&read), "{profile:?} {value}");
                // The other use is the metadata of the directories above it.
                let uses = rules.matches(&format!(r#"(param "{key}")"#)).count();
                assert_eq!(uses, 2, "{profile:?} {value}");
                granted.push(PathBuf::from(value));
            }
            granted.sort();
            let starts = usable && !matches!(profile, Profile::Fetch | Profile::Source);
            let want = if starts { &bins[..] } else { &[] };
            assert_eq!(granted, want, "{profile:?}");
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn a_parent_changed_after_the_check_never_reaches_the_profile() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let program = Path::new("/bin/sh");
    for profile in [Profile::Build, Profile::Fetch] {
        for tree in ["checked/tree", "other/tree"] {
            std::fs::create_dir_all(root.join(tree)).unwrap();
        }
        let first = [root.join("checked/tree")];
        let (writable, readable) = match profile {
            Profile::Fetch => (&[][..], &first[..]),
            _ => (&first[..], &[][..]),
        };
        let opts = LaunchOptions::new(profile, writable, program, &[])
            .unwrap()
            .readable(readable)
            .unwrap();
        std::fs::rename(root.join("checked"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(root.join("other"), root.join("checked")).unwrap();
        let error = Launch::seat(&opts, program, seatbelt::Stack::MULTI_USER)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "redirected grant directory");
        std::fs::remove_file(root.join("checked")).unwrap();
        std::fs::remove_dir_all(root.join("moved")).unwrap();
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn every_profile_takes_the_single_user_rules_after_its_grants() {
    use clap::ValueEnum;
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().canonicalize().unwrap();
    let program = Path::new("/bin/sh");
    let single = seatbelt::Stack {
        mode: seatbelt::Mode::SingleUser,
        seat_port: 4711,
    };
    for profile in Profile::value_variants() {
        let opts = LaunchOptions::new(*profile, std::slice::from_ref(&tree), program, &[]).unwrap();
        let rules = |stack| {
            let launch = Launch::seat(&opts, program, stack).unwrap();
            let command = launch.command(program).unwrap();
            let args: Vec<_> = command
                .get_args()
                .map(|a| a.to_str().unwrap().to_owned())
                .collect();
            let at = args.iter().position(|a| a == "-p").unwrap();
            (args[at + 1].clone(), args[..at].to_vec())
        };
        let seat = opts.role == Role::Seat;
        let (text, params) = rules(single);
        for rule in [
            r#"(deny process-exec* (literal "/bin/launchctl"))"#,
            "(deny process-info-pidinfo)",
            "(deny user-preference-read)",
        ] {
            assert!(text.rfind(rule).unwrap() > text.rfind("(allow process-info*").unwrap());
        }
        let loopback = r#"(deny network-outbound (remote tcp "localhost:*"))"#;
        assert_eq!(text.contains(loopback), seat);
        assert_eq!(params.contains(&"HUB_PORT=4711".to_owned()), seat);
        let (text, _) = rules(seatbelt::Stack::MULTI_USER);
        assert!(!text.contains("/bin/launchctl") && !text.contains(loopback));
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn private_scratch_is_outside_work_and_builder_loopback_is_local() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().canonicalize().unwrap();
    let program = Path::new("/bin/sh");
    for profile in [
        Profile::Seat,
        Profile::Fetch,
        Profile::Build,
        Profile::Test,
        Profile::Source,
    ] {
        let dirs: &[PathBuf] = if matches!(profile, Profile::Seat) {
            &[]
        } else {
            std::slice::from_ref(&checkout)
        };
        let fetch = matches!(profile, Profile::Fetch);
        let (writable, readable) = if fetch {
            (&[][..], dirs)
        } else {
            (dirs, &[][..])
        };
        let opts = LaunchOptions::new(profile, writable, program, &[])
            .unwrap()
            .readable(readable)
            .unwrap();
        let launch = Launch::seat(&opts, program, seatbelt::Stack::MULTI_USER).unwrap();
        let command = launch.command(program).unwrap();
        let mut args = command.get_args().map(|arg| arg.to_str().unwrap());
        let mut params = std::collections::HashMap::new();
        while args.next() == Some("-D") {
            let (key, value) = args.next().unwrap().split_once('=').unwrap();
            params.insert(key, value);
        }
        let rules = args.next().unwrap();
        let work = Path::new(params["WORK"]);
        let tmp = Path::new(params["TMP"]);
        assert!(tmp.starts_with(launch._control.path().canonicalize().unwrap()));
        assert!(!tmp.starts_with(work));
        assert!(tmp.join("home").is_dir());
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "HOME" && value == Some(tmp.join("home").as_os_str()))
        );
        match opts.role {
            Role::Seat => assert!(
                params
                    .iter()
                    .any(|(key, value)| key.starts_with("DENY") && Path::new(value) == work)
            ),
            Role::Fetch => {
                assert_eq!(work, checkout);
                assert!(tmp.starts_with(params["CACHE"]));
                assert!(!Path::new(params["CACHE"]).starts_with(work));
                assert!(rules.contains(r#"(param "WORK_GIT_RE")"#));
            }
            Role::BuilderStep => {
                assert!(rules.contains(r#"(allow network-bind (local ip "localhost:*"))"#));
                assert!(rules.contains(r#"(allow network-outbound (remote ip "localhost:*"))"#));
                assert_eq!(params["PROXY_PORT"], "3128");
            }
            Role::Source => {
                assert_eq!(work, checkout);
                assert!(rules.contains("(deny network*)"));
                assert!(!rules.contains("(allow network"));
            }
        }
    }
}
