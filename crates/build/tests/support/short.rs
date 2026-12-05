use std::path::{Path, PathBuf};

/// A temporary directory under the default temp root.
pub fn tempdir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::Builder::new().prefix("hbs").tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

/// A temporary directory for a rig that opens control sockets for `label`: the default
/// one where that socket path fits, else a shorter one in the account's Darwin temporary
/// directory on macOS. A macOS builder step's `TMPDIR` is its job directory
/// (`/Users/.../work/builder/jobs/<id>/tmp`), past the 104-byte `sun_path` budget, and
/// there is no `XDG_RUNTIME_DIR` to fall back on; the Darwin directory is short and a
/// builder step's Seatbelt profile grants it (hgl-ai#1162). Elsewhere the default root
/// stays, even where it does not fit: the caller's `fits` decides what can run.
#[allow(dead_code)] // only the jobs rig asks for one
pub fn socket_tempdir(label: &str) -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = tempdir();
    if fits(&path, label) {
        return (dir, path);
    }
    #[cfg(target_os = "macos")]
    if let Some(short) = darwin_tempdir() {
        return short;
    }
    (dir, path)
}

/// A short temporary directory in `DARWIN_USER_TEMP_DIR` (`/private/var/folders/.../T`).
#[cfg(target_os = "macos")]
fn darwin_tempdir() -> Option<(tempfile::TempDir, PathBuf)> {
    let root = darwin_user_temp_dir()?;
    // A five-character name keeps a socket's path within `sun_path` even at the long end
    // of a Darwin temporary directory.
    let dir = tempfile::Builder::new()
        .prefix("h")
        .rand_bytes(4)
        .tempdir_in(root)
        .ok()?;
    let path = dir.path().canonicalize().ok()?;
    Some((dir, path))
}

#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `buf` is writable for `buf.len()` bytes; confstr writes at most that many.
    let n = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n == 0 || n > buf.len() {
        return None;
    }
    let path = std::str::from_utf8(&buf[..n - 1]).ok()?;
    let path = Path::new(path).canonicalize().ok()?;
    path.is_dir().then_some(path)
}

pub fn fits(dir: &Path, label: &str) -> bool {
    // SAFETY: zero is valid for sockaddr_un; only the array length is read.
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    dir.join(format!("{label}.sock")).as_os_str().len() <= addr.sun_path.len() - 18
}
