//! Read-only credential preflight: the `claude` part of v2's `ProbeCredentials`
//! (`crates/usage/src/auth.rs`) for a login's directory. Never start a CLI or request
//! access to a keyring to discover whether a login exists.
//!
//! A run is always under a login: only that directory's saved login counts, never a
//! credential in the adaptor's environment (v2 `ProbeCredentials::login`).

use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use serde_json::Value;

/// The CLI's saved login in its configuration directory.
pub(super) const FILE: &str = ".credentials.json";

/// Whether the login's directory holds a saved Claude login.
pub fn present(dir: &Path) -> bool {
    let v = json(&dir.join(FILE));
    token(&v["claudeAiOauth"]["accessToken"]) || token(&v["claudeAiOauth"]["refreshToken"])
}

fn token(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}

fn json(path: &Path) -> Value {
    read(path)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

pub(crate) fn read(path: &Path) -> Option<Vec<u8>> {
    read_with(path, 0)
}

/// [`read`] with more flags of open(2).
pub(super) fn read_with(path: &Path, flags: i32) -> Option<Vec<u8>> {
    const LIMIT: u64 = 256 * 1024;
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | flags);
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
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

    /// v2's `checks_configured_credentials_and_rechecks_files_after_logout`, the claude
    /// case, and `a_codex_login_reads_only_its_own_directory` for Claude: a login is its
    /// own directory's file, read afresh at each check.
    #[test]
    fn a_login_is_its_directorys_saved_credentials() {
        let d = tempfile::tempdir().unwrap();
        assert!(!present(d.path()));
        let path = d.path().join(".credentials.json");
        fs::write(&path, r#"{"claudeAiOauth":{"accessToken":"  "}}"#).unwrap();
        assert!(!present(d.path()), "a blank token is none");
        fs::write(&path, r#"{"claudeAiOauth":{"refreshToken":"fixture"}}"#).unwrap();
        assert!(present(d.path()));
        fs::remove_file(&path).unwrap();
        assert!(!present(d.path()));
        fs::write(&path, "not json").unwrap();
        assert!(!present(d.path()));
    }
}
