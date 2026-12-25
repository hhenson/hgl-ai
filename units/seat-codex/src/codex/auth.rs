//! Read-only credential preflight: the `codex` part of v2's `ProbeCredentials`
//! (`crates/usage/src/auth.rs`) for a login's directory. Never start a CLI or request
//! access to a keyring to discover whether a login exists.
//!
//! A run is always under a login: only that directory's saved login counts, never a
//! credential in the adaptor's environment (v2 `ProbeCredentials::login`).

use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use serde_json::Value;

/// Whether the login's directory holds a saved Codex login.
pub fn present(dir: &Path) -> std::io::Result<bool> {
    let bytes = match read(&dir.join("auth.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(token(&v["OPENAI_API_KEY"])
        || token(&v["tokens"]["access_token"])
        || token(&v["tokens"]["refresh_token"]))
}

fn token(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}

/// The largest small file [`read`] accepts, in bytes.
pub(crate) const LIMIT: u64 = 256 * 1024;

/// Read-only inspection of `<dir>/auth.json` for `health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// `auth.json` is a private regular file owned by this user with a non-blank token.
    SignedIn,
    /// `auth.json` is absent.
    Missing,
    /// `auth.json` is safe and parses as a JSON object, but holds no non-blank token.
    Unsigned,
    /// `auth.json` is a symlink, not a regular file, not owned by this user, or accessible
    /// to group or others.
    Unsafe { detail: String, fix: String },
    /// `auth.json` cannot be inspected, opened, or read, or exceeds [`LIMIT`].
    Unreadable(String),
    /// `auth.json` does not parse as a JSON object.
    Malformed(String),
}

/// Inspect `<dir>/auth.json` without spawning the CLI, touching a keyring, or following
/// symlinks.
pub fn inspect(dir: &Path) -> Status {
    let path = dir.join("auth.json");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Status::Missing,
        Err(e) => return Status::Unreadable(format!("cannot inspect auth.json: {e}")),
    };
    if meta.file_type().is_symlink() {
        return Status::Unsafe {
            detail: "auth.json is a symlink".into(),
            fix: "remove the symlink and sign in again with seat-codex login".into(),
        };
    }
    if !meta.is_file() {
        return Status::Unsafe {
            detail: "auth.json is not a regular file".into(),
            fix: "remove the invalid auth.json and sign in again with seat-codex login".into(),
        };
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Status::Unsafe {
            detail: "auth.json is not owned by this user".into(),
            fix: "fix ownership and set mode 0600 on auth.json".into(),
        };
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Status::Unsafe {
            detail: format!("auth.json is accessible to group or others (mode {mode:04o})"),
            fix: "chmod 600 on auth.json".into(),
        };
    }
    if meta.len() > LIMIT {
        return Status::Unreadable(format!("auth.json exceeds {LIMIT} bytes"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) => return Status::Unreadable(format!("cannot read auth.json: {e}")),
    };
    let fmeta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return Status::Unreadable(format!("cannot inspect open auth.json: {e}")),
    };
    if !fmeta.is_file() || fmeta.uid() != uid || fmeta.mode() & 0o077 != 0 {
        return Status::Unsafe {
            detail: "auth.json changed to an unsafe file".into(),
            fix: "ensure auth.json is a regular file owned by this user with mode 0600".into(),
        };
    }
    if fmeta.len() > LIMIT {
        return Status::Unreadable(format!("auth.json exceeds {LIMIT} bytes"));
    }
    let mut bytes = Vec::new();
    if let Err(e) = file.take(LIMIT + 1).read_to_end(&mut bytes) {
        return Status::Unreadable(format!("cannot read auth.json: {e}"));
    }
    if bytes.len() as u64 > LIMIT {
        return Status::Unreadable(format!("auth.json exceeds {LIMIT} bytes"));
    }
    let v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return Status::Malformed(format!("auth.json is not valid JSON: {e}")),
    };
    if !v.is_object() {
        return Status::Malformed("auth.json is not a JSON object".into());
    }
    if token(&v["OPENAI_API_KEY"])
        || token(&v["tokens"]["access_token"])
        || token(&v["tokens"]["refresh_token"])
    {
        Status::SignedIn
    } else {
        Status::Unsigned
    }
}

pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(std::io::Error::other("expected a small regular file"));
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(std::io::Error::other("file too long"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// v2's `checks_configured_credentials_and_rechecks_files_after_logout`, the codex
    /// case, and `a_codex_login_reads_only_its_own_directory` for Codex: a login is its
    /// own directory's file, read afresh at each check.
    #[test]
    fn a_login_is_its_directorys_saved_credentials() {
        let d = tempfile::tempdir().unwrap();
        assert!(!present(d.path()).unwrap());
        let path = d.path().join("auth.json");
        fs::write(&path, r#"{"tokens":{"access_token":"  "}}"#).unwrap();
        assert!(!present(d.path()).unwrap(), "a blank token is none");
        fs::write(&path, r#"{"tokens":{"refresh_token":"fixture"}}"#).unwrap();
        assert!(present(d.path()).unwrap());
        fs::write(&path, r#"{"OPENAI_API_KEY":"fixture"}"#).unwrap();
        assert!(present(d.path()).unwrap());
        fs::remove_file(&path).unwrap();
        assert!(!present(d.path()).unwrap());
        fs::write(&path, "not json").unwrap();
        assert!(!present(d.path()).unwrap());
    }
}
