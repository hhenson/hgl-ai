pub mod apple;
pub mod at;
pub mod deps;
pub mod fetch_env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The variables that name a compiler wrapper to cargo.
pub(crate) const RUST_WRAPPERS: [&str; 4] = [
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
];

/// Whether `key` sets up a Rust compiler cache, in any case.
pub(crate) fn sets_rust_wrapper(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with("SCCACHE_") || RUST_WRAPPERS.contains(&key.as_str())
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
    home.join(".cache").join("seatbelt-builder")
}

/// The builder account's dependency fetch cache (hgl-ai#555, #559 invariants A1): the
/// root is the supervisor's; see [`FetchLayout`]. Never inside [`builder_cache`].
pub fn fetch_cache(home: &Path) -> PathBuf {
    home.join(".cache").join("seatbelt-fetch")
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
use std::ffi::OsStr;
pub fn needs_profile(required: bool) -> io::Result<bool> {
    Ok(required && cfg!(target_os = "macos"))
}
