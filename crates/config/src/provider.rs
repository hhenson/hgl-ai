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
    pub fn config_dir(&self) -> &str {
        &self.values["CLAUDE_CONFIG_DIR"]
    }
    pub fn secrets(&self) -> impl Iterator<Item = &str> {
        self.entries()
            .filter(|(k, _)| k.ends_with("_TOKEN") || k.ends_with("_KEY"))
            .map(|(_, v)| v)
    }
}

/// Open a private regular file without following symlinks; errors do not contain values.
#[cfg(unix)]
pub fn load(path: &Path, writable: &[PathBuf]) -> Result<ProviderEnv, &'static str> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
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
    let dir =
        std::fs::canonicalize(dir).map_err(|_| "provider Claude config directory is invalid")?;
    if actual.starts_with(&dir) {
        return Err("provider env file is inside the provider config directory");
    }
    let native = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")));
    if native
        .and_then(|p| std::fs::canonicalize(p).ok())
        .is_some_and(|p| p == dir)
    {
        return Err("provider Claude config directory must be separate");
    }
    Ok(ProviderEnv { values })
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
    fn provider_file_checks_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = dir.path().join("provider.env");
        let contents = format!(
            "ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={}\n",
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
            ["fake-token-123456789"]
        );
        assert!(load(&path, &[dir.path().to_owned()]).is_err());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(load(&link, &[]).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path, &[]).is_err());
    }
}
