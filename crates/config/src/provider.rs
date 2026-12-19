//! Provider credentials are read at launch and never formatted in diagnostics.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The shortest value treated as a secret (hgl-ai#1129): a shorter one carries no
/// meaningful entropy, and masking its literal corrupts ordinary output — a flag like
/// `CLAUDE_CODE_ATTRIBUTION_HEADER=0` redacted every `0`, session ids included.
/// The bridge's `Masker` refuses values under this length alike.
pub const MIN_SECRET_BYTES: usize = 8;

#[derive(Clone)]
pub struct ProviderEnv {
    values: BTreeMap<String, String>,
}

impl ProviderEnv {
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }
    pub fn config_dir(&self) -> &str {
        &self.values["CLAUDE_CONFIG_DIR"]
    }
    pub fn secrets(&self) -> impl Iterator<Item = &str> {
        self.entries()
            .filter(|(k, v)| {
                v.len() >= MIN_SECRET_BYTES
                    && (k.ends_with("_TOKEN")
                        || k.ends_with("_KEY")
                        || k.ends_with("_SECRET")
                        || k.contains("_HEADER"))
            })
            .map(|(_, v)| v)
    }
}

/// An absolute path without `..`: the one form that resolves alike for the bridge,
/// `seat add` and the installer, whatever their working directory (hgl-ai#2453).
pub fn plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

#[cfg(unix)]
pub fn canonical_or_missing(path: &Path) -> Result<PathBuf, &'static str> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("invalid state directory: use an absolute path without `..`");
    }
    let mut parent = path;
    let mut tail = Vec::new();
    while !parent.exists() {
        tail.push(
            parent
                .file_name()
                .ok_or("invalid state directory: use an absolute path without `..`")?
                .to_os_string(),
        );
        parent = parent
            .parent()
            .ok_or("invalid state directory: use an absolute path without `..`")?;
    }
    let mut result = parent
        .canonicalize()
        .map_err(|_| "invalid state directory: use an absolute path without `..`")?;
    for part in tail.iter().rev() {
        result.push(part);
    }
    Ok(result)
}

#[cfg(unix)]
fn native_dir(runtime: hgl_ai_proto::Runtime) -> Result<PathBuf, &'static str> {
    let home = crate::home().unwrap_or_default();
    let path = crate::AccountPaths::current().runtime_home(&home, runtime);
    canonical_or_missing(&path)
}

/// Read only the configured state path of another endpoint, if available.
/// An unprovisioned or malformed file has no hint and does not block other seats.
#[cfg(unix)]
pub fn state_path_hint(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o600
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 65536 {
        return None;
    }
    let mut found = None;
    for line in std::str::from_utf8(&bytes).ok()?.lines() {
        let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        let Some(("CLAUDE_CONFIG_DIR", value)) = line.split_once('=') else {
            continue;
        };
        if found.is_some() {
            return None;
        }
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('\'') && value.ends_with('\''))
                || (value.starts_with('"') && value.ends_with('"')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        if value.is_empty() {
            return None;
        }
        found = canonical_or_missing(Path::new(value)).ok();
    }
    found
}

/// Open a private regular file without following symlinks; errors do not contain values.
#[cfg(unix)]
pub fn load(path: &Path, writable: &[PathBuf]) -> Result<ProviderEnv, &'static str> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "cannot open provider env file")?;
    let meta = file
        .metadata()
        .map_err(|_| "cannot inspect provider env file")?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o600
    {
        return Err(
            "provider env file must be a regular file owned by the bridge user with mode 0600",
        );
    }
    let actual = std::fs::canonicalize(path).map_err(|_| "cannot inspect provider env path")?;
    let actual_meta = std::fs::metadata(&actual).map_err(|_| "cannot inspect provider env path")?;
    if actual_meta.dev() != meta.dev() || actual_meta.ino() != meta.ino() {
        return Err("provider env path changed while opening");
    }
    for root in writable {
        if std::fs::canonicalize(root).is_ok_and(|r| actual.starts_with(r)) {
            return Err("provider env file is inside a writable grant");
        }
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read provider env file")?;
    if bytes.len() > 65536 {
        return Err("provider env file is too large");
    }
    let content = std::str::from_utf8(&bytes).map_err(|_| "provider env file is not UTF-8")?;
    let mut values = BTreeMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line.split_once('=').ok_or("invalid provider env entry")?;
        if key == "CLAUDE_CODE_OAUTH_TOKEN"
            || !(key.starts_with("ANTHROPIC_")
                || key.starts_with("CLAUDE_")
                || key == "API_TIMEOUT_MS")
            || !key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err("provider env key is not allowed");
        }
        let value = value.trim();
        let quoted = value.len() >= 2
            && ((value.starts_with('\'') && value.ends_with('\''))
                || (value.starts_with('"') && value.ends_with('"')));
        let value = if quoted {
            &value[1..value.len() - 1]
        } else {
            value
        };
        if value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
            || values.insert(key.to_owned(), value.to_owned()).is_some()
        {
            return Err("invalid or duplicate provider env entry");
        }
    }
    if values
        .get("ANTHROPIC_BASE_URL")
        .is_none_or(String::is_empty)
    {
        return Err("provider base URL is missing");
    }
    let token = values
        .get("ANTHROPIC_AUTH_TOKEN")
        .or_else(|| values.get("ANTHROPIC_API_KEY"))
        .ok_or("provider token is missing")?;
    if token.len() < 16
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+=-".contains(&b))
    {
        return Err("provider token has invalid format");
    }
    let dir = values
        .get("CLAUDE_CONFIG_DIR")
        .ok_or("provider Claude config directory is missing")?;
    if dir.is_empty() {
        return Err("provider Claude config directory is invalid");
    }
    let dir = login_dir(hgl_ai_proto::Runtime::Claude, Path::new(dir), &[])?;
    if actual.starts_with(&dir) {
        return Err("provider env file is inside the provider config directory");
    }
    for root in writable {
        if let Ok(root) = canonical_or_missing(root)
            && (dir.starts_with(&root) || root.starts_with(&dir))
        {
            return Err("provider config directory overlaps a writable grant");
        }
    }
    let canonical = dir
        .to_str()
        .ok_or("provider config directory is not UTF-8")?;
    values.insert("CLAUDE_CONFIG_DIR".into(), canonical.into());
    Ok(ProviderEnv { values })
}

/// One Claude OAuth token read from a private file (hgl-ai#1260). The value is never
/// formatted: `Debug` prints a placeholder and errors carry fixed text.
#[derive(Clone)]
pub struct OauthToken(String);

impl OauthToken {
    pub const ENV: &'static str = "CLAUDE_CODE_OAUTH_TOKEN";
    pub fn value(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for OauthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OauthToken(..)")
    }
}

/// Open a private regular file without following symlinks and read one OAuth token
/// from it: owned by the bridge user, mode 0600, outside every writable grant. The
/// file holds the token alone, with an optional trailing newline.
#[cfg(unix)]
pub fn load_oauth_token(path: &Path, writable: &[PathBuf]) -> Result<OauthToken, &'static str> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "cannot open OAuth token file")?;
    let meta = file
        .metadata()
        .map_err(|_| "cannot inspect OAuth token file")?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o600
    {
        return Err(
            "OAuth token file must be a regular file owned by the bridge user with mode 0600",
        );
    }
    let actual = std::fs::canonicalize(path).map_err(|_| "cannot inspect OAuth token path")?;
    let actual_meta = std::fs::metadata(&actual).map_err(|_| "cannot inspect OAuth token path")?;
    if actual_meta.dev() != meta.dev() || actual_meta.ino() != meta.ino() {
        return Err("OAuth token path changed while opening");
    }
    for root in writable {
        if std::fs::canonicalize(root).is_ok_and(|r| actual.starts_with(r)) {
            return Err("OAuth token file is inside a writable grant");
        }
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read OAuth token file")?;
    if bytes.len() > 4096 {
        return Err("OAuth token file is too large");
    }
    let content = std::str::from_utf8(&bytes).map_err(|_| "OAuth token file is not UTF-8")?;
    let token = content
        .strip_suffix("\r\n")
        .or_else(|| content.strip_suffix('\n'))
        .unwrap_or(content);
    if token.len() < MIN_OAUTH_TOKEN_BYTES
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+=-".contains(&b))
    {
        return Err("OAuth token has invalid format");
    }
    Ok(OauthToken(token.to_owned()))
}

#[cfg(not(unix))]
pub fn load_oauth_token(_path: &Path, _writable: &[PathBuf]) -> Result<OauthToken, &'static str> {
    Err("OAuth token file checks are unsupported on this platform")
}

/// The shortest accepted OAuth token; real ones are far longer.
const MIN_OAUTH_TOKEN_BYTES: usize = 16;

#[cfg(unix)]
fn private_directory(meta: &std::fs::Metadata, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_dir() && meta.uid() == uid && meta.mode() & 0o7777 == 0o700
}

/// Check a private login directory of `runtime` without following its final symlink.
/// It stays apart from the runtime's native directory and from `others`.
#[cfg(unix)]
pub fn login_dir(
    runtime: hgl_ai_proto::Runtime,
    path: &Path,
    others: &[PathBuf],
) -> Result<PathBuf, &'static str> {
    // The same path rule as every other profile's directory: a relative path or `..`
    // would resolve differently for the bridge and for `seat add` (hgl-ai#2453).
    if !plain_absolute(path) {
        return Err("login directory must be an absolute path without `..`");
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| "cannot inspect login directory")?;
    // SAFETY: geteuid has no preconditions.
    if !private_directory(&meta, unsafe { libc::geteuid() }) {
        return Err("login directory must be a private directory owned by the bridge user");
    }
    let dir = path
        .canonicalize()
        .map_err(|_| "cannot inspect login directory")?;
    let native = native_dir(runtime)?;
    for other in std::iter::once(&native).chain(others) {
        let other = canonical_or_missing(other)?;
        if other.starts_with(&dir) || dir.starts_with(&other) {
            return Err("login directories must be separate");
        }
    }
    Ok(dir)
}

#[cfg(not(unix))]
pub fn login_dir(
    _runtime: hgl_ai_proto::Runtime,
    _path: &Path,
    _others: &[PathBuf],
) -> Result<PathBuf, &'static str> {
    Err("login directory checks are unsupported on this platform")
}

#[cfg(not(unix))]
pub fn load(_path: &Path, _writable: &[PathBuf]) -> Result<ProviderEnv, &'static str> {
    Err("provider env file checks are unsupported on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use hgl_ai_proto::Runtime::Claude;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn provider_rejects_fifo_empty_and_non_directory_state() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c is a valid NUL-terminated path and mode is valid.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(load(&fifo, &[]).is_err());
        let env = root.path().join("endpoint.env");
        for state in [String::new(), env.display().to_string()] {
            std::fs::write(&env, format!("ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={state}\n")).unwrap();
            std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(load(&env, &[]).is_err());
        }
    }

    #[test]
    fn login_rejects_symlinks_modes_and_overlaps() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("login");
        std::fs::create_dir(&login).unwrap();
        std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(login_dir(Claude, &login, &[]).is_ok());
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&login).unwrap();
        assert!(!private_directory(&meta, meta.uid().wrapping_add(1)));
        assert!(login_dir(Claude, &login, &[root.path().to_owned()]).is_err());
        let link = root.path().join("link");
        symlink(&login, &link).unwrap();
        assert!(login_dir(Claude, &link, &[]).is_err());
        std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(login_dir(Claude, &login, &[]).is_err());
    }

    #[test]
    fn other_endpoint_state_hint_does_not_require_a_usable_profile() {
        let root = tempfile::tempdir().unwrap();
        let env = root.path().join("endpoint.env");
        let missing = root.path().join("not-yet-created");
        std::fs::write(
            &env,
            format!("export CLAUDE_CONFIG_DIR='{}'\n", missing.display()),
        )
        .unwrap();
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&env, &[]).is_err());
        assert_eq!(
            state_path_hint(&env),
            Some(root.path().canonicalize().unwrap().join("not-yet-created"))
        );
        assert!(state_path_hint(&root.path().join("missing.env")).is_none());
    }

    #[test]
    fn endpoint_requires_private_unlinked_state_outside_writable_grants() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env = root.path().join("endpoint.env");
        let write = |dir: &Path, extra: &str| {
            std::fs::write(&env, format!("ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={}\n{extra}", dir.display())).unwrap();
            std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        write(&state, "");
        assert!(load(&env, &[]).is_ok());
        assert!(load(&env, std::slice::from_ref(&state)).is_err());
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(load(&env, &[]).is_err());
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("alias");
        symlink(&state, &link).unwrap();
        write(&link, "");
        assert!(load(&env, &[]).is_err());
        write(&state, "CLAUDE_CODE_OAUTH_TOKEN=fixture-oauth-token\n");
        assert!(load(&env, &[]).is_err());
    }

    /// hgl-ai#1129: a one-character flag value with a secret-shaped key
    /// (`CLAUDE_CODE_ATTRIBUTION_HEADER=0`) is not a credential and must not reach the
    /// bridge's masker, where it would redact every `0` in the turn's output.
    #[test]
    fn short_secret_shaped_values_are_not_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("provider.env");
        std::fs::write(
            &path,
            format!(
                "ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CODE_ATTRIBUTION_HEADER=0\nCLAUDE_CUSTOM_HEADER_KEY=short7c\nCLAUDE_CONFIG_DIR={}\n",
                state.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load(&path, &[]).expect("a short flag value loads");
        assert_eq!(
            loaded.secrets().collect::<Vec<_>>(),
            ["fake-token-123456789"],
            "values under {MIN_SECRET_BYTES} bytes are not secrets"
        );
    }

    #[test]
    fn provider_file_checks_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("provider.env");
        let contents = format!(
            "ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nANTHROPIC_CUSTOM_HEADERS=private-header\nANTHROPIC_MODEL=model\nCLAUDE_CONFIG_DIR={}\n",
            state.display()
        );
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load(&path, &[]).ok().unwrap();
        assert!(
            loaded
                .entries()
                .any(|(k, v)| k == "ANTHROPIC_AUTH_TOKEN" && v == "fake-token-123456789")
        );
        assert_eq!(
            loaded.secrets().collect::<Vec<_>>(),
            ["fake-token-123456789", "private-header"]
        );
        assert!(load(&path, &[dir.path().to_owned()]).is_err());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(load(&link, &[]).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path, &[]).is_err());
    }

    fn token_file(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        if path.exists() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn oauth_token_file_accepts_a_private_file_and_trims_one_newline() {
        let root = tempfile::tempdir().unwrap();
        for body in [
            "sk-fixture-oauth-0123456789",
            "sk-fixture-oauth-0123456789\n",
        ] {
            let path = token_file(root.path(), "t", body, 0o600);
            let token = load_oauth_token(&path, &[]).unwrap();
            assert_eq!(token.value(), "sk-fixture-oauth-0123456789");
            assert_eq!(format!("{token:?}"), "OauthToken(..)");
        }
    }

    #[test]
    fn oauth_token_file_rejects_bad_modes_links_grants_and_contents() {
        let root = tempfile::tempdir().unwrap();
        let good = "sk-fixture-oauth-0123456789";
        for mode in [0o644, 0o640, 0o400, 0o700] {
            let path = token_file(root.path(), "m", good, mode);
            assert!(load_oauth_token(&path, &[]).is_err(), "mode {mode:o}");
        }
        let path = token_file(root.path(), "ok", good, 0o600);
        let link = root.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(load_oauth_token(&link, &[]).is_err());
        assert!(load_oauth_token(&root.path().join("absent"), &[]).is_err());
        assert_eq!(
            load_oauth_token(&path, &[root.path().to_owned()]).unwrap_err(),
            "OAuth token file is inside a writable grant"
        );
        for body in [
            "",
            "\n",
            "short",
            "sk-fixture-oauth-0123456789\nsecond-line-0123456789",
            "sk-fixture oauth-0123456789",
            "sk-fixture-oauth-0123456789\n\n",
        ] {
            let path = token_file(root.path(), "b", body, 0o600);
            assert!(load_oauth_token(&path, &[]).is_err(), "{body:?}");
        }
        let path = token_file(root.path(), "big", &"a".repeat(5000), 0o600);
        assert!(load_oauth_token(&path, &[]).is_err());
    }

    #[test]
    fn oauth_token_errors_never_carry_the_value() {
        let root = tempfile::tempdir().unwrap();
        let secret = "sk-fixture oauth-0123456789";
        let path = token_file(root.path(), "b", secret, 0o600);
        let why = load_oauth_token(&path, &[]).unwrap_err();
        assert!(!why.contains("fixture"));
        let path = token_file(root.path(), "w", secret, 0o644);
        assert!(
            !load_oauth_token(&path, &[])
                .unwrap_err()
                .contains("fixture")
        );
    }
}
