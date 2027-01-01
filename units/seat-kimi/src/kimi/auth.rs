//! Kimi saved OAuth file login checks: moved from v2 `crates/usage/src/kimi.rs`
//! and `crates/usage/src/auth.rs`, with single-native-login safety checks
//! following `seat-agy`.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use hgl_ai_kit::adaptor::login::LoginError;
use serde::Deserialize;

/// Kimi CLI's native state directory under `$HOME`.
pub const NATIVE: &str = ".kimi-code";
/// The CLI's provider configuration file under [`NATIVE`].
pub const CONFIG_FILE: &str = "config.toml";
/// The CLI's credentials subdirectory under [`NATIVE`].
pub const CREDENTIALS_DIR: &str = "credentials";
/// The managed provider profile name Kimi's CLI writes by default.
pub const DEFAULT_MANAGED: &str = "managed:kimi-code";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OAuth {
    pub storage: String,
    pub key: String,
    #[serde(alias = "oauthHost")]
    pub oauth_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Provider {
    pub base_url: Option<String>,
    pub oauth: OAuth,
}

#[derive(Deserialize)]
struct Config {
    providers: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Credential {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
}

impl Credential {
    pub fn signed_in(&self) -> bool {
        !self.access_token.trim().is_empty() || !self.refresh_token.trim().is_empty()
    }
}

/// Check the native `.kimi-code` directory without following even a dangling link.
pub fn check_dirs(dir: &Path) -> Result<(), LoginError> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    match dir.symlink_metadata() {
        Ok(m) if m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0 => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(LoginError::Missing(dir.into())),
        _ => Err(LoginError::Unusable("unsafe native login")),
    }
}

/// `others`: the permissions of group and others that make the file unsafe.
fn safe_regular_or_missing(path: &Path, uid: u32, others: u32) -> bool {
    match path.symlink_metadata() {
        Ok(m) => m.is_file() && m.uid() == uid && m.nlink() == 1 && m.mode() & others == 0,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

fn safe_dir_or_missing(path: &Path, uid: u32) -> bool {
    match path.symlink_metadata() {
        Ok(m) => m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Check that the native `.kimi-code` directory, its `config.toml` and its
/// `credentials/` directory are this user's, that no one else can write them or
/// read a credential, and that none of them is a link.
pub fn safe_login(dir: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if check_dirs(dir).is_err()
        || !safe_regular_or_missing(&dir.join(CONFIG_FILE), uid, 0o022)
        || !safe_dir_or_missing(&dir.join(CREDENTIALS_DIR), uid)
    {
        return false;
    }
    let creds = dir.join(CREDENTIALS_DIR);
    if let Ok(entries) = std::fs::read_dir(&creds) {
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json")
                && !safe_regular_or_missing(&path, uid, 0o077)
            {
                return false;
            }
        }
    }
    true
}

/// Validate the credential filename derived from `provider.oauth.key`.
pub fn credential_file_name(provider: &Provider) -> Option<String> {
    let key = provider
        .oauth
        .key
        .strip_prefix("oauth/")
        .unwrap_or(&provider.oauth.key);
    // `kimi-code` is the credential scope the Kimi CLI stores file logins
    // under, also for a scope-specific key when signing in to another region.
    if provider.oauth.storage != "file"
        || !key.starts_with("kimi-code")
        || key.len() > 128
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some(format!("{key}.json"))
}

/// Whether `config` reads as a `config.toml` at all, with or without a login.
pub fn is_config(config: &[u8]) -> bool {
    std::str::from_utf8(config).is_ok_and(|text| text.parse::<toml::Table>().is_ok())
}

/// The managed provider of a `config.toml`.
pub fn provider(config: &[u8], managed: &str) -> Option<Provider> {
    let mut config: Config = toml::from_str(std::str::from_utf8(config).ok()?).ok()?;
    config.providers.remove(managed)?.try_into().ok()
}

/// Parse `config.toml` and load the referenced credential file through `read`.
pub fn parse_oauth(
    config: &[u8],
    read: impl FnOnce(&str) -> Option<Vec<u8>>,
    managed: &str,
) -> Option<(Provider, String, Credential)> {
    let provider = provider(config, managed)?;
    let file = credential_file_name(&provider)?;
    let credential: Credential = serde_json::from_slice(&read(&file)?).ok()?;
    Some((provider, file, credential))
}

/// Validate a private Kimi file login using the caller's directory-relative reader.
pub fn kimi_file_login(
    config: &[u8],
    read: impl FnOnce(&str) -> Option<Vec<u8>>,
    managed: &str,
) -> bool {
    parse_oauth(config, read, managed).is_some_and(|(_, _, c)| c.signed_in())
}

/// Read the saved OAuth provider, credential filename and credential from `home`
/// (the `.kimi-code` directory), refusing symlinks and unsafe permissions.
pub fn saved_oauth(home: &Path, managed: &str) -> Option<(Provider, String, Credential)> {
    if !safe_login(home) {
        return None;
    }
    let config = read(&home.join(CONFIG_FILE))?;
    parse_oauth(
        &config,
        |name| read(&home.join(CREDENTIALS_DIR).join(name)),
        managed,
    )
}

/// Whether `home` (`.kimi-code`) holds a valid signed-in OAuth file login.
pub fn signed_in(home: &Path, managed: &str) -> bool {
    saved_oauth(home, managed).is_some_and(|(_, _, c)| c.signed_in())
}

/// The active credential filename (`kimi-code*.json`) under `dir` (`.kimi-code`),
/// or `None` when signed out. Errors on an unsafe native directory.
pub fn active(dir: &Path, managed: &str) -> io::Result<Option<String>> {
    if !safe_login(dir) {
        return Err(io::Error::other("unsafe native login"));
    }
    Ok(saved_oauth(dir, managed)
        .filter(|(_, _, c)| c.signed_in())
        .map(|(_, file, _)| file))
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
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn kimi_file_login_accepts_private_oauth_and_rejects_bad_keys() {
        let cfg = br#"
[providers."managed:kimi-code".oauth]
storage = "file"
key = "oauth/kimi-code-env-1234"
"#;
        assert!(kimi_file_login(
            cfg,
            |name| {
                assert_eq!(name, "kimi-code-env-1234.json");
                Some(br#"{"refresh_token":"fixture"}"#.to_vec())
            },
            DEFAULT_MANAGED,
        ));
        assert!(!kimi_file_login(
            cfg,
            |_| Some(br#"{"access_token":"  "}"#.to_vec()),
            DEFAULT_MANAGED,
        ));
        let bad = br#"
[providers."managed:kimi-code".oauth]
storage = "file"
key = "oauth/../kimi-code"
"#;
        assert!(!kimi_file_login(
            bad,
            |_| Some(br#"{"access_token":"fixture"}"#.to_vec()),
            DEFAULT_MANAGED,
        ));
    }

    #[test]
    fn unsafe_symlinks_and_group_writable_files_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let kimi = d.path().join(NATIVE);
        let creds = kimi.join(CREDENTIALS_DIR);
        hgl_ai_kit::adaptor::login::private_dir(&creds).unwrap();
        let cfg = kimi.join(CONFIG_FILE);
        fs::write(
            &cfg,
            "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\nkey = \"oauth/kimi-code\"\n",
        )
        .unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let cred = creds.join("kimi-code.json");
        fs::write(&cred, r#"{"access_token":"fixture"}"#).unwrap();
        fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            active(&kimi, DEFAULT_MANAGED).unwrap().as_deref(),
            Some("kimi-code.json")
        );

        fs::set_permissions(&cred, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!safe_login(&kimi));
        assert!(active(&kimi, DEFAULT_MANAGED).is_err());
        fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(safe_login(&kimi));

        fs::remove_file(&cred).unwrap();
        std::os::unix::fs::symlink(&cfg, &cred).unwrap();
        assert!(!safe_login(&kimi));
        assert!(active(&kimi, DEFAULT_MANAGED).is_err());
    }
}
