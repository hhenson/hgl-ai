//! The files that an undo of a merge takes from the checkout (hgl-ai#4879), until it is
//! known that each is still what was checked. They are held in `undo` beside the checkout,
//! on its file system, so that a move is a rename.
//!
//! Anybody can change the checkout meanwhile. Each step opens the directories of a path one
//! by one from the checkout's own and follows no symbolic link, so that none leaves it.
use super::{Archived, MAX_LABEL, Prints, os_path, path_key};
use crate::{Result, TreeError, redact::single_line};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{
        AtFlags, FileType, Mode, OFlags, RawMode, RenameFlags, fstat, linkat, mkdirat, open,
        openat, readlinkat, renameat, renameat_with, statat, unlinkat,
    },
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    io::{ErrorKind, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// The print of a directory.
const DIRECTORY: &str = "directory";
pub(super) const HELD: &str = "undo";
/// The bridge removes this directory with the task tree.
pub(super) const ARCHIVES: &str = "tmp";

pub(super) struct Aside<'a> {
    pub(super) src: &'a Path,
    /// What the files held when they were checked.
    pub(super) prints: Prints,
    root: OwnedFd,
    tree: OwnedFd,
    at: PathBuf,
    held: Option<OwnedFd>,
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Nothing is there, or no directory leads there.
fn absent(e: Errno) -> bool {
    [Errno::NOENT, Errno::NOTDIR, Errno::LOOP].contains(&e)
}

fn sub_dir(at: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<OwnedFd> {
    openat(at, name, dir_flags(), Mode::empty())
}

/// Whether two `fstat` snapshots of the same regular file agree on size, mode, link count,
/// and modification/change timestamps.
pub(super) fn same_stat(a: &rustix::fs::Stat, b: &rustix::fs::Stat) -> bool {
    a.st_size == b.st_size
        && a.st_mode == b.st_mode
        && a.st_nlink == b.st_nlink
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
        && a.st_ctime == b.st_ctime
        && a.st_ctime_nsec == b.st_ctime_nsec
}

#[cfg(target_os = "linux")]
extern "C" fn ignore_sigio(_: libc::c_int) {}

#[cfg(target_os = "linux")]
pub(super) fn ensure_sigio_safe() -> std::result::Result<(), i32> {
    static DONE: std::sync::OnceLock<std::result::Result<(), i32>> = std::sync::OnceLock::new();
    *DONE.get_or_init(|| {
        // SAFETY: zeroed `sigaction` is valid; `ignore_sigio` is an empty async-signal-safe
        // handler, `SA_RESTART` preserves syscall restartability, and `execve` resets caught
        // handlers to `SIG_DFL` in child processes.
        unsafe {
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGIO, std::ptr::null(), &mut prev) != 0 {
                let code = std::io::Error::last_os_error().raw_os_error();
                return Err(code.unwrap_or(libc::EINVAL));
            }
            if prev.sa_sigaction != libc::SIG_DFL {
                return Ok(());
            }
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = ignore_sigio as *const () as libc::sighandler_t;
            act.sa_flags = libc::SA_RESTART;
            if libc::sigaction(libc::SIGIO, &act, std::ptr::null_mut()) != 0 {
                let code = std::io::Error::last_os_error().raw_os_error();
                return Err(code.unwrap_or(libc::EINVAL));
            }
            Ok(())
        }
    })
}

#[cfg(target_os = "linux")]
pub(super) struct LeaseGuard(libc::c_int);

#[cfg(target_os = "linux")]
impl LeaseGuard {
    pub(super) fn still_exclusive(&self) -> bool {
        // SAFETY: `self.0` is a live open descriptor outlived by its owning `File`.
        unsafe { libc::fcntl(self.0, libc::F_GETLEASE) == libc::F_RDLCK }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LeaseGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live open descriptor outlived by its owning `File`.
        unsafe {
            let _ = libc::fcntl(self.0, libc::F_SETLEASE, libc::F_UNLCK);
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) enum ExclusiveLease {
    Acquired(LeaseGuard),
    Busy,
    Unsupported,
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static NO_LEASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn run_without_lease<T>(f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            NO_LEASE.with(|c| c.set(false));
        }
    }
    NO_LEASE.with(|c| c.set(true));
    let _reset = Reset;
    f()
}

#[cfg(target_os = "linux")]
pub(super) fn try_exclusive_lease(file: &std::fs::File, path: &Path) -> Result<ExclusiveLease> {
    use std::os::fd::AsRawFd as _;
    #[cfg(test)]
    if NO_LEASE.with(std::cell::Cell::get) {
        return Ok(ExclusiveLease::Unsupported);
    }
    if let Err(code) = ensure_sigio_safe() {
        return Err(TreeError::io(path, std::io::Error::from_raw_os_error(code)));
    }
    let raw = file.as_raw_fd();
    // SAFETY: `SIGIO` is handled safely before acquisition, and `raw` is a live `O_RDONLY`
    // descriptor on `file`; `F_SETLEASE(F_RDLCK)` succeeds only when no process holds the
    // inode open for writing (`i_writecount == 0`), and is unaffected by `O_CLOEXEC`
    // read-only fd duplication during `fork()` in other threads.
    let rc = unsafe { libc::fcntl(raw, libc::F_SETLEASE, libc::F_RDLCK) };
    if rc >= 0 {
        let guard = LeaseGuard(raw);
        // SAFETY: `raw` is a live open descriptor on `file`; fail closed if clearing owner
        // fails (`guard` releases the lease on drop).
        if unsafe { libc::fcntl(raw, libc::F_SETOWN, 0) } < 0 {
            return Err(TreeError::io(path, std::io::Error::last_os_error()));
        }
        return Ok(ExclusiveLease::Acquired(guard));
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES | libc::EPERM) => Ok(ExclusiveLease::Busy),
        Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ENOSYS) => Ok(ExclusiveLease::Unsupported),
        _ => Err(TreeError::io(path, err)),
    }
}

/// Whether `name` is a single valid generated archive basename (`orig.<64-hex>` or
/// `orig.<64-hex>.<positive-decimal>`), preventing any path traversal outside the archive directory.
pub(super) fn is_valid_archive_name(name: &str) -> bool {
    archive_base_hash(name).is_some()
}

/// The 64-hex hash component of a valid generated archive basename, or `None` if invalid.
pub(super) fn archive_base_hash(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("orig.")?;
    let (hash, suffix) = match rest.split_once('.') {
        Some((h, s)) => (h, Some(s)),
        None => (rest, None),
    };
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    if let Some(s) = suffix
        && (s.is_empty()
            || s.starts_with('0')
            || !s.bytes().all(|b| b.is_ascii_digit())
            || s.parse::<usize>().is_err())
    {
        return None;
    }
    Some(hash)
}

/// Unlink `name` in `dir_fd` only if `name` still refers to the exact `(st_dev, st_ino)` of
/// `expected_st` and `file` still has the expected link count (`2` when archiving after
/// `linkat`, else `1`). Returns `Ok(false)` without unlinking if `name` was replaced.
pub(super) fn unlink_if_same_inode(
    dir_fd: &OwnedFd,
    name: &str,
    path: &Path,
    file: &std::fs::File,
    expected_st: &rustix::fs::Stat,
    two_links: bool,
) -> Result<bool> {
    let io_path = |e: Errno| TreeError::io(path, e.into());
    let cur_file = fstat(file).map_err(io_path)?;
    let want_nlink = if two_links { 2 } else { 1 };
    if cur_file.st_nlink != want_nlink {
        return Ok(false);
    }
    let cur_entry = match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(false),
        Err(e) => return Err(io_path(e)),
    };
    if cur_entry.st_dev != expected_st.st_dev || cur_entry.st_ino != expected_st.st_ino {
        return Ok(false);
    }
    unlinkat(dir_fd, name, AtFlags::empty()).map_err(io_path)?;
    Ok(true)
}

/// Open the task's scratch directory without following a symlink.
pub(super) fn open_archive_dir(path: &Path) -> Result<OwnedFd> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(TreeError::io(path, e)),
    }
    open(path, dir_flags(), Mode::empty()).map_err(|e| TreeError::io(path, e.into()))
}

/// Give the held inode a journaled name in the task's scratch directory before removing
/// its undo name, so writers keep a recoverable file and tree removal can retire it.
#[allow(clippy::too_many_arguments)]
pub(super) fn archive_original(
    held_fd: &OwnedFd,
    held_name: &str,
    held_path: &Path,
    archive_dir: &Path,
    held_file: &std::fs::File,
    pre_st: &rustix::fs::Stat,
    path: &[u8],
    expected_print: &str,
    is_taken: &dyn Fn(&str) -> bool,
    on_record: &mut dyn FnMut(&str, Option<Archived>) -> Result<()>,
) -> Result<Option<PathBuf>> {
    let archive_fd = open_archive_dir(archive_dir)?;
    let mut attempt = 0usize;
    let (archive_name, archive_path) = loop {
        let candidate = if attempt == 0 {
            format!("orig.{held_name}")
        } else {
            format!("orig.{held_name}.{attempt}")
        };
        if is_taken(&candidate) {
            attempt += 1;
            continue;
        }
        let cand_path = archive_dir.join(&candidate);
        match statat(&archive_fd, candidate.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => {
                attempt += 1;
                continue;
            }
            Err(Errno::NOENT) => {}
            Err(e) => return Err(TreeError::io(&cand_path, e.into())),
        }
        let entry = Archived {
            path: path_key(path),
            print: expected_print.to_owned(),
        };
        on_record(&candidate, Some(entry))?;
        match linkat(
            held_fd,
            held_name,
            &archive_fd,
            candidate.as_str(),
            AtFlags::empty(),
        ) {
            Ok(()) => break (candidate, cand_path),
            Err(Errno::EXIST) => {
                let _ = on_record(&candidate, None);
                attempt += 1;
            }
            Err(e) => {
                let _ = on_record(&candidate, None);
                return Err(TreeError::io(&cand_path, e.into()));
            }
        }
    };
    let linked_st = statat(
        &archive_fd,
        archive_name.as_str(),
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|e| TreeError::io(&archive_path, e.into()))?;
    if linked_st.st_dev != pre_st.st_dev || linked_st.st_ino != pre_st.st_ino {
        let _ = unlinkat(&archive_fd, archive_name.as_str(), AtFlags::empty());
        let _ = on_record(&archive_name, None);
        return Ok(None);
    }
    if !unlink_if_same_inode(held_fd, held_name, held_path, held_file, pre_st, true)? {
        // Keep `archive_name` when `held_file` is down to 1 link (`archive_name` is now the
        // verified original's only remaining name alongside the replacement at `held_name`).
        if fstat(held_file).is_ok_and(|st| st.st_nlink > 1) {
            let _ = unlinkat(&archive_fd, archive_name.as_str(), AtFlags::empty());
            let _ = on_record(&archive_name, None);
        }
        return Ok(None);
    }
    Ok(Some(archive_path))
}

/// Whether `<dir>/undo` is absent, empty, or contains only filenames listed in `allowed`.
pub(super) fn undo_is_clean(
    dir: &Path,
    dir_fd: &OwnedFd,
    allowed: &BTreeSet<String>,
) -> Result<bool> {
    if allowed.is_empty() {
        return Ok(matches!(
            unlinkat(dir_fd, HELD, AtFlags::REMOVEDIR),
            Ok(()) | Err(Errno::NOENT)
        ));
    }
    let undo = dir.join(HELD);
    let entries = match std::fs::read_dir(&undo) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(TreeError::io(&undo, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| TreeError::io(&undo, e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Ok(false);
        };
        if !allowed.contains(&name) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Read the print of `name` inside `dir_fd` (`None` if absent).
pub(super) fn print_of_entry(dir_fd: &OwnedFd, name: &str, path: &Path) -> Result<Option<String>> {
    print_of(dir_fd, OsStr::new(name)).map_err(|e| TreeError::io(path, e))
}

pub(super) enum ArchiveCleanup {
    Removed,
    Retained,
    Changed,
}

/// Unlink an archived regular file `name` in `dir_fd` only if it still matches `expected_print`, has
/// no open writer on Linux, and still refers to the verified inode at unlink time.
pub(super) fn cleanup_archive(
    dir_fd: &OwnedFd,
    name: &str,
    path: &Path,
    expected_print: &str,
) -> Result<ArchiveCleanup> {
    let io_path = |e: Errno| TreeError::io(path, e.into());
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(dir_fd, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(ArchiveCleanup::Removed),
        Err(Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
            return Ok(ArchiveCleanup::Changed);
        }
        Err(e) => return Err(io_path(e)),
    };
    let mut file = std::fs::File::from(fd);
    #[cfg(target_os = "linux")]
    let lease = match try_exclusive_lease(&file, path)? {
        ExclusiveLease::Acquired(guard) => Some(guard),
        ExclusiveLease::Busy | ExclusiveLease::Unsupported => None,
    };

    let pre_st = fstat(&file).map_err(io_path)?;
    if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile
        || stream_print_reader(&mut file, pre_st.st_mode).map_err(|e| TreeError::io(path, e))?
            != expected_print
        || !same_stat(&pre_st, &fstat(&file).map_err(io_path)?)
    {
        return Ok(ArchiveCleanup::Changed);
    }

    #[cfg(target_os = "linux")]
    if let Some(lease) = lease
        && lease.still_exclusive()
    {
        return if pre_st.st_nlink == 1
            && unlink_if_same_inode(dir_fd, name, path, &file, &pre_st, false)?
        {
            Ok(ArchiveCleanup::Removed)
        } else {
            Ok(ArchiveCleanup::Changed)
        };
    }
    Ok(ArchiveCleanup::Retained)
}

/// Stream-hash regular file bytes with their exact executable mask (`st_mode & 0o111`).
pub(super) fn stream_print_reader(
    reader: &mut (impl Read + ?Sized),
    mode: RawMode,
) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let exec_mask = mode & 0o111;
    let hash = hasher.finalize();
    if exec_mask == 0 {
        Ok(format!("file {hash:x}"))
    } else {
        Ok(format!("program:{exec_mask:03o} {hash:x}"))
    }
}

/// What `name` in the directory `at` holds, byte for byte, with its kind; `None` where
/// nothing is.
fn print_of(at: impl AsFd, name: &OsStr) -> std::io::Result<Option<String>> {
    let stat = match statat(&at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(e) if absent(e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(Some(match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => DIRECTORY.into(),
        FileType::Symlink => {
            let to = readlinkat(&at, name, Vec::<u8>::new())?;
            format!("link {:x}", Sha256::digest(to.as_bytes()))
        }
        FileType::RegularFile => {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let mut file = std::fs::File::from(openat(&at, name, flags, Mode::empty())?);
            stream_print_reader(&mut file, stat.st_mode)?
        }
        _ => "other".into(),
    }))
}

impl<'a> Aside<'a> {
    /// That of the tree at `dir`; `begun` is what an undo that did not end had journaled.
    #[cfg(test)]
    pub(super) fn new(src: &'a Path, dir: &Path, begun: Option<Prints>) -> Result<Aside<'a>> {
        Self::new_with_archived(src, dir, begun, &BTreeMap::new())
    }

    /// That of the tree at `dir`, allowing filenames tracked in `archived` to remain in `undo/`.
    pub(super) fn new_with_archived(
        src: &'a Path,
        dir: &Path,
        begun: Option<Prints>,
        archived: &BTreeMap<String, Archived>,
    ) -> Result<Aside<'a>> {
        for name in archived.keys() {
            if !is_valid_archive_name(name) {
                return Err(TreeError::Invalid(format!(
                    "invalid archived filename in work record: {}",
                    single_line(name, MAX_LABEL)
                )));
            }
        }
        let opened = |path: &Path| {
            open(path, dir_flags(), Mode::empty()).map_err(|e| TreeError::io(path, e.into()))
        };
        let (root, tree, at) = (opened(src)?, opened(dir)?, dir.join(HELD));
        let held = if begun.is_some() {
            match sub_dir(&tree, HELD) {
                Ok(held) => Some(held),
                Err(Errno::NOENT) => None,
                Err(e) => return Err(TreeError::io(&at, e.into())),
            }
        } else {
            let allowed: BTreeSet<String> = archived.keys().cloned().collect();
            if !undo_is_clean(dir, &tree, &allowed)? {
                return Err(TreeError::Invalid(format!(
                    "{} keeps files of an earlier undo of a merge, and this one was not undone",
                    at.display()
                )));
            }
            None
        };
        Ok(Aside {
            src,
            prints: begun.unwrap_or_default(),
            root,
            tree,
            at,
            held,
        })
    }

    /// The directory of `path` in the checkout, and its name there. With `make`, a directory
    /// that is missing is made.
    fn place<'p>(&self, path: &'p Path, make: bool) -> rustix::io::Result<(OwnedFd, &'p OsStr)> {
        let mut at = sub_dir(&self.root, ".")?;
        for dir in path.parent().into_iter().flat_map(Path::components) {
            let dir = dir.as_os_str();
            if make {
                made(mkdirat(&at, dir, Mode::from_raw_mode(0o777)))?;
            }
            at = sub_dir(&at, dir)?;
        }
        Ok((at, path.file_name().ok_or(Errno::INVAL)?))
    }

    /// What the checkout has at `path`.
    fn now(&self, path: &[u8]) -> Result<Option<String>> {
        let path = os_path(path);
        let print = match self.place(&path, false) {
            Ok((dir, name)) => print_of(dir, name),
            Err(e) if absent(e) => Ok(None),
            Err(e) => Err(e.into()),
        };
        print.map_err(|e| TreeError::io(&path, e))
    }

    /// Take the prints of the files `paths` in the checkout.
    pub(super) fn look(&mut self, paths: &BTreeSet<Vec<u8>>) -> Result<()> {
        self.prints.clear();
        for p in paths {
            if let Some(print) = self.now(p)? {
                self.prints.insert(path_key(p), print);
            }
        }
        Ok(())
    }

    fn print(&self, path: &[u8]) -> Option<&String> {
        self.prints.get(&path_key(path))
    }

    /// Move the files `paths` here. Returns what is not as its print says.
    pub(super) fn take(&mut self, paths: &BTreeSet<Vec<u8>>) -> Result<BTreeSet<Vec<u8>>> {
        let failed = |e: Errno| TreeError::io(&self.at, e.into());
        made(mkdirat(&self.tree, HELD, Mode::from_raw_mode(0o700))).map_err(failed)?;
        let held = sub_dir(&self.tree, HELD).map_err(failed)?;
        let mut late = BTreeSet::new();
        for p in paths {
            let print = self.print(p);
            let found = if print.is_none_or(|print| print == DIRECTORY) {
                self.now(p)?
            } else {
                let (path, name) = (os_path(p), name_of(p));
                let moved = self
                    .place(&path, false)
                    .and_then(|(dir, from)| renameat(dir, from, &held, &name));
                match moved {
                    Err(e) if !absent(e) => return Err(TreeError::io(&path, e.into())),
                    _ => {}
                }
                print_of(&held, name.as_ref()).map_err(|e| TreeError::io(&self.at, e))?
            };
            if found.as_ref() != print {
                late.insert(p.clone());
            }
        }
        self.held = Some(held);
        Ok(late)
    }

    /// Remove the files `paths` that still are as their prints say (and, for regular files on
    /// Linux, have no open write descriptor). Returns the others.
    pub(super) fn discard(
        &self,
        paths: &BTreeSet<Vec<u8>>,
        is_taken: &dyn Fn(&str) -> bool,
        on_record: &mut dyn FnMut(&str, Option<Archived>) -> Result<()>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        let mut late = BTreeSet::new();
        let Some(held) = &self.held else {
            return Ok(late);
        };
        for p in paths {
            let Some(print) = self.print(p).filter(|print| *print != DIRECTORY) else {
                continue;
            };
            let name = name_of(p);
            let path = self.at.join(&name);
            let failed = |e| TreeError::io(&path, e);
            let is_regular = print.starts_with("file ") || print.starts_with("program:");
            if is_regular {
                if self
                    .discard_regular_held(held, &name, p, print, is_taken, on_record)?
                    .is_some()
                {
                    late.insert(p.clone());
                }
            } else if print_of(held, name.as_ref()).map_err(failed)?.as_ref() == Some(print) {
                unlinkat(held, &name, AtFlags::empty()).map_err(|e| failed(e.into()))?;
            } else {
                late.insert(p.clone());
            }
        }
        Ok(late)
    }

    /// Those of `paths` where the checkout has something else than a directory.
    pub(super) fn taken<'p>(
        &self,
        paths: impl Iterator<Item = &'p Vec<u8>>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        let mut taken = BTreeSet::new();
        for p in paths {
            if self.now(p)?.is_some_and(|print| print != DIRECTORY) {
                taken.insert(p.clone());
            }
        }
        Ok(taken)
    }

    /// Paths among `paths` whose journaled `restoring` print disagrees with either the held
    /// copy in `undo` or any file occupying the checkout slot.
    pub(super) fn mismatched_restoring(
        &self,
        paths: &BTreeSet<Vec<u8>>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        let mut out = BTreeSet::new();
        for p in paths {
            let Some(expected) = self.print(p) else {
                continue;
            };
            let held_found = if let Some(held) = &self.held {
                let name = name_of(p);
                let failed = |e| TreeError::io(&self.at.join(&name), e);
                print_of(held, name.as_ref()).map_err(failed)?
            } else {
                None
            };
            let slot_found = self.now(p)?;
            let mismatch = match (held_found, slot_found) {
                (Some(h), Some(s)) => h != *expected || s != *expected,
                (Some(h), None) => h != *expected,
                (None, s) => s.as_ref() != Some(expected),
            };
            if mismatch {
                out.insert(p.clone());
            }
        }
        Ok(out)
    }

    /// Discard a regular file in `held` only if it still matches `expected_print` and no
    /// writer holds it open. Returns `Ok(None)` when safely unlinked (with Linux read lease)
    /// or archived into `<dir>/tmp/orig.<name>*` (without leases), or `Ok(Some(path))` where
    /// the file is kept if a writer is active or the file changed.
    fn discard_regular_held(
        &self,
        held: &OwnedFd,
        name: &str,
        path: &[u8],
        expected_print: &str,
        is_taken: &dyn Fn(&str) -> bool,
        on_record: &mut dyn FnMut(&str, Option<Archived>) -> Result<()>,
    ) -> Result<Option<PathBuf>> {
        let held_path = self.at.join(name);
        let io_held = |e: Errno| TreeError::io(&held_path, e.into());
        let io_err = |e| TreeError::io(&held_path, e);
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match openat(held, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
                return Ok(Some(held_path));
            }
            Err(e) => return Err(io_held(e)),
        };
        let mut file = std::fs::File::from(fd);

        #[cfg(target_os = "linux")]
        match try_exclusive_lease(&file, &held_path)? {
            ExclusiveLease::Busy => return Ok(Some(held_path)),
            ExclusiveLease::Acquired(guard) => {
                let pre_st = fstat(&file).map_err(io_held)?;
                if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile
                    || pre_st.st_nlink != 1
                {
                    return Ok(Some(held_path));
                }
                let got = stream_print_reader(&mut file, pre_st.st_mode).map_err(io_err)?;
                let post_st = fstat(&file).map_err(io_held)?;
                if got != expected_print
                    || !same_stat(&pre_st, &post_st)
                    || !guard.still_exclusive()
                {
                    return Ok(Some(held_path));
                }
                if !unlink_if_same_inode(held, name, &held_path, &file, &pre_st, false)? {
                    return Ok(Some(held_path));
                }
                return Ok(None);
            }
            ExclusiveLease::Unsupported => {}
        }

        let pre_st = fstat(&file).map_err(io_held)?;
        if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile || pre_st.st_nlink != 1
        {
            return Ok(Some(held_path));
        }
        let got = stream_print_reader(&mut file, pre_st.st_mode).map_err(io_err)?;
        let mid_st = fstat(&file).map_err(io_held)?;
        if got != expected_print || !same_stat(&pre_st, &mid_st) {
            return Ok(Some(held_path));
        }
        let Some(archive_path) = archive_original(
            held,
            name,
            &held_path,
            &self.at.with_file_name(ARCHIVES),
            &file,
            &pre_st,
            path,
            expected_print,
            is_taken,
            on_record,
        )?
        else {
            return Ok(Some(held_path));
        };
        let post_st = fstat(&file).map_err(io_held)?;
        file.seek(SeekFrom::Start(0)).map_err(io_err)?;
        let got = stream_print_reader(&mut file, post_st.st_mode).map_err(io_err)?;
        let end_st = fstat(&file).map_err(io_held)?;
        if got != expected_print || !same_stat(&post_st, &end_st) {
            return Ok(Some(archive_path));
        }
        Ok(None)
    }

    /// Test convenience wrapper for `give_back_with` without archive journaling.
    #[cfg(test)]
    pub(super) fn give_back(
        &self,
        paths: &BTreeSet<Vec<u8>>,
        mismatched: &mut BTreeSet<Vec<u8>>,
    ) -> Result<()> {
        self.give_back_with(paths, mismatched, &|_| false, &mut |_, _| Ok(()))
    }

    /// Put what is here of `paths` back where nothing took its place, journaling non-lease
    /// archives via `on_record`. Any restored or occupied slot whose bytes or executable mask
    /// differed from its recorded print is added to `mismatched`.
    pub(super) fn give_back_with(
        &self,
        paths: &BTreeSet<Vec<u8>>,
        mismatched: &mut BTreeSet<Vec<u8>>,
        is_taken: &dyn Fn(&str) -> bool,
        on_record: &mut dyn FnMut(&str, Option<Archived>) -> Result<()>,
    ) -> Result<()> {
        let Some(held) = &self.held else {
            return Ok(());
        };
        let mut kept = vec![];
        for p in paths {
            let name = name_of(p);
            let failed = |e| TreeError::io(&self.at.join(&name), e);
            let Some(found) = print_of(held, name.as_ref()).map_err(failed)? else {
                continue;
            };
            let path = os_path(p);
            let put = self.place(&path, true).and_then(|(dir, to)| {
                if found == DIRECTORY {
                    return renameat_with(held, &name, dir, to, RenameFlags::NOREPLACE);
                }
                linkat(held, &name, dir, to, AtFlags::empty())?;
                unlinkat(held, &name, AtFlags::empty())
            });
            match put.map_err(std::io::Error::from) {
                Ok(()) => {
                    if self.print(p) != Some(&found) {
                        mismatched.insert(p.clone());
                    }
                    continue;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::AlreadyExists
                            | ErrorKind::NotADirectory
                            | ErrorKind::DirectoryNotEmpty
                    ) || e.raw_os_error() == Some(Errno::LOOP.raw_os_error()) => {}
                Err(e) => return Err(TreeError::io(&path, e)),
            }
            let slot = self.now(p)?;
            if self.print(p) != slot.as_ref() {
                mismatched.insert(p.clone());
            }
            let same = found != DIRECTORY && slot.as_ref() == Some(&found);
            let is_regular = found.starts_with("file ") || found.starts_with("program:");
            if same || self.print(p) == Some(&found) {
                if found == DIRECTORY {
                    let path = single_line(&path.to_string_lossy(), MAX_LABEL);
                    kept.push(format!("{path} is in {}", self.at.join(&name).display()));
                } else if is_regular {
                    if let Some(at) =
                        self.discard_regular_held(held, &name, p, &found, is_taken, on_record)?
                    {
                        let path = single_line(&path.to_string_lossy(), MAX_LABEL);
                        kept.push(format!("{path} is in {}", at.display()));
                    }
                } else {
                    unlinkat(held, &name, AtFlags::empty()).map_err(|e| failed(e.into()))?;
                }
            } else {
                let path = single_line(&path.to_string_lossy(), MAX_LABEL);
                kept.push(format!("{path} is in {}", self.at.join(&name).display()));
            }
        }
        if !kept.is_empty() {
            return Err(TreeError::Invalid(format!(
                "somebody changed files while a merge of main was undone, and others took their places: {}",
                kept.join(", ")
            )));
        }
        let _ = unlinkat(&self.tree, HELD, AtFlags::REMOVEDIR);
        Ok(())
    }

    /// Remove a submodule's directory at `path` in the checkout and each directory above it,
    /// where it is empty.
    pub(super) fn remove_empty(&self, path: &Path) {
        let remove = |path: &Path| -> rustix::io::Result<()> {
            let (dir, name) = self.place(path, false)?;
            unlinkat(dir, name, AtFlags::REMOVEDIR)
        };
        let _ = remove(path);
        for dir in path.ancestors().skip(1) {
            if dir.as_os_str().is_empty() || remove(dir).is_err() {
                break;
            }
        }
    }

    /// Make the directory `path` in the checkout where nothing is.
    pub(super) fn make_dir(&self, path: &Path) -> Result<()> {
        self.place(path, true)
            .and_then(|(dir, name)| made(mkdirat(dir, name, Mode::from_raw_mode(0o777))))
            .map_err(|e| TreeError::io(path, e.into()))
    }
}

/// Another's directory does as well.
fn made(made: rustix::io::Result<()>) -> rustix::io::Result<()> {
    match made {
        Err(Errno::EXIST) => Ok(()),
        made => made,
    }
}

/// The name here of the file at `path`.
pub(super) fn name_of(path: &[u8]) -> String {
    format!("{:x}", Sha256::digest(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    /// A tree with `src/dir/item`, and `outside` beside the checkout.
    fn tree() -> (tempfile::TempDir, PathBuf, BTreeSet<Vec<u8>>) {
        let tree = tempfile::tempdir().unwrap();
        let src = tree.path().join("src");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir(tree.path().join("outside")).unwrap();
        fs::write(src.join("dir/item"), "merged\n").unwrap();
        (tree, src, BTreeSet::from([b"dir/item".to_vec()]))
    }

    #[test]
    fn nothing_is_put_back_through_a_link() {
        for text in ["merged\n", "mine\n"] {
            let (tree, src, paths) = tree();
            let mut aside = Aside::new(&src, tree.path(), None).unwrap();
            aside.look(&paths).unwrap();
            assert!(aside.take(&paths).unwrap().is_empty());
            let held = tree.path().join(HELD).join(name_of(b"dir/item"));
            fs::write(&held, text).unwrap();
            fs::remove_dir(src.join("dir")).unwrap();
            symlink("../outside", src.join("dir")).unwrap();

            // The role died, and the next one goes on.
            let begun = Some(aside.prints.clone());
            let aside = Aside::new(&src, tree.path(), begun).unwrap();
            let back = aside.give_back(&paths, &mut BTreeSet::new());
            let outside = fs::read_dir(tree.path().join("outside")).unwrap();
            assert_eq!(outside.count(), 0);
            assert!(src.join("dir").is_symlink());
            // The merge's own bytes are in Git. Anybody else's stay.
            if text == "merged\n" {
                back.unwrap();
                assert!(!tree.path().join(HELD).exists());
            } else {
                let why = back.unwrap_err().to_string();
                assert!(why.contains("dir/item is in "), "{why}");
                assert_eq!(fs::read_to_string(&held).unwrap(), text);
            }
        }
    }

    #[test]
    fn a_checkout_that_became_a_link_is_not_opened() {
        let (tree, src, paths) = tree();
        let mut aside = Aside::new(&src, tree.path(), None).unwrap();
        aside.look(&paths).unwrap();
        assert!(aside.take(&paths).unwrap().is_empty());
        fs::rename(&src, tree.path().join("moved")).unwrap();
        symlink("outside", &src).unwrap();

        let begun = Some(aside.prints.clone());
        assert!(Aside::new(&src, tree.path(), begun.clone()).is_err());
        let linked = tree.path().join("linked");
        symlink(tree.path(), &linked).unwrap();
        assert!(Aside::new(&tree.path().join("moved"), &linked, begun).is_err());
        let outside = fs::read_dir(tree.path().join("outside")).unwrap();
        assert_eq!(outside.count(), 0);
        let held = tree.path().join(HELD).join(name_of(b"dir/item"));
        assert_eq!(fs::read_to_string(held).unwrap(), "merged\n");
    }

    #[test]
    fn nothing_is_taken_or_removed_through_a_link() {
        let (tree, src, paths) = tree();
        let mut aside = Aside::new(&src, tree.path(), None).unwrap();
        aside.look(&paths).unwrap();
        let outside = tree.path().join("outside");
        fs::rename(src.join("dir/item"), outside.join("item")).unwrap();
        fs::create_dir(outside.join("empty")).unwrap();
        fs::remove_dir(src.join("dir")).unwrap();
        symlink("../outside", src.join("dir")).unwrap();

        assert_eq!(aside.take(&paths).unwrap(), paths);
        aside.remove_empty(Path::new("dir/empty"));
        aside.make_dir(Path::new("dir/new")).unwrap_err();
        aside.give_back(&paths, &mut BTreeSet::new()).unwrap();
        let text = fs::read_to_string(outside.join("item")).unwrap();
        assert_eq!(text, "merged\n");
        assert!(outside.join("empty").is_dir() && !outside.join("new").exists());
    }
}
