//! Reading a tree another process may write (hgl-ai#559 invariants A4): every step is
//! `openat` from a directory handle with `O_NOFOLLOW` (and `O_NONBLOCK`, so a FIFO
//! cannot block), the opened entry's type comes from `fstat`, and bytes, entries and
//! depth are bounded. No path inside the tree is ever resolved by the kernel from the
//! top, so a link or a renamed directory cannot lead a reader out of it.

use std::ffi::{CStr, CString, OsStr};
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

/// The most entries one directory listing returns.
pub const ENTRIES: usize = 20_000;

const DIR: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

fn name(n: &OsStr) -> io::Result<CString> {
    CString::new(n.as_bytes()).map_err(|_| io::Error::other("a name with a NUL"))
}

/// Open `path`'s last component as a directory, without following it, from its parent
/// resolved as a path: the parent must be one no other process can write (the fetch
/// cache's root, the supervisor's `runs/`).
pub fn open_pinned(path: &Path) -> io::Result<OwnedFd> {
    let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    let last = path
        .file_name()
        .ok_or_else(|| io::Error::other("no name"))?;
    let p = openat(rustix::fs::CWD, parent, DIR, Mode::empty())?;
    Ok(openat(&p, name(last)?.as_c_str(), DIR, Mode::empty())?)
}

/// The directory `rel` (plain names only) below `dir`, each step without following.
pub fn open_dir(dir: &impl AsFd, rel: &Path) -> io::Result<OwnedFd> {
    let mut fd = rustix::io::dup(dir)?;
    for c in rel.components() {
        let Component::Normal(n) = c else {
            return Err(io::Error::other("not a plain relative path"));
        };
        fd = openat(&fd, name(n)?.as_c_str(), DIR, Mode::empty())?;
    }
    Ok(fd)
}

/// Whether `rel` exists below `dir` (the last entry not followed: a link counts).
pub fn exists(dir: &impl AsFd, rel: &Path) -> bool {
    let (Some(parent), Some(last)) = (rel.parent(), rel.file_name()) else {
        return false;
    };
    let Ok(d) = open_dir(dir, parent) else {
        return false;
    };
    let Ok(n) = name(last) else { return false };
    rustix::fs::statat(&d, n.as_c_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW).is_ok()
}

/// The entries of `dir` (not `.` or `..`) with their own type (not followed), at most
/// [`ENTRIES`].
pub fn list(dir: &impl AsFd) -> io::Result<Vec<(CString, FileType)>> {
    let mut out = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let n = entry.file_name();
        if n == c"." || n == c".." {
            continue;
        }
        if out.len() >= ENTRIES {
            return Err(io::Error::other("a directory with too many entries"));
        }
        let st = rustix::fs::statat(dir, n, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
        out.push((n.to_owned(), FileType::from_raw_mode(st.st_mode)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// A regular file `n` in `dir`, opened without following or blocking; `None` for
/// anything else (absent, a link, a FIFO, a directory).
pub fn open_file(dir: &impl AsFd, n: &CStr) -> Option<std::fs::File> {
    let fd = openat(dir, n, FILE, Mode::empty()).ok()?;
    (FileType::from_raw_mode(fstat(&fd).ok()?.st_mode) == FileType::RegularFile)
        .then(|| std::fs::File::from(fd))
}

/// At most `max` bytes of the regular file `n` in `dir`.
pub fn read(dir: &impl AsFd, n: &CStr, max: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    open_file(dir, n)?.take(max).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The SHA-256 of the regular file `n` in `dir`, if it is at most `max` bytes.
pub fn sha256(dir: &impl AsFd, n: &CStr, max: u64) -> Option<String> {
    use sha2::Digest as _;
    let f = open_file(dir, n)?;
    if f.metadata().ok()?.len() > max {
        return None;
    }
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut f.take(max), &mut hasher).ok()?;
    Some(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn links_fifos_and_climbs_are_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/file"), "inside").unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("file"), "outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("file"), root.join("a/filelink")).unwrap();
        let fifo = CString::new(root.join("a/fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let fd = open_pinned(&root).unwrap();
        let a = open_dir(&fd, Path::new("a")).unwrap();
        assert_eq!(read(&a, c"file", 64).unwrap(), b"inside");
        assert!(read(&a, c"filelink", 64).is_none());
        // A FIFO with no writer neither blocks nor reads.
        assert!(read(&a, c"fifo", 64).is_none());
        assert!(open_dir(&fd, Path::new("link")).is_err());
        assert!(open_dir(&fd, Path::new("../outside")).is_err());
        assert!(exists(&fd, Path::new("link")));
        assert!(!exists(&fd, Path::new("link/file")));
        let names: Vec<_> = list(&a).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            [
                c"fifo".to_owned(),
                c"file".to_owned(),
                c"filelink".to_owned()
            ]
        );
        assert!(sha256(&a, c"file", 3).is_none());
        assert!(sha256(&a, c"file", 64).is_some());
        // A pinned root that is itself a link is refused.
        std::os::unix::fs::symlink(&outside, dir.path().join("rootlink")).unwrap();
        assert!(open_pinned(&dir.path().join("rootlink")).is_err());
    }
}
