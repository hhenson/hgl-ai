//! Read-only credential preflight: the `claude` part of v2's `ProbeCredentials`
//! (`crates/usage/src/auth.rs`) for a login's directory. Never start a CLI or request
//! access to a keyring to discover whether a login exists.
//!
//! A run is always under a login: only that directory's saved login counts, never a
//! credential in the adaptor's environment (v2 `ProbeCredentials::login`).

use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use hgl_ai_kit::adaptor::stamp::account_fingerprint;
use serde_json::Value;

/// The CLI's saved login in its configuration directory.
pub(super) const FILE: &str = ".credentials.json";
/// The CLI's own settings and notes there.
pub(super) const NOTES: &str = ".claude.json";

/// Whether the login's directory holds a saved Claude login.
pub fn present(dir: &Path) -> bool {
    let v = json(&dir.join(FILE));
    token(&v["claudeAiOauth"]["accessToken"]) || token(&v["claudeAiOauth"]["refreshToken"])
}

fn token(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}

/// The fingerprint of the account that the vendor named to the CLI in `dir`; `None` where
/// it named none (hgl-ai#3835). `claude auth login` and `claude -p /usage` ask the vendor
/// and write its answer there; `claude auth status` only reads it (2.1.354). The ids are
/// the vendor's, so another email address of the account changes nothing.
pub(super) fn account(dir: &Path) -> Option<String> {
    let notes = notes(dir).ok()??;
    let named = notes.get("oauthAccount")?;
    let id = |key: &str| {
        let id = &named[key];
        token(id).then(|| id.as_str().unwrap_or_default().trim().to_owned())
    };
    let (organization, account) = (id("organizationUuid")?, id("accountUuid")?);
    Some(account_fingerprint(&format!("{organization}/{account}")))
}

/// The CLI's notes in `dir`; `None` where there are none. Notes that are there and cannot be
/// read are an error: they may name an account.
pub(super) fn notes(dir: &Path) -> io::Result<Option<serde_json::Map<String, Value>>> {
    const LIMIT: u64 = 16 << 20;
    let path = dir.join(NOTES);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        there => there?,
    };
    read_most(&path, libc::O_NOFOLLOW, LIMIT)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .map(Some)
        .ok_or_else(|| io::Error::other(format!("{NOTES} is there and cannot be read")))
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
    read_most(path, flags, 256 * 1024)
}

fn read_most(path: &Path, flags: i32, limit: u64) -> Option<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NONBLOCK | flags);
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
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

    #[test]
    fn an_account_is_the_vendors_two_ids_and_a_missing_one_is_no_account() {
        let d = tempfile::tempdir().unwrap();
        let named = |text: &str| {
            fs::write(d.path().join(NOTES), text).unwrap();
            account(d.path())
        };
        assert_eq!(account(d.path()), None);
        for none in [
            "not json",
            "{}",
            r#"{"oauthAccount":null}"#,
            r#"{"oauthAccount":{"accountUuid":"a","emailAddress":"x@y"}}"#,
            r#"{"oauthAccount":{"organizationUuid":"o","accountUuid":" "}}"#,
        ] {
            assert_eq!(named(none), None, "{none}");
        }
        let one = named(r#"{"oauthAccount":{"organizationUuid":"o","accountUuid":"a"}}"#);
        assert_eq!(one, Some(account_fingerprint("o/a")));
        let moved =
            r#"{"oauthAccount":{"organizationUuid":"o","accountUuid":"a","emailAddress":"n@y"}}"#;
        assert_eq!(named(moved), one);
        let other = named(r#"{"oauthAccount":{"organizationUuid":"p","accountUuid":"a"}}"#);
        assert!(other.is_some() && other != one);
    }
}
