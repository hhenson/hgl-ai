//! Provider credentials are read at launch and never formatted in diagnostics.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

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
                !v.is_empty()
                    && *k != "ANTHROPIC_BASE_URL"
                    && !matches!(
                        *k,
                        "ANTHROPIC_MODEL"
                            | "ANTHROPIC_DEFAULT_OPUS_MODEL"
                            | "ANTHROPIC_DEFAULT_SONNET_MODEL"
                            | "ANTHROPIC_DEFAULT_HAIKU_MODEL"
                            | "CLAUDE_CODE_SUBAGENT_MODEL"
                    )
            })
            .map(|(_, v)| v)
    }
}

#[cfg(unix)]
fn canonical_or_missing(path: &Path) -> Result<PathBuf, &'static str> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("invalid native Claude directory");
    }
    let mut parent = path;
    let mut tail = Vec::new();
    while !parent.exists() {
        tail.push(
            parent
                .file_name()
                .ok_or("invalid native Claude directory")?
                .to_os_string(),
        );
        parent = parent.parent().ok_or("invalid native Claude directory")?;
    }
    let mut result = parent
        .canonicalize()
        .map_err(|_| "invalid native Claude directory")?;
    for part in tail.iter().rev() {
        result.push(part);
    }
    Ok(result)
}

#[cfg(unix)]
fn native_dir() -> Result<PathBuf, &'static str> {
    let path = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|p| !p.is_empty())
                .map(|h| PathBuf::from(h).join(".claude"))
        })
        .ok_or("native Claude directory is unknown")?;
    canonical_or_missing(&path)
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
        if !(key.starts_with("ANTHROPIC_") || key.starts_with("CLAUDE_") || key == "API_TIMEOUT_MS")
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
    let dir =
        std::fs::canonicalize(dir).map_err(|_| "provider Claude config directory is invalid")?;
    if !dir.is_dir() {
        return Err("provider Claude config directory is invalid");
    }
    if actual.starts_with(&dir) {
        return Err("provider env file is inside the provider config directory");
    }
    let native = native_dir()?;
    if native.starts_with(&dir) || dir.starts_with(&native) {
        return Err("provider Claude config directory must be separate");
    }
    Ok(ProviderEnv { values })
}

/// Check a private Claude login directory without following its final symlink.
#[cfg(unix)]
pub fn login_dir(path: &Path, others: &[PathBuf]) -> Result<PathBuf, &'static str> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|_| "cannot inspect login directory")?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
        return Err("login directory must be a private directory owned by the bridge user");
    }
    let dir = path
        .canonicalize()
        .map_err(|_| "cannot inspect login directory")?;
    let native = native_dir()?;
    for other in std::iter::once(&native).chain(others) {
        let other = canonical_or_missing(other)?;
        if other.starts_with(&dir) || dir.starts_with(&other) {
            return Err("login directories must be separate");
        }
    }
    Ok(dir)
}

#[cfg(not(unix))]
pub fn login_dir(_path: &Path, _others: &[PathBuf]) -> Result<PathBuf, &'static str> {
    Err("login directory checks are unsupported on this platform")
}

#[cfg(not(unix))]
pub fn load(_path: &Path, _writable: &[PathBuf]) -> Result<ProviderEnv, &'static str> {
    Err("provider env file checks are unsupported on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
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
        assert!(login_dir(&login, &[]).is_ok());
        assert!(login_dir(&login, &[root.path().to_owned()]).is_err());
        let link = root.path().join("link");
        symlink(&login, &link).unwrap();
        assert!(login_dir(&link, &[]).is_err());
        std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(login_dir(&login, &[]).is_err());
    }

    #[test]
    fn provider_file_checks_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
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
            [
                "fake-token-123456789",
                "private-header",
                state.to_str().unwrap()
            ]
        );
        assert!(load(&path, &[dir.path().to_owned()]).is_err());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(load(&link, &[]).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path, &[]).is_err());
    }
}
