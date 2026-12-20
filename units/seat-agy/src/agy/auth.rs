//! File login checks from v2 usage/auth.rs (#2458).
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
pub const NATIVE: &str = ".gemini/antigravity-cli";
/// agy's saved file login: 1.6 writes `-unified` (hgl-ai#2458), 1.5 the plain name.
pub const AGY_TOKEN_FILES: [&str; 2] =
    ["antigravity-oauth-token-unified", "antigravity-oauth-token"];

pub const SIDECAR: &str = "antigravity-oauth-token-unified-session";

/// Check every candidate before starting the CLI, even when the other
/// layout has a valid token. The CLI may choose either layout.
pub fn safe_login(dir: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    [dir, dir.parent().unwrap_or(dir)].iter().all(|d| {
        d.symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0)
    }) && AGY_TOKEN_FILES.into_iter().chain([SIDECAR]).all(|name| {
        match dir.join(name).symlink_metadata() {
            Ok(m) => m.is_file() && m.uid() == uid && m.nlink() == 1 && m.mode() & 0o022 == 0,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    })
}

pub fn token(dir: &Path) -> Option<&'static str> {
    AGY_TOKEN_FILES.into_iter().find(|name| {
        read(&dir.join(name)).is_some_and(|b| b.iter().any(|c| !c.is_ascii_whitespace()))
    })
}

pub fn present(dir: &Path) -> bool {
    token(dir).is_some()
}

pub(crate) fn read(path: &Path) -> Option<Vec<u8>> {
    const LIMIT: u64 = 256 * 1024;
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o022 != 0
        || meta.nlink() != 1
        || !meta.is_file()
        || meta.len() > LIMIT
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LIMIT).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn agy_file_login_is_read_in_both_layouts() {
        for name in AGY_TOKEN_FILES {
            let d = tempfile::tempdir().unwrap();
            let agy = d.path().join(NATIVE);
            fs::create_dir_all(&agy).unwrap();
            fs::write(agy.join("antigravity-oauth-token-unified-session"), "s").unwrap();
            assert!(!present(&agy));
            fs::write(agy.join(name), " \n").unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(agy.join(name), fs::Permissions::from_mode(0o600)).unwrap();
            assert!(!present(&agy));
            fs::write(agy.join(name), "fixture").unwrap();
            assert!(present(&agy));
            fs::remove_file(agy.join(name)).unwrap();
            assert!(!present(&agy));
            std::os::unix::fs::symlink("antigravity-oauth-token-unified-session", agy.join(name))
                .unwrap();
            assert!(!present(&agy));
        }
    }
}
