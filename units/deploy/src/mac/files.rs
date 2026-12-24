//! Files that only root can change, each written whole and kept over a power cut.
use super::Place;
use anyhow::{Context, Result, ensure};
use sha2::{Digest as _, Sha256};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};

impl Place {
    /// `path` and each directory above it are no links, belong to the owner, and nobody
    /// else can write to them, also by an ACL.
    pub(super) fn trusted(&self, path: &Path, dir: bool) -> Result<()> {
        ensure!(path.starts_with(&self.root), "invalid path");
        let (mut at, mut dir) = (path, dir);
        while at != self.root {
            let safe = || -> Result<bool> {
                let found = at.symlink_metadata()?;
                let kind = if dir { found.is_dir() } else { found.is_file() };
                let closed = found.uid() == self.owner && found.mode() & 0o022 == 0;
                Ok(kind && closed && !has_acl(at)?)
            };
            ensure!(safe().unwrap_or(false), "unprotected {}", at.display());
            dir = true;
            at = at.parent().context("invalid path")?;
        }
        Ok(())
    }
}

/// A path from a file of install: absolute, and in one spelling.
pub(super) fn absolute(path: &str) -> Result<PathBuf> {
    let parts = path.strip_prefix('/').context("absolute path required")?;
    let plain = |part: &str| !matches!(part, "" | "." | "..");
    let text = !path.contains(|c: char| c.is_control() || c.is_whitespace());
    ensure!(text && parts.split('/').all(plain), "invalid path");
    Ok(path.into())
}

pub(super) fn name(path: &Path) -> Result<String> {
    let name = path.file_name().and_then(|name| name.to_str());
    Ok(name.context("invalid path")?.into())
}

pub(super) fn with(path: &Path, more: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(more);
    name.into()
}

pub(super) fn text(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

pub(super) fn mode(path: &Path) -> Result<u32> {
    Ok(path.symlink_metadata()?.mode() & 0o7777)
}

/// The device and number of a file, as `launchd::Pair::files_of` gives them.
pub(super) fn identity(path: &Path) -> Result<String> {
    let found = path.symlink_metadata()?;
    Ok(format!("{}:{}", found.dev(), found.ino()))
}

pub(super) fn hash(path: &Path) -> Result<String> {
    let open = File::open(path);
    let mut file = open.with_context(|| format!("cannot read {}", path.display()))?;
    let mut sum = Sha256::new();
    let mut part = vec![0; 65536];
    loop {
        match file.read(&mut part)? {
            0 => return Ok(hex::encode(sum.finalize())),
            n => sum.update(&part[..n]),
        }
    }
}

/// A script runs as its interpreter, whatever its version.
pub(super) fn native(path: &Path) -> Result<()> {
    let mut magic = [0; 4];
    File::open(path)?.read_exact(&mut magic)?;
    ensure!(
        matches!(magic, [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe]),
        "{} is no Mach-O program, which a unit with hands_over must be",
        path.display()
    );
    Ok(())
}

/// `sync_all` is F_FULLFSYNC on macOS, also of a directory.
pub(super) fn sync_dir(path: &Path) -> Result<()> {
    Ok(File::open(path)?.sync_all()?)
}

pub(super) fn private_dir(path: &Path) -> Result<()> {
    Ok(fs::DirBuilder::new().mode(0o700).create(path)?)
}

pub(super) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn create(path: &Path, mode: u32) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    let file = options.write(true).create_new(true).mode(mode).open(path)?;
    // Whatever the umask.
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file)
}

/// At most `most` bytes to a new file. How many there were.
pub(super) fn copy(from: &File, to: &Path, mode: u32, most: u64) -> Result<u64> {
    let mut file = create(to, mode)?;
    let copied = std::io::copy(&mut from.take(most), &mut file)?;
    file.sync_all()?;
    Ok(copied)
}

/// Replace a file: all of it or nothing.
pub(super) fn publish(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let new = with(path, ".new");
    remove(&new)?;
    let mut file = create(&new, mode)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&new, path)?;
    sync_dir(path.parent().context("invalid path")?)
}

/// An ACL can let others write where the mode does not. The path is known to exist.
#[cfg(target_os = "macos")]
pub(super) fn has_acl(path: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    unsafe extern "C" {
        fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }
    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the name is a C string.
    let acl = unsafe { acl_get_link_np(name.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = std::io::Error::last_os_error();
        return match error.kind() {
            ErrorKind::NotFound => Ok(false),
            _ => Err(error.into()),
        };
    }
    // SAFETY: the call above gave it, and it is freed once.
    unsafe { acl_free(acl) };
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn has_acl(_: &Path) -> Result<bool> {
    Ok(false)
}
