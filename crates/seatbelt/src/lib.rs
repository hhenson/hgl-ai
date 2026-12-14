//! Assemble the #404 Seatbelt fragments in memory. Profile text never comes
//! from the checkout. All variable paths are sandbox-exec parameters.
#[allow(unused_imports)]
#[macro_use]
extern crate hgl_ai_output;

pub mod at;
pub mod deps;
pub mod fetch_env;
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    MultiUser,
    SingleUser,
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
    pub fn seat(hub: &hgl_ai_config::Hub) -> io::Result<Self> {
        let addr = hub
            .url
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
        }
    }
}

pub fn service_home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("service HOME is missing"))
}

/// The builder account's step cache, writable by every confined step (the profile's
/// `CACHE`): the steps' `CARGO_HOME` (`cargo`), whose downloaded dependency data are
/// links into [`fetch_cache`].
pub fn builder_cache(home: &Path) -> PathBuf {
    hgl_ai_config::AccountPaths::current()
        .cache_dir(home)
        .join("seatbelt-builder")
}

/// The builder account's dependency fetch cache (hgl-ai#555, #559 invariants A1): the
/// root is the supervisor's; see [`FetchLayout`]. Never inside [`builder_cache`].
pub fn fetch_cache(home: &Path) -> PathBuf {
    hgl_ai_config::AccountPaths::current()
        .cache_dir(home)
        .join("seatbelt-fetch")
}

/// The roots a builder step's profile is composed on: the step cache (the profile's
/// `CACHE`, the steps' Cargo home), the fetch cache whose downloads it reads, and the
/// rustup home it reads its toolchains from.
#[derive(Debug, Clone)]
pub struct StepRoots {
    pub cache: PathBuf,
    pub fetch: PathBuf,
    pub rustup_home: Option<PathBuf>,
}

/// The fetch cache's layout (hgl-ai#559 invariants A1, A5). Fetch-writable: `cargo/`,
/// `npm/`, and one run's `runs/<random>/`. The supervisor's: the root, `runs/` itself,
/// `control/` (the npm global configuration, empty and read only to the fetch) and
/// `sources/` (recipe source archives, extracted; no fetch child can write it,
/// hgl-ai#636).
#[derive(Debug, Clone)]
pub struct FetchLayout {
    pub root: PathBuf,
    pub cargo: PathBuf,
    pub npm: PathBuf,
    pub runs: PathBuf,
    pub npm_globalconfig: PathBuf,
    pub sources: PathBuf,
}

/// Create (or open) the fetch cache under `home` through handles: each directory made
/// with `mkdirat` and opened `O_NOFOLLOW|O_DIRECTORY` from the root's handle, so no
/// planted link redirects the supervisor (A3's one exception). An entry that is not a
/// real directory is an error: only the supervisor can write the root.
pub fn fetch_layout(home: &Path) -> io::Result<FetchLayout> {
    fetch_layout_at(&fetch_cache(home))
}

/// [`fetch_layout`] at `root`: a builder lane's own fetch cache, `fetch.<n>`, which it
/// replaces at a takeover (docs/build.md BUILD-19).
pub fn fetch_layout_at(root: &Path) -> io::Result<FetchLayout> {
    use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
    use rustix::io::Errno;
    let root = root.to_path_buf();
    let parent = root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("the fetch cache has no parent"))?;
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("the fetch cache has no name"))?;
    fs::create_dir_all(parent)?;
    let dir = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let made = |at: &dyn std::os::fd::AsFd, name: &str| -> io::Result<std::os::fd::OwnedFd> {
        match mkdirat(at, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(openat(at, name, dir, Mode::empty())?)
    };
    let parent_fd = openat(CWD, parent, dir, Mode::empty())?;
    let root_fd = made(&parent_fd, name)?;
    for name in ["cargo", "npm", "runs", "sources"] {
        made(&root_fd, name)?;
    }
    let control = made(&root_fd, "control")?;
    // Empty, and stays so: npm reads it as its global configuration.
    let file = openat(
        &control,
        "npm-globalconfig",
        OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    rustix::fs::ftruncate(&file, 0)?;
    Ok(FetchLayout {
        cargo: root.join("cargo"),
        npm: root.join("npm"),
        runs: root.join("runs"),
        npm_globalconfig: root.join("control/npm-globalconfig"),
        sources: root.join("sources"),
        root,
    })
}

/// A fresh run directory `runs/<random>/` (mode 0700). `runs/` is the supervisor's
/// alone, so the path is safe to use until the first fetch of that run starts.
pub fn new_run_dir(layout: &FetchLayout) -> io::Result<PathBuf> {
    Ok(tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&layout.runs)?
        .keep())
}

/// Remove a run directory as a whole, through `runs/`'s handle: no path inside it is
/// resolved and no link followed (hgl-ai#559 A3).
pub fn remove_run_dir(layout: &FetchLayout, run_dir: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    let name = run_dir
        .strip_prefix(&layout.runs)
        .ok()
        .and_then(|r| r.to_str())
        .filter(|n| !n.is_empty() && !n.contains('/'))
        .ok_or_else(|| io::Error::other("not a run directory"))?;
    let runs = openat(
        CWD,
        &layout.runs,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let name = std::ffi::CString::new(name).map_err(io::Error::other)?;
    Ok(remove_at(&runs, &name)?)
}

/// Directory levels [`remove_at`] holds open at once.
pub const REMOVE_OPEN: usize = 32;

/// A failed confined removal, with its path relative to the requested root and owner.
#[derive(Debug)]
pub struct RemoveError {
    pub errno: rustix::io::Errno,
    pub path: PathBuf,
    pub uid: u32,
    /// The denial was in the requested root's parent, not at `path` inside the root.
    pub parent: bool,
}

impl RemoveError {
    fn at(errno: rustix::io::Errno, path: PathBuf, uid: u32) -> Self {
        Self {
            errno,
            path,
            uid,
            parent: false,
        }
    }

    fn in_dir(errno: rustix::io::Errno, path: PathBuf, dir: &impl std::os::fd::AsFd) -> Self {
        let uid = rustix::fs::fstat(dir)
            .map(|st| st.st_uid)
            .unwrap_or(u32::MAX);
        Self::at(errno, path, uid)
    }

    fn in_parent(errno: rustix::io::Errno, dir: &impl std::os::fd::AsFd) -> Self {
        let mut error = Self::in_dir(errno, PathBuf::new(), dir);
        error.parent = true;
        error
    }
}

impl std::fmt::Display for RemoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (uid {})", self.errno, self.uid)
    }
}

impl std::error::Error for RemoveError {}

/// Remove `name` in `dir` and everything below it, through directory handles only:
/// no path is resolved, no link followed, so nothing outside `dir` is reached. Any
/// depth is removed (hgl-ai#863): a directory [`REMOVE_OPEN`] levels down is moved up
/// into `name` and removed on a later pass, so the handles held stay bounded. A
/// directory its owner cannot list, enter or change gets those rights first
/// (hgl-ai#863 review 5914): the remover owns what it removes. One that cannot be
/// opened at all (mode 0000) is changed only where the change binds to its inode
/// (Linux); elsewhere its removal fails with `EACCES`.
pub fn remove_at(dir: &impl std::os::fd::AsFd, name: &std::ffi::CStr) -> rustix::io::Result<()> {
    remove_at_detailed(dir, name).map_err(|e| e.errno)
}

/// [`remove_at`], retaining the exact confined path and owner that denied removal.
pub fn remove_at_detailed(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
) -> Result<(), RemoveError> {
    use rustix::fs::{AtFlags, FileType, statat, unlinkat};
    let path = PathBuf::new();
    let st =
        statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| RemoveError::in_parent(e, dir))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(dir, name, AtFlags::empty()).map_err(|e| RemoveError::in_parent(e, dir));
    }
    let top =
        open_owned(dir, name, &st).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))?;
    let mut moved = 0usize;
    loop {
        let names = dir_names(&top).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))?;
        if names.is_empty() {
            break;
        }
        for n in names {
            clear(&top, &top, &n, 1, &mut moved, &path)?;
        }
    }
    unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(|e| RemoveError::in_parent(e, dir))
}

fn open_subdir(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        dir,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// The mode `mode` with its owner able to list, enter and change the directory.
fn owner_rwx(mode: rustix::fs::RawMode) -> rustix::fs::Mode {
    rustix::fs::Mode::from_raw_mode(mode & 0o7777) | rustix::fs::Mode::RWXU
}

/// Open directory `name` in `dir` (`st` from a no-follow stat) with its owner able to
/// list, enter and change it, as removing its entries needs. Rights are only added,
/// and only to that directory (hgl-ai#863 review 5945): through the open handle, or,
/// when it cannot be opened, through [`grant_unopenable`].
fn open_owned(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    st: &rustix::fs::Stat,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{fchmod, fstat};
    let fd = match open_subdir(dir, name) {
        Err(rustix::io::Errno::ACCESS) => {
            grant_unopenable(dir, name, st)?;
            let fd = open_subdir(dir, name)?;
            if !same_inode(&fstat(&fd)?, st) {
                return Err(rustix::io::Errno::ACCESS);
            }
            fd
        }
        r => r?,
    };
    let now = fstat(&fd)?;
    if now.st_mode & 0o700 != 0o700 {
        fchmod(&fd, owner_rwx(now.st_mode))?;
    }
    Ok(fd)
}

fn same_inode(a: &rustix::fs::Stat, b: &rustix::fs::Stat) -> bool {
    (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
}

/// Give its owner rights on directory `name` in `dir`, which cannot be opened, only if
/// it is still the directory `st` describes. Linux binds the change to that inode
/// through an `O_PATH` handle (no link followed, no rights needed to open it). Where
/// no such handle exists the removal fails closed.
#[cfg(target_os = "linux")]
fn grant_unopenable(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    st: &rustix::fs::Stat,
) -> rustix::io::Result<()> {
    use rustix::fs::{Mode, OFlags, chmod, fstat, openat};
    use std::os::fd::AsRawFd as _;
    let path = openat(
        dir,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if !same_inode(&fstat(&path)?, st) {
        return Err(rustix::io::Errno::ACCESS);
    }
    // The handle's magic link names exactly the inode it holds.
    chmod(
        format!("/proc/self/fd/{}", path.as_raw_fd()).as_str(),
        owner_rwx(st.st_mode),
    )
}

#[cfg(not(target_os = "linux"))]
fn grant_unopenable(
    _dir: &impl std::os::fd::AsFd,
    _name: &std::ffi::CStr,
    _st: &rustix::fs::Stat,
) -> rustix::io::Result<()> {
    Err(rustix::io::Errno::ACCESS)
}

fn dir_names(dir: &impl std::os::fd::AsFd) -> rustix::io::Result<Vec<std::ffi::CString>> {
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let n = entry.file_name();
        if n != c"." && n != c".." {
            names.push(n.to_owned());
        }
    }
    Ok(names)
}

/// Remove `name` in `dir`, `depth` levels below `top`. A directory at
/// [`REMOVE_OPEN`] levels is moved into `top` instead, for the next pass.
fn clear(
    top: &std::os::fd::OwnedFd,
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    depth: usize,
    moved: &mut usize,
    parent: &Path,
) -> Result<(), RemoveError> {
    use rustix::fs::{AtFlags, FileType, renameat, statat, unlinkat};
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt as _;
    let path = parent.join(OsStr::from_bytes(name.to_bytes()));
    let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| RemoveError::in_dir(e, parent.to_path_buf(), dir))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(dir, name, AtFlags::empty())
            .map_err(|e| RemoveError::in_dir(e, parent.to_path_buf(), dir));
    }
    // Moving a directory to another parent can need write access to it, too.
    let sub =
        open_owned(dir, name, &st).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))?;
    if depth >= REMOVE_OPEN {
        drop(sub);
        loop {
            *moved += 1;
            let to = std::ffi::CString::new(format!(".hgl-ai-removing-{moved}"))
                .expect("no NUL in a generated name");
            match renameat(dir, name, top, &to) {
                // The name is an entry still to be removed: take the next.
                Err(Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR) => continue,
                Err(e) => {
                    return Err(rename_error(e, parent, dir, &path, &st, top));
                }
                Ok(()) => return Ok(()),
            }
        }
    }
    for n in dir_names(&sub).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))? {
        clear(top, &sub, &n, depth + 1, moved, &path)?;
    }
    unlinkat(dir, name, AtFlags::REMOVEDIR)
        .map_err(|e| RemoveError::in_dir(e, parent.to_path_buf(), dir))
}

fn rename_error(
    errno: rustix::io::Errno,
    parent: &Path,
    dir: &impl std::os::fd::AsFd,
    path: &Path,
    child: &rustix::fs::Stat,
    top: &std::os::fd::OwnedFd,
) -> RemoveError {
    let euid = unsafe { libc::geteuid() };
    let dir_uid = rustix::fs::fstat(dir)
        .map(|st| st.st_uid)
        .unwrap_or(u32::MAX);
    if dir_uid != euid {
        return RemoveError::at(errno, parent.to_path_buf(), dir_uid);
    }
    if child.st_uid != euid {
        return RemoveError::at(errno, path.to_path_buf(), child.st_uid);
    }
    let top_uid = rustix::fs::fstat(top)
        .map(|st| st.st_uid)
        .unwrap_or(u32::MAX);
    if top_uid != euid {
        return RemoveError::at(errno, PathBuf::new(), top_uid);
    }
    RemoveError::at(errno, parent.to_path_buf(), dir_uid)
}

/// A build step's view of the fetch cache (hgl-ai#559 A6): `cargo/`, `npm/` and
/// `sources/` read only, nothing else of it (not `runs/`, which hold other builds'
/// staged checkouts).
/// The builder-step probe composes the same grants.
pub fn grant_fetch_downloads(launch: &mut Launch, layout: &FetchLayout) -> io::Result<()> {
    launch.grant(&layout.cargo, false)?;
    launch.grant(&layout.npm, false)?;
    launch.grant(&layout.sources, false)?;
    Ok(())
}

/// The production fetch profile (hgl-ai#559 invariants B) for one run: the checkout
/// read only (not its `.git`), `run_dir` (a fresh `runs/<random>/`, which holds this
/// launch's scratch) and the fetch cache's `cargo/` and `npm/` read and write, the npm
/// global configuration and the toolchain roots read only. The fetch probe uses this
/// same composition. `rustup_home` is the one the fetch was planned with
/// ([`fetch_env::Rust`]), granted as is (hgl-ai#617). Call [`Launch::keep_scratch`]
/// when done.
pub fn fetch_launch(
    home: &Path,
    checkout: &Path,
    layout: &FetchLayout,
    run_dir: &Path,
    rustup_home: Option<&Path>,
) -> io::Result<Launch> {
    let launch = Launch::new(
        Role::Fetch,
        Network::Fetch,
        Mode::MultiUser,
        checkout,
        run_dir,
        run_dir,
        None,
    )?;
    compose_fetch(launch, home, layout, rustup_home)
}

/// The fetch profile for a recipe source's children (hgl-ai#636): the download, with
/// `network` (HTTPS and DNS), and the listing and extraction, with none
/// ([`Network::None`]). The run directory is the work root and the only writable
/// root: no child gets the checkout, `cargo/`, `npm/` or `sources/` (only the
/// supervisor writes it). Call [`Launch::keep_scratch`] when done.
pub fn source_launch(run_dir: &Path, network: bool) -> io::Result<Launch> {
    Launch::new(
        Role::Fetch,
        source_network(network),
        Mode::MultiUser,
        run_dir,
        run_dir,
        run_dir,
        None,
    )
}

/// An SDK installer compiles under the source profile. Only first creation
/// of its dependency prefix needs HTTPS and DNS.
pub fn sdk_launch(stage: &Path, create: bool) -> io::Result<Launch> {
    let mut launch = source_launch(stage, create)?;
    launch.sdk_tools(
        &service_home()?,
        &darwin_dir("DARWIN_USER_TEMP_DIR")?,
        create,
    )?;
    Ok(launch)
}

fn source_network(network: bool) -> Network {
    if network {
        Network::Fetch
    } else {
        Network::None
    }
}

/// [`fetch_launch`]'s grants on a fetch-role `launch`.
fn compose_fetch(
    mut launch: Launch,
    home: &Path,
    layout: &FetchLayout,
    rustup_home: Option<&Path>,
) -> io::Result<Launch> {
    launch.toolchain_with(home, rustup_home)?;
    launch.grant(&layout.cargo, true)?;
    launch.grant(&layout.npm, true)?;
    launch.grant(&layout.npm_globalconfig, false)?;
    Ok(launch)
}

/// Root at the login window is never an interactive console login.
fn console_owner() -> io::Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    let console = fs::metadata("/dev/console")?.uid();
    // SAFETY: geteuid takes no arguments and cannot fail.
    classify_console_user(unsafe { libc::geteuid() }, console)
}

fn classify_console_user(effective_uid: u32, console_uid: u32) -> io::Result<Option<u32>> {
    if effective_uid == 0 {
        return Err(io::Error::other(
            "macOS build and seat roles cannot run as root",
        ));
    }
    Ok((effective_uid == console_uid).then_some(effective_uid))
}

/// A configured service account remains a service account even if someone
/// logs it in at the console. A developer machine may have neither daemon.
pub fn is_console_developer<'a>(namespaces: impl IntoIterator<Item = &'a str>) -> io::Result<bool> {
    let Some(uid) = console_owner()? else {
        return Ok(false);
    };
    let daemons = Path::new("/Library").join("LaunchDaemons");
    for namespace in namespaces {
        let eligible = eligible_console_user(Some(uid), |role| {
            let plist = daemons.join(format!("{namespace}.{role}.plist"));
            match fs::symlink_metadata(&plist) {
                Ok(_) => daemon_uid(&plist),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        })?;
        if !eligible {
            return Ok(false);
        }
    }
    Ok(true)
}

fn daemon_uid(plist: &Path) -> io::Result<Option<u32>> {
    let account = Command::new("/usr/bin/plutil")
        .args(["-extract", "UserName", "raw", "-o", "-"])
        .arg(plist)
        .output()?;
    let name = std::str::from_utf8(&account.stdout).unwrap_or("").trim();
    if !account.status.success() || name.is_empty() || name.starts_with('-') {
        return Err(io::Error::other("cannot determine macOS daemon account"));
    }
    let id = Command::new("/usr/bin/id").args(["-u", name]).output()?;
    if id.status.success()
        && let Some(uid) = std::str::from_utf8(&id.stdout)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    {
        return Ok(Some(uid));
    }
    Err(io::Error::other("cannot determine macOS daemon UID"))
}

fn eligible_console_user(
    console_owner: Option<u32>,
    mut role_uid: impl FnMut(&str) -> io::Result<Option<u32>>,
) -> io::Result<bool> {
    let Some(uid) = console_owner else {
        return Ok(false);
    };
    for role in ["bridge", "builder", "builder-next"] {
        if role_uid(role)? == Some(uid) {
            return Ok(false);
        }
    }
    Ok(true)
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

fn darwin_dir(key: &str) -> io::Result<PathBuf> {
    let out = Command::new("/usr/bin/getconf").arg(key).output()?;
    let path = std::str::from_utf8(&out.stdout)
        .ok()
        .map(str::trim_end)
        .map(Path::new);
    path.filter(|p| out.status.success() && p.is_absolute() && p.is_dir())
        .ok_or_else(|| io::Error::other("getconf did not return a Darwin directory"))?
        .canonicalize()
}

/// Resolve the supervisor's parent, but never follow a writable grant itself
/// to a different tree between launches.
fn writable_root(path: &Path) -> io::Result<PathBuf> {
    let invalid = || io::Error::other("expected a real Seatbelt grant directory");
    let parent = path.parent().ok_or_else(invalid)?.canonicalize()?;
    let pinned = parent.join(path.file_name().ok_or_else(invalid)?);
    if !fs::symlink_metadata(&pinned)?.is_dir() {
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
    pub fn new(
        role: Role,
        network: Network,
        mode: Mode,
        work: &Path,
        cache: &Path,
        scratch_parent: &Path,
        cli_state: Option<&Path>,
    ) -> io::Result<Self> {
        if mode == Mode::MultiUser && console_owner()?.is_some() {
            return Err(io::Error::other(
                "multi-user Seatbelt requires a dedicated service account",
            ));
        }
        Self::prepare(
            role,
            network,
            mode,
            work,
            cache,
            scratch_parent,
            cli_state,
            &darwin_dir("DARWIN_USER_TEMP_DIR")?,
            &darwin_dir("DARWIN_USER_CACHE_DIR")?,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(
        role: Role,
        network: Network,
        mode: Mode,
        work: &Path,
        cache: &Path,
        scratch_parent: &Path,
        cli_state: Option<&Path>,
        darwin_tmp: &Path,
        darwin_cache: &Path,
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
                // The fetch composes its own base, not common.sb (invariants B).
                if role == Role::Fetch {
                    part!("fetch-base")
                } else {
                    part!("common")
                },
                match role {
                    Role::Seat => part!("role-seat"),
                    Role::BuilderStep => part!("role-builder-step"),
                    Role::Fetch => part!("role-fetch"),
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
        let real_tmp = darwin_tmp.canonicalize()?;
        // The fetch writes nothing outside the fetch cache and this run's scratch: not
        // the account's shared Darwin temporary and cache directories either.
        let os_dirs = mode == Mode::MultiUser && role != Role::Fetch;
        for (key, path) in [
            ("WORK", work.clone()),
            ("CACHE", cache),
            ("TMP", tmp.clone()),
            (
                "DARWIN_TMP",
                if os_dirs {
                    real_tmp.clone()
                } else {
                    tmp.clone()
                },
            ),
            (
                "DARWIN_CACHE",
                if os_dirs {
                    darwin_cache.canonicalize()?
                } else {
                    tmp.clone()
                },
            ),
            ("CLI_STATE", state),
            ("HUB_CONFIG", home.clone()),
        ] {
            launch.params.push((key.into(), path.into_os_string()));
        }
        if mode == Mode::SingleUser {
            launch.clang_temp(&real_tmp)?;
        }
        if role == Role::Fetch {
            // The checkout's .git entries, at any depth: never read by a fetch.
            let utf8 = work
                .to_str()
                .ok_or_else(|| io::Error::other("non-UTF8 checkout path"))?;
            launch.params.push((
                "WORK_GIT_RE".into(),
                format!("{}/(.*/)?\\.git", escape_ere(utf8)).into(),
            ));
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

    fn clang_temp(&mut self, real_tmp: &Path) -> io::Result<()> {
        let utf8 = real_tmp
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 Darwin temp path"))?;
        self.params.push(("USER_DARWIN_TMP".into(), utf8.into()));
        self.params
            .push(("USER_DARWIN_TMP_RE".into(), escape_ere(utf8).into()));
        self.profile.push_str(part!("clang-temp"));
        Ok(())
    }

    fn sdk_tools(&mut self, home: &Path, real_tmp: &Path, create: bool) -> io::Result<()> {
        // PR steps can write the account's Darwin temp tree. Even later
        // grants must leave the installer only xcrun's directory metadata.
        self.params.push(("SDK_DARWIN_TMP".into(), real_tmp.into()));
        self.final_rules.push_str(part!("sdk-compiler"));
        let mamba = home.join(".local/bin/micromamba");
        if create && mamba.is_file() {
            self.grant_program(&mamba)?;
        }
        Ok(())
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
        self.deny_tree(&hgl_ai_config::work_locks::ensure(work_root)?)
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

    pub fn set_env(&mut self, key: &str, val: impl AsRef<OsStr>) {
        self.env.push((key.into(), val.as_ref().to_owned()));
    }

    /// A read-only grant of `path` as given, already canonical: an absolute path with no
    /// `.` or `..`. The sandbox matches resolved paths, so a link put in it later
    /// grants nothing.
    fn grant_resolved(&mut self, path: &Path) -> io::Result<()> {
        self.resolved_root(path, "file-read*")
    }

    /// The supervisor resolved this step's scratch parent and created the
    /// directory before dispatch. Never re-resolve it through a later symlink.
    pub fn grant_prepared_scratch(&mut self, path: &Path) -> io::Result<()> {
        self.resolved_root(path, "file-read* file-write*")
    }

    fn resolved_root(&mut self, path: &Path, ops: &str) -> io::Result<()> {
        use std::path::Component;
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return Err(io::Error::other("a resolved grant must be canonical"));
        }
        self.push_root(path, ops);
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

    /// The profile and environment of every builder step before its workspace
    /// grants: the builder's run_step and the startup probe's node canary.
    /// `log` is the step's stdout and stderr.
    pub fn builder_step(
        work: &Path,
        scratch: &Path,
        home: &Path,
        log: &Path,
        proxy_port: u16,
    ) -> io::Result<Self> {
        let roots = StepRoots {
            cache: builder_cache(home),
            fetch: fetch_cache(home),
            rustup_home: fetch_env::rustup_home(home),
        };
        Self::builder_step_in(work, scratch, home, log, &roots, proxy_port, false)
    }

    /// [`Launch::builder_step`] on a builder lane's own roots (docs/build.md BUILD-19):
    /// its step cache, fetch cache and rustup home, each of which it replaces at a
    /// takeover. An opt-in debugger can access only processes in the same sandbox.
    pub fn builder_step_in(
        work: &Path,
        scratch: &Path,
        home: &Path,
        log: &Path,
        roots: &StepRoots,
        proxy_port: u16,
        macos_debug: bool,
    ) -> io::Result<Self> {
        fs::create_dir_all(&roots.cache)?;
        Self::new(
            Role::BuilderStep,
            Network::Local(proxy_port),
            Mode::MultiUser,
            work,
            &roots.cache,
            scratch,
            None,
        )?
        .builder_step_base(home, roots, log, macos_debug)
    }

    fn builder_step_base(
        mut self,
        home: &Path,
        roots: &StepRoots,
        log: &Path,
        macos_debug: bool,
    ) -> io::Result<Self> {
        if macos_debug {
            // Follow deny-last's blanket task-port denial with the scoped exception.
            self.final_rules
                .push_str("\n(allow mach-priv-task-port (target same-sandbox))\n");
        }
        let cache = roots.cache.as_path();
        self.toolchain_with(home, roots.rustup_home.as_deref())?;
        // The fetch's downloads, read-only (hgl-ai#559 A6): `cargo/` and `npm/` only, not
        // the fetch cache's root (its `runs/` hold other builds' staged checkouts). The
        // steps' Cargo home links to them, and npm reads them as its cache.
        let fetched = fetch_layout_at(&roots.fetch)?;
        grant_fetch_downloads(&mut self, &fetched)?;
        self.stdio_file(log)?;
        self.set_env("CARGO_HOME", cache.join("cargo"));
        self.set_env("npm_config_cache", &fetched.npm);
        let npm_logs = cache.join("npm-logs");
        fs::create_dir_all(&npm_logs)?;
        self.set_env("npm_config_logs_dir", npm_logs);
        self.set_env("npm_config_update_notifier", "false");
        Ok(self)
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
        self.toolchain_with(home, fetch_env::rustup_home(home).as_deref())
    }

    /// [`Launch::toolchain`] with the rustup home already resolved, canonical
    /// ([`fetch_env::rustup_home`]): granted as that literal path, not resolved again,
    /// so a link moved since grants nothing new (hgl-ai#617). A fetch passes the home it
    /// planned with, the one its children's `RUSTUP_HOME` names.
    pub fn toolchain_with(&mut self, home: &Path, rustup_home: Option<&Path>) -> io::Result<()> {
        self.grant(&std::env::current_exe()?, false)?;
        if let Some(rustup) = rustup_home {
            self.grant_resolved(rustup)?;
            self.set_env("RUSTUP_HOME", rustup);
        }
        let cargo = hgl_ai_config::AccountPaths::current().cargo_home(home);
        for path in [
            cargo.join("bin"),
            home.join(".local/bin"),
            home.join(".local/share/claude/versions"),
        ] {
            if path.is_dir() {
                self.grant(&path, false)?;
            }
        }
        Ok(())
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
            },
            mode,
            root,
            root,
            root,
            None,
            root,
            root,
        )
        .unwrap()
    }

    #[test]
    fn only_a_non_root_console_owner_is_a_login_user() {
        assert_eq!(classify_console_user(501, 501).unwrap(), Some(501));
        assert_eq!(classify_console_user(502, 501).unwrap(), None);
        assert_eq!(classify_console_user(502, 0).unwrap(), None);
        assert!(classify_console_user(0, 0).is_err());
        assert!(classify_console_user(0, 501).is_err());
    }

    #[test]
    fn console_login_does_not_exempt_either_registered_service_account() {
        let roles = |role: &str| Ok(Some(if role == "bridge" { 502 } else { 503 }));
        for uid in [502, 503] {
            assert!(!eligible_console_user(Some(uid), roles).unwrap());
        }
        assert!(eligible_console_user(Some(501), roles).unwrap());
        assert!(eligible_console_user(Some(501), |_| Ok(None)).unwrap());
        assert!(!eligible_console_user(None, |_| panic!("not the console user")).unwrap());
        assert!(
            eligible_console_user(Some(501), |_| Err(io::Error::other("unreadable role"))).is_err()
        );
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

    /// hgl-ai#617: the fetch grants the rustup home it was planned with, as that path,
    /// and names it in `RUSTUP_HOME`; it does not resolve `~/.rustup` again, which
    /// may have been moved to another tree since.
    #[test]
    fn the_fetch_grants_the_planned_rustup_home() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let home = root.join("home");
        let (planned, moved) = (root.join("planned"), root.join("moved"));
        for dir in [&home, &planned, &moved] {
            fs::create_dir_all(dir).unwrap();
        }
        symlink(&moved, home.join(".rustup")).unwrap();
        assert_ne!(
            fetch_env::rustup_home(&home).as_deref(),
            Some(planned.as_path())
        );
        let layout = fetch_layout(&home).unwrap();
        let run = fixture(&root, Role::Fetch, Mode::MultiUser);
        let run = compose_fetch(run, &home, &layout, Some(&planned)).unwrap();
        let roots: Vec<_> = run
            .params
            .iter()
            .filter(|(k, _)| k.starts_with("ROOT"))
            .map(|(_, v)| PathBuf::from(v))
            .collect();
        assert!(roots.contains(&planned), "{roots:?}");
        assert!(!roots.iter().any(|r| r.starts_with(&moved)), "{roots:?}");
        let env: Vec<_> = run.env.iter().filter(|(k, _)| k == "RUSTUP_HOME").collect();
        assert_eq!(
            env,
            [&("RUSTUP_HOME".into(), planned.clone().into_os_string())]
        );
        // No planned home: none granted, none named.
        let run = fixture(&root, Role::Fetch, Mode::MultiUser);
        let run = compose_fetch(run, &home, &layout, None).unwrap();
        assert!(!run.env.iter().any(|(k, _)| k == "RUSTUP_HOME"));
        assert!(!run.params.iter().any(|(_, v)| *v == moved.as_os_str()));
        // A planned home is canonical, never resolved here.
        let mut run = fixture(&root, Role::Fetch, Mode::MultiUser);
        assert!(run.grant_resolved(Path::new("relative")).is_err());
        assert!(run.grant_resolved(&planned.join("../moved")).is_err());
    }

    /// hgl-ai#778 r3 7223: the fetch probe's observer is the `hgl-ai` it was given, granted
    /// in the fetch profile (which grants only this process's own executable), and run as
    /// `seatbelt-observe-fetch`.
    #[test]
    fn the_fetch_probe_grants_its_observer() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let exe = dir.join("bin/hgl-ai");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, []).unwrap();
        let mut run = fixture(&dir, Role::Fetch, Mode::MultiUser);
        let granted = |run: &Launch| {
            run.params
                .iter()
                .any(|(k, v)| k.starts_with("ROOT") && *v == exe.as_os_str())
        };
        assert!(!granted(&run));
        let launcher = std::env::current_exe().unwrap();
        let cmd =
            probe::fetch_observer_via(&mut run, &launcher, &dir.join("bin/../bin/hgl-ai")).unwrap();
        assert!(granted(&run), "{:?}", run.params);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        let at = args
            .iter()
            .position(|a| *a == exe.display().to_string())
            .unwrap();
        assert_eq!(args[at + 1], "seatbelt-observe-fetch");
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
    fn configured_network_grants_match_the_role_and_hub_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: hgl_ai_config::Config =
            toml::from_str("host='fixture'\n[egress]\nproxy_port=3918").unwrap();
        let launch = |role, network| {
            Launch::prepare(
                role,
                network,
                Mode::MultiUser,
                dir.path(),
                dir.path(),
                dir.path(),
                None,
                dir.path(),
                dir.path(),
            )
        };
        for (url, remote) in [
            ("nats://hub.example.test:5119", "*:5119"),
            ("nats://[::1]:5119", "localhost:5119"),
        ] {
            cfg.hub.url = url.into();
            let seat = launch(Role::Seat, Network::seat(&cfg.hub).unwrap()).unwrap();
            assert!(seat.params.contains(&("HUB_REMOTE".into(), remote.into())));
            assert!(
                seat.final_rules
                    .contains("(remote tcp (param \"HUB_REMOTE\"))")
            );
        }
        cfg.hub.url = "nats://hub.example.test:22".into();
        assert!(launch(Role::Seat, Network::seat(&cfg.hub).unwrap()).is_err());
        let step = launch(
            Role::BuilderStep,
            Network::Local(cfg.egress.proxy_port.get()),
        )
        .unwrap();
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
    fn seat_denies_the_lock_directory_even_with_a_writable_clones_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let clones = root.join("clones");
        fs::create_dir(&clones).unwrap();
        let mut run = fixture(&root, Role::Seat, Mode::MultiUser);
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

    /// BUILD-19: a lane's step reads its toolchains from the lane's rustup home and its
    /// downloads from the lane's fetch cache, and its Cargo home is the lane's step
    /// cache: none of the account's own.
    #[test]
    fn a_lane_step_is_composed_on_the_lanes_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let lane = root.join("builder");
        let roots = StepRoots {
            cache: lane.join("stepcache.4"),
            fetch: lane.join("fetch.4"),
            rustup_home: Some(lane.join("toolchain.4")),
        };
        fs::create_dir_all(roots.rustup_home.as_ref().unwrap()).unwrap();
        fs::create_dir_all(&roots.cache).unwrap();
        let log = root.join("step.log");
        let step = fixture(&root, Role::BuilderStep, Mode::MultiUser)
            .builder_step_base(&root, &roots, &log, false)
            .unwrap();
        let env = |key: &str| {
            step.env
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| PathBuf::from(v))
        };
        assert_eq!(env("RUSTUP_HOME"), roots.rustup_home.clone());
        assert_eq!(env("CARGO_HOME"), Some(roots.cache.join("cargo")));
        assert_eq!(env("npm_config_cache"), Some(roots.fetch.join("npm")));
        let granted: Vec<_> = step.params.iter().map(|(_, v)| PathBuf::from(v)).collect();
        for read in [
            "fetch.4/cargo",
            "fetch.4/npm",
            "fetch.4/sources",
            "toolchain.4",
        ] {
            assert!(granted.contains(&lane.join(read)), "{read}: {granted:?}");
        }
        assert!(!granted.contains(&lane.join("fetch.4/runs")), "{granted:?}");
        assert!(
            !granted.iter().any(|g| g.starts_with(fetch_cache(&root))),
            "{granted:?}"
        );
    }

    #[test]
    fn builder_step_debugging_is_opt_in_and_stays_in_the_same_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let roots = StepRoots {
            cache: root.join("cache"),
            fetch: root.join("fetch"),
            rustup_home: None,
        };
        fs::create_dir_all(&roots.cache).unwrap();
        let build = |debug| {
            fixture(root, Role::BuilderStep, Mode::MultiUser)
                .builder_step_base(root, &roots, &root.join("step.log"), debug)
                .unwrap()
        };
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
    fn node_canary_runs_under_the_step_profile_with_no_grant_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let log = root.join("canary.log");
        let roots = StepRoots {
            cache: root.join("cache"),
            fetch: fetch_cache(&root),
            rustup_home: fetch_env::rustup_home(&root),
        };
        let step = fixture(&root, Role::BuilderStep, Mode::MultiUser)
            .builder_step_base(&root, &roots, &log, false)
            .unwrap();
        let launcher = std::env::current_exe().unwrap();
        let plain: Vec<_> = step
            .with_launcher(&launcher, OsStr::new("/usr/bin/env"))
            .unwrap()
            .get_args()
            .map(ToOwned::to_owned)
            .collect();
        let canary =
            probe::canary_command_via(&step, &launcher, OsStr::new("/opt/tools/bin:/usr/bin"))
                .unwrap();
        let args: Vec<_> = canary.get_args().map(ToOwned::to_owned).collect();
        // Same parameters and profile text as the step; then env -i, as a step.
        assert_eq!(args[..plain.len()], plain[..]);
        let tail: Vec<_> = args[plain.len()..]
            .iter()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(tail[..2], ["-i", "PATH=/opt/tools/bin:/usr/bin"]);
        assert_eq!(tail[tail.len() - 2..], ["node", "--version"]);
        assert!(tail.iter().any(|a| a.starts_with("HOME=")));
        assert!(tail.iter().any(|a| a.starts_with("npm_config_cache=")));
        assert!(
            step.params
                .iter()
                .any(|(k, v)| k.starts_with("STDIO") && *v == log.as_os_str())
        );
    }

    #[test]
    fn node_canary_reports_node_missing_from_the_step_path() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        assert!(!probe::on_path(&path, "node"));
        assert_eq!(
            probe::node_canary(tmp.path(), tmp.path(), &path, 3918).unwrap(),
            probe::NodeCanary::NotFound
        );
        fs::write(bin.join("node"), "").unwrap();
        assert!(!probe::on_path(&path, "node"), "not executable");
        fs::set_permissions(bin.join("node"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(probe::on_path(&path, "node"));
        assert!(
            !probe::on_path(OsStr::new("bin"), "node"),
            "relative entries"
        );
        assert!(!probe::on_path(OsStr::new(""), "node"));
    }

    #[test]
    fn node_canary_needs_a_clean_exit_and_a_version() {
        assert!(probe::canary_verdict(true, b"v2").is_ok());
        assert!(probe::canary_verdict(false, b"v2").is_err());
        assert!(probe::canary_verdict(true, b"").is_err());
        assert!(probe::canary_verdict(true, b"\n-").is_err());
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
        for d in ["darwin-tmp", "darwin-cache"] {
            fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        let run = Launch::prepare(
            Role::Fetch,
            Network::Fetch,
            Mode::MultiUser,
            &checkout,
            &cache,
            &cache,
            None,
            &tmp.path().join("darwin-tmp"),
            &tmp.path().join("darwin-cache"),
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

    #[cfg(feature = "integration-tests")]
    #[test]
    fn fake_launcher_refusal_never_executes_payload() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let run = fixture(tmp.path(), Role::BuilderStep, Mode::MultiUser);
        let launcher = tmp.path().join("launcher");
        let marker = tmp.path().join("ran");
        fs::write(&launcher, "#!/bin/sh\nwhile [ \"$1\" = -D ]; do shift 2; done\n[ \"$1\" = -p ] || exit 2\nshift 2\n[ \"$REFUSE\" != yes ] || exit 71\nexec \"$@\"\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        for refuse in [true, false] {
            let status = run
                .with_launcher(&launcher, OsStr::new("/usr/bin/touch"))
                .unwrap()
                .arg(&marker)
                .env("REFUSE", if refuse { "yes" } else { "no" })
                .status()
                .unwrap();
            assert_eq!(status.success(), !refuse);
            assert_eq!(marker.exists(), !refuse);
        }
    }

    /// hgl-ai#636 review: a recipe source's children get their run directory as the work
    /// root and nothing else of the host. The listing and extraction have no network,
    /// loopback included; the download has the fetch's.
    #[test]
    fn a_source_child_gets_only_its_run_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join("runs/run-x");
        for d in [
            &run_dir,
            &tmp.path().join("darwin-tmp"),
            &tmp.path().join("darwin-cache"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        for network in [false, true] {
            // As source_launch composes it, past the service-account check.
            let run = Launch::prepare(
                Role::Fetch,
                source_network(network),
                Mode::MultiUser,
                &run_dir,
                &run_dir,
                &run_dir,
                None,
                &tmp.path().join("darwin-tmp"),
                &tmp.path().join("darwin-cache"),
            )
            .unwrap();
            let canonical = run_dir.canonicalize().unwrap();
            for (k, v) in &run.params {
                if k.starts_with("ROOT") {
                    panic!("{network}: a grant beyond the run directory: {v:?}");
                }
                if k == "WORK" || k == "CACHE" {
                    assert_eq!(PathBuf::from(v), canonical, "{k}");
                }
            }
            let text = format!("{}\n{}", run.profile, run.final_rules);
            assert!(text.contains(part!("role-fetch")));
            assert_eq!(text.contains(part!("net-fetch")), network);
            assert_eq!(text.contains(part!("net-none")), !network);
            assert!(!text.contains(part!("net-local")));
            assert!(!text.contains(part!("clang-temp")));
            assert!(!text.contains(part!("sdk-compiler")));
        }
    }

    #[test]
    fn sdk_compilation_excludes_step_scratch_and_resolves_local_micromamba() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let stage = root.join("stage");
        let job = root.join("job");
        let home = root.join("service");
        let bin = root.join("tools");
        let darwin = root.join("temp.dir");
        let cache = root.join("cache");
        for dir in [&stage, &job, &bin, &darwin, &cache, &home.join(".local")] {
            fs::create_dir_all(dir).unwrap();
        }
        symlink(&bin, home.join(".local/bin")).unwrap();
        let mamba = bin.join("micromamba");
        fs::write(&mamba, "#!/bin/sh\nexit 0\n").unwrap();
        let step = Launch::prepare(
            Role::BuilderStep,
            Network::None,
            Mode::MultiUser,
            &job,
            &cache,
            &job,
            None,
            &darwin,
            &cache,
        )
        .unwrap();
        assert!(step.profile.contains(part!("common")));
        assert!(
            step.params
                .iter()
                .any(|(k, v)| k == "DARWIN_TMP" && Path::new(v) == darwin)
        );
        for (_, path) in &step.params {
            assert!(!stage.starts_with(path));
        }
        for create in [false, true] {
            let mut launch = Launch::prepare(
                Role::Fetch,
                source_network(create),
                Mode::MultiUser,
                &stage,
                &stage,
                &stage,
                None,
                &darwin,
                &cache,
            )
            .unwrap();
            launch.sdk_tools(&home, &darwin, create).unwrap();
            assert!(!launch.profile.contains(part!("clang-temp")));
            assert!(launch.final_rules.ends_with(part!("sdk-compiler")));
            assert!(
                launch
                    .params
                    .iter()
                    .any(|(k, v)| k == "SDK_DARWIN_TMP" && Path::new(v) == darwin)
            );
            for (k, v) in &launch.params {
                if matches!(k.as_str(), "WORK" | "CACHE" | "TMP" | "DARWIN_TMP") {
                    assert!(Path::new(v).starts_with(&stage));
                }
            }
            assert!(launch.profile.contains(part!("fetch-base")));
            assert!(!launch.profile.contains(part!("common")));
            assert_eq!(launch.final_rules.contains(part!("net-fetch")), create);
            assert_eq!(launch.final_rules.contains(part!("net-none")), !create);
            #[cfg(feature = "integration-tests")]
            if needs_profile(false).unwrap() && console_owner().unwrap().is_none() {
                check_sdk_access(&step, &launch, &stage, &darwin, &home, create);
            }
            let mut grants = launch.params.iter().filter(|(k, _)| k.starts_with("ROOT"));
            if !create {
                assert!(grants.next().is_none());
                continue;
            }
            let (key, path) = grants.next().unwrap();
            assert_eq!(Path::new(path), mamba);
            assert!(grants.next().is_none());
            assert!(
                launch
                    .profile
                    .contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#))
            );
            assert!(launch.params.iter().any(|(k, v)| k.starts_with("ALIAS")
                && Path::new(v) == home.join(".local/bin/micromamba")));
        }
    }

    /// A dedicated Mac can apply both profiles. A seat or builder step
    /// already inside Seatbelt cannot apply a second profile.
    #[cfg(feature = "integration-tests")]
    fn check_sdk_access(
        step: &Launch,
        sdk: &Launch,
        stage: &Path,
        darwin: &Path,
        home: &Path,
        create: bool,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join(".local/bin");
        fs::set_permissions(bin.join("micromamba"), fs::Permissions::from_mode(0o755)).unwrap();
        let run = |launch: &Launch, script: &str| {
            let result = launch
                .command("/bin/sh")
                .unwrap()
                .args(["-eu", "-c", script, "check"])
                .arg(stage)
                .arg(darwin)
                .arg(&bin)
                .arg(if create { "cold" } else { "warm" })
                .current_dir(stage.parent().unwrap())
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        run(
            step,
            r#"
            echo step > "$2/check-aaaaaa.o"
            if (echo step > "$1/check.o"); then exit 1; fi
        "#,
        );
        run(
            sdk,
            r#"
            echo sdk > "$1/check.o"
            if /bin/cat "$2/check-aaaaaa.o"; then exit 1; fi
            if (echo sdk > "$2/check-aaaaaa.o"); then exit 1; fi
            if /bin/mkdir "$2/thinlto-aaaaaa"; then exit 1; fi
            if [ "$4" = cold ]; then PATH="$3" micromamba; fi
        "#,
        );
    }

    /// hgl-ai#863 review: a tree of any depth is removed, with its links not followed
    /// and a name the remover would move a directory to already taken.
    #[test]
    fn remove_at_removes_any_depth() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        let mut d = root.path().join("tree");
        for i in 0..5 * REMOVE_OPEN {
            d.push(format!("d{i}"));
        }
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("file"), "x").unwrap();
        symlink(&outside, d.join("link")).unwrap();
        std::fs::write(root.path().join("tree/.hgl-ai-removing-1"), "").unwrap();
        std::fs::create_dir(root.path().join("tree/.hgl-ai-removing-2")).unwrap();
        std::fs::write(root.path().join("tree/.hgl-ai-removing-2/f"), "").unwrap();
        let dir = std::fs::File::open(root.path()).unwrap();
        remove_at(&dir, c"tree").unwrap();
        assert!(!root.path().join("tree").exists());
        assert!(outside.join("kept").is_file());
    }

    /// hgl-ai#863 review 5914: directories their owner cannot change (0555), list or
    /// enter (0000), at any depth, are removed with their contents. A link to such a
    /// directory outside is not followed, and the outside keeps its mode.
    #[test]
    fn remove_at_removes_read_only_directories() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let tree = root.path().join("tree");
        let mut deep = tree.join("deep");
        let mut chain = Vec::new();
        for i in 0..2 * REMOVE_OPEN {
            deep.push(format!("d{i}"));
            chain.push(deep.clone());
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("README"), "").unwrap();
        std::fs::write(tree.join("README"), "").unwrap();
        symlink(&outside, tree.join("link")).unwrap();
        for d in chain.iter().rev() {
            mode(d, 0o555);
        }
        mode(&outside, 0o555);
        mode(&tree, 0o555);
        let dir = std::fs::File::open(root.path()).unwrap();
        remove_at(&dir, c"tree").unwrap();
        assert!(!tree.exists());
        assert_eq!(
            std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555
        );
        mode(&outside, 0o755);
    }

    /// hgl-ai#863 review 5945: a directory that cannot be opened (0000) is changed only
    /// through its own inode. Linux removes it; elsewhere removal fails closed.
    #[test]
    fn an_unopenable_directory_is_changed_only_through_its_inode() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let mode_of = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let root = tempfile::tempdir().unwrap();
        let dir = std::fs::File::open(root.path()).unwrap();
        let stat = |n: &std::ffi::CStr| {
            rustix::fs::statat(&dir, n, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).unwrap()
        };
        let shut = root.path().join("shut");
        let other = root.path().join("other");
        for d in [&shut, &other] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("file"), "").unwrap();
            mode(d, 0o000);
        }
        // The entry is now another directory, or a link to one: nothing is changed.
        assert_eq!(
            grant_unopenable(&dir, c"shut", &stat(c"other")),
            Err(rustix::io::Errno::ACCESS)
        );
        symlink(&other, root.path().join("link")).unwrap();
        assert!(grant_unopenable(&dir, c"link", &stat(c"other")).is_err());
        assert_eq!((mode_of(&shut), mode_of(&other)), (0, 0));

        let removed = remove_at(&dir, c"shut");
        if cfg!(target_os = "linux") {
            removed.unwrap();
            assert!(!shut.exists());
        } else {
            assert_eq!(removed, Err(rustix::io::Errno::ACCESS));
            assert_eq!(mode_of(&shut), 0);
            mode(&shut, 0o755);
        }
        assert_eq!(mode_of(&other), 0);
        mode(&other, 0o755);
    }
}
