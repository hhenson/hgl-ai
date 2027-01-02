//! File login checks from v2 usage/auth.rs (#2458).
use hgl_ai_kit::adaptor::login::LoginError;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
pub const NATIVE: &str = ".gemini/antigravity-cli";
/// agy's saved file login: 1.5 has the plain name alone. From 1.6 it is `-unified` (hgl-ai#2458)
/// while [`SIDECAR`] is there, and the plain name without it.
pub const UNIFIED: &str = "antigravity-oauth-token-unified";
pub const LEGACY: &str = "antigravity-oauth-token";
pub const AGY_TOKEN_FILES: [&str; 2] = [UNIFIED, LEGACY];

/// By being there it tells the CLI, from 1.6 on, to use [`UNIFIED`].
pub const SIDECAR: &str = "antigravity-oauth-token-unified-session";

/// Check ancestors in order, without following even a dangling link.
pub fn check_dirs(dir: &Path) -> Result<(), LoginError> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    for d in [dir.parent().unwrap_or(dir), dir] {
        match d.symlink_metadata() {
            Ok(m) if m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0 => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(LoginError::Missing(d.into()));
            }
            _ => return Err(LoginError::Unusable("unsafe native login")),
        }
    }
    Ok(())
}

/// Outside cap, check placement for both CLI layouts. Login can recreate
/// a missing or empty token. Credential checks use the active layout.
pub fn safe_login(dir: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    check_dirs(dir).is_ok()
        && AGY_TOKEN_FILES.into_iter().chain([SIDECAR]).all(|name| {
            match dir.join(name).symlink_metadata() {
                Ok(m) if name == LEGACY && m.is_symlink() => {
                    // The same loop checks UNIFIED separately, even for a dangling alias.
                    m.uid() == uid && migration_alias(dir)
                }
                Ok(m) => m.is_file() && m.uid() == uid && m.nlink() == 1 && m.mode() & 0o022 == 0,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            }
        })
}

// #2458 installed this one same-directory alias. Check its spelling and
// always open the regular target directly with O_NOFOLLOW.
pub fn migration_alias(dir: &Path) -> bool {
    dir.join(LEGACY)
        .read_link()
        .is_ok_and(|p| p.as_os_str() == UNIFIED || p.as_os_str() == dir.join(UNIFIED).as_os_str())
}

pub(super) fn nonblank(path: &Path) -> bool {
    read(path).is_some_and(|b| b.iter().any(|c| !c.is_ascii_whitespace()))
}

/// Login, where and usage must all agree with the layout exposed to run.
pub async fn active(
    cfg: &super::Config,
) -> Result<Option<&'static str>, hgl_ai_kit::adaptor::frame::NotInstalled> {
    let dir = cfg.home.join(NATIVE);
    let version = if has_candidate(&dir) {
        Some(super::version(cfg).await?)
    } else {
        None
    };
    token(&dir, version.as_deref()).map_err(|e| super::version_error(e.to_string()))
}

// Even a sole remaining token can belong to an older or newer CLI.
pub fn has_candidate(dir: &Path) -> bool {
    AGY_TOKEN_FILES
        .into_iter()
        .any(|name| dir.join(name).symlink_metadata().is_ok())
}

/// The file that the CLI of `version` reads, as 1.6.1 and 1.6.4 choose it: `session` is
/// whether [`SIDECAR`] is beside it.
pub(super) fn for_version(version: Option<&str>, session: bool) -> io::Result<&'static str> {
    let pair = version
        .and_then(|v| {
            let mut parts = v.split(['.', '-', '+']);
            Some((
                parts.next()?.parse::<u32>().ok()?,
                parts.next()?.parse::<u32>().ok()?,
            ))
        })
        .ok_or_else(|| std::io::Error::other("need CLI version to select the login"))?;
    Ok(if pair >= (1, 6) && session {
        UNIFIED
    } else {
        LEGACY
    })
}

/// Never use a stale token when the active layout is signed out.
pub fn token(dir: &Path, version: Option<&str>) -> io::Result<Option<&'static str>> {
    if !safe_login(dir) {
        return Err(io::Error::other("unsafe native login"));
    }
    if !has_candidate(dir) {
        return Ok(None);
    }
    // Safe above, so what is there is a regular file.
    let session = dir.join(SIDECAR).symlink_metadata().is_ok();
    let name = for_version(version, session)?;
    let source = if name == LEGACY && migration_alias(dir) {
        UNIFIED
    } else {
        name
    };
    Ok(nonblank(&dir.join(source)).then_some(name))
}

/// Whether a CLI of either layout would find a sign-in here. `health` starts no CLI and
/// so has no version: what only one of the layouts reads counts too.
pub fn may_be_signed_in(dir: &Path) -> bool {
    ["1.5", "1.6"]
        .into_iter()
        .any(|version| token(dir, Some(version)).is_ok_and(|t| t.is_some()))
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
    fn coexistence_needs_a_version_and_a_readable_matching_token() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let dir = &root.path().join(NATIVE);
        hgl_ai_kit::adaptor::login::private_dir(dir).unwrap();
        for (name, bytes) in [(LEGACY, "old"), (UNIFIED, " "), (SIDECAR, "s")] {
            fs::write(dir.join(name), bytes).unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(token(dir, None).is_err());
        assert_eq!(token(dir, Some("1.10.0")).unwrap(), None);
        assert_eq!(token(dir, Some("1.5.29")).unwrap(), Some(LEGACY));
    }

    #[test]
    fn from_1_6_the_session_file_selects_the_unified_token() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let dir = &root.path().join(NATIVE);
        hgl_ai_kit::adaptor::login::private_dir(dir).unwrap();
        let put = |name: &str| {
            fs::write(dir.join(name), "fixture").unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        };
        let selected = |version| token(dir, Some(version)).unwrap();
        // A sign-in that writes the plain file alone.
        put(LEGACY);
        for version in ["1.5.29", "1.6.0", "1.6.4", "2.0.0"] {
            assert_eq!(selected(version), Some(LEGACY), "{version}");
        }
        // The unified file alone selects nothing.
        put(UNIFIED);
        assert_eq!(selected("1.6.4"), Some(LEGACY));
        fs::remove_file(dir.join(LEGACY)).unwrap();
        assert_eq!(selected("1.6.4"), None);
        // Its content is not read: an empty session file counts.
        put(SIDECAR);
        fs::write(dir.join(SIDECAR), "").unwrap();
        assert_eq!(selected("1.6.4"), Some(UNIFIED));
        assert_eq!(selected("1.5.29"), None);
        // One that is no file of ours stays refused.
        fs::remove_file(dir.join(SIDECAR)).unwrap();
        std::os::unix::fs::symlink(UNIFIED, dir.join(SIDECAR)).unwrap();
        assert!(token(dir, Some("1.6.4")).is_err());
    }

    #[test]
    fn agy_file_login_is_read_in_both_layouts() {
        for name in AGY_TOKEN_FILES {
            let d = tempfile::tempdir().unwrap();
            let agy = d.path().join(NATIVE);
            hgl_ai_kit::adaptor::login::private_dir(&agy).unwrap();
            if name == UNIFIED {
                fs::write(agy.join(SIDECAR), "s").unwrap();
                fs::set_permissions(agy.join(SIDECAR), fs::Permissions::from_mode(0o600)).unwrap();
            }
            let (version, other) = if name == UNIFIED {
                ("1.6.1", "1.5.29")
            } else {
                ("1.5.29", "1.6.1")
            };
            let present = |dir: &Path| token(dir, Some(version)).is_ok_and(|t| t.is_some());
            assert!(!present(&agy));
            fs::write(agy.join(name), " \n").unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(agy.join(name), fs::Permissions::from_mode(0o600)).unwrap();
            assert!(!present(&agy));
            fs::write(agy.join(name), "fixture").unwrap();
            assert!(present(&agy));
            assert!(token(&agy, None).is_err());
            // The plain file alone is also the login of a later CLI.
            let later = (name == LEGACY).then_some(LEGACY);
            assert_eq!(token(&agy, Some(other)).unwrap(), later);
            fs::remove_file(agy.join(name)).unwrap();
            assert!(!present(&agy));
            std::os::unix::fs::symlink("antigravity-oauth-token-unified-session", agy.join(name))
                .unwrap();
            assert!(!present(&agy));
        }
    }
}
