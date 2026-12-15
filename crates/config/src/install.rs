//! Host-wide service identities owned by the administrator.

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use serde::Deserialize;

use crate::{CommitIdentity, ConfigError, Result};

const EXAMPLE: &str = include_str!("../examples/install.toml");

/// Set on a test fixture's command: [`InstallProfile::load`] returns the bundled profile.
/// A release-profile build ignores it, whatever its features.
#[cfg(feature = "test-profile")]
pub const TEST_BUNDLED_PROFILE: &str = "HGL_AI_TEST_BUNDLED_PROFILE";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub user: String,
    pub home: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallProfile {
    pub service_namespace: String,
    /// XDG roots relative to each dedicated account's registered home.
    #[serde(default)]
    pub target_paths: TargetPaths,
    #[serde(default)]
    pub previous_service_namespaces: Vec<String>,
    pub linux_server: Account,
    pub macos_server: Account,
    pub macos_bridge: Account,
    pub macos_builder: Account,
    pub lander_user: String,
    pub bridge_git: CommitIdentity,
    pub builder_git: CommitIdentity,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TargetPaths {
    pub config_home: Option<PathBuf>,
    pub data_home: Option<PathBuf>,
}

impl TargetPaths {
    pub fn for_home(&self, home: &Path) -> crate::AccountPaths {
        crate::AccountPaths::capture(|key| {
            let path = match key {
                "XDG_CONFIG_HOME" => self.config_home.as_ref()?,
                "XDG_DATA_HOME" => self.data_home.as_ref()?,
                _ => return None,
            };
            Some(home.join(path).into_os_string())
        })
    }
}

pub fn account_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
}

fn namespace(name: &str) -> bool {
    name.len() <= 128
        && name.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphanumeric())
                && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

impl InstallProfile {
    pub fn legacy() -> &'static Self {
        static PROFILE: LazyLock<InstallProfile> = LazyLock::new(|| {
            let profile: InstallProfile = toml::from_str(EXAMPLE).expect("bundled install profile");
            profile.validate().expect("valid bundled install profile");
            profile
        });
        &PROFILE
    }

    pub fn namespaces(&self) -> impl Iterator<Item = &str> {
        let mut names = vec![self.service_namespace.as_str()];
        for name in self
            .previous_service_namespaces
            .iter()
            .map(String::as_str)
            .chain([Self::legacy().service_namespace.as_str()])
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names.into_iter()
    }

    pub fn load() -> Result<Self> {
        // Test builds only: a fixture's binary reads no host profile, which a sandbox that
        // leaves root unmapped cannot pass the ownership check on (hgl-ai#1871).
        #[cfg(test_profile_override)]
        if std::env::var_os(TEST_BUNDLED_PROFILE).is_some() {
            return Ok(Self::legacy().clone());
        }
        // On macOS /etc is an OS symlink to /private/etc.
        let base = if cfg!(target_os = "macos") {
            "/private/etc"
        } else {
            "/etc"
        };
        Self::load_at(Path::new(base))
    }

    fn load_at(base: &Path) -> Result<Self> {
        let path = base.join("hgl-ai/install.toml");
        if !trusted_profile_path(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })? {
            return Ok(Self::legacy().clone());
        }
        let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        let profile: Self =
            toml::from_str(&text).map_err(|source| ConfigError::Parse { path, source })?;
        profile.validate()?;
        Ok(profile)
    }

    pub fn validate(&self) -> Result<()> {
        if !namespace(&self.service_namespace)
            || !self
                .previous_service_namespaces
                .iter()
                .all(|n| namespace(n))
        {
            return Err(ConfigError::Invalid(
                "invalid launchd service namespace in install.toml".into(),
            ));
        }
        for dir in self
            .target_paths
            .config_home
            .iter()
            .chain(&self.target_paths.data_home)
        {
            if dir.as_os_str().is_empty()
                || !dir.components().all(|c| matches!(c, Component::Normal(_)))
                || !dir.to_str().is_some_and(|s| !s.contains(char::is_control))
            {
                return Err(ConfigError::Invalid(
                    "target_paths must be directories relative to the role home".into(),
                ));
            }
        }
        for (role, account) in [
            ("linux_server", &self.linux_server),
            ("macos_server", &self.macos_server),
            ("macos_bridge", &self.macos_bridge),
            ("macos_builder", &self.macos_builder),
        ] {
            if !account_name(&account.user)
                || account.user == "root"
                || !account_home(&account.home)
            {
                return Err(ConfigError::Invalid(format!(
                    "invalid install.toml {role} account or home"
                )));
            }
        }
        if !account_name(&self.lander_user) || self.lander_user == "root" {
            return Err(ConfigError::Invalid(
                "invalid install.toml lander_user".into(),
            ));
        }
        self.bridge_git
            .validate("bridge_git")
            .map_err(ConfigError::Invalid)?;
        self.builder_git
            .validate("builder_git")
            .map_err(ConfigError::Invalid)?;
        Ok(())
    }
}

pub fn account_home(home: &Path) -> bool {
    home.is_absolute()
        && home.file_name().is_some()
        && home
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && home.to_str().is_some_and(|s| !s.contains(char::is_control))
}

#[cfg(unix)]
fn trusted_owner_and_mode(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o022 == 0
}

fn trusted_profile_path(path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        let last = current == path;
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        #[cfg(unix)]
        let unsafe_owner_or_mode = !trusted_owner_and_mode(meta.uid(), meta.mode());
        #[cfg(not(unix))]
        let unsafe_owner_or_mode = true;
        if unsafe_owner_or_mode || (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} must be root-owned and protected from writes by other accounts",
                    current.display()
                ),
            ));
        }
    }
    Ok(true)
}

impl CommitIdentity {
    /// Per-command Git author and committer configuration for local commits.
    pub fn git_commit_config(&self) -> [String; 10] {
        [
            "-c".into(),
            format!("author.name={}", self.name),
            "-c".into(),
            format!("author.email={}", self.email),
            "-c".into(),
            format!("committer.name={}", self.name),
            "-c".into(),
            format!("committer.email={}", self.email),
            "-c".into(),
            "commit.gpgsign=false".into(),
        ]
    }

    pub fn git_author_env(&self) -> [(&str, &std::ffi::OsStr); 4] {
        use std::ffi::OsStr;
        [
            ("GIT_AUTHOR_NAME", OsStr::new(&self.name)),
            ("GIT_AUTHOR_EMAIL", OsStr::new(&self.email)),
            ("GIT_COMMITTER_NAME", OsStr::new(&self.name)),
            ("GIT_COMMITTER_EMAIL", OsStr::new(&self.email)),
        ]
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn even_the_root_directory_requires_a_protected_root_owner() {
        use super::trusted_owner_and_mode;
        assert!(trusted_owner_and_mode(0, 0o40755));
        assert!(!trusted_owner_and_mode(1000, 0o40755));
        assert!(!trusted_owner_and_mode(65534, 0o40755));
        assert!(!trusted_owner_and_mode(0, 0o40775));
        assert!(!trusted_owner_and_mode(0, 0o40757));
    }

    #[cfg(unix)]
    #[test]
    fn an_absent_profile_below_an_untrusted_directory_cannot_select_defaults() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let base = tempfile::tempdir().unwrap();
        // Exercise a real non-root owner when possible, unsafe mode when run as root.
        if base.path().metadata().unwrap().uid() == 0 {
            std::fs::set_permissions(base.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
        }
        assert!(matches!(
            super::InstallProfile::load_at(base.path()),
            Err(super::ConfigError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }

    /// hgl-ai#1871: `--all-features` selects the feature in a release build too. The
    /// recipe's `release-profile-override-integration` step runs this there.
    #[cfg(feature = "test-profile")]
    #[test]
    fn test_profile_override_is_compiled_only_into_dev_builds() {
        assert_eq!(cfg!(test_profile_override), cfg!(debug_assertions));
    }
}
