//! Native CLI and XDG paths for one account. A foreign account starts with no overrides.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use hgl_ai_proto::Runtime;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct RuntimePaths {
    pub home: String,
    pub variable: Option<String>,
    pub skills: String,
}

#[derive(Deserialize)]
struct Defaults {
    config: String,
    data: String,
    cache: String,
    work: String,
    cargo: String,
    rustup: String,
    git: String,
    runtime: BTreeMap<Runtime, RuntimePaths>,
}

static DEFAULTS: LazyLock<Defaults> = LazyLock::new(|| {
    toml::from_str(include_str!("../examples/account-paths.toml")).expect("native account paths")
});

pub fn runtime(rt: Runtime) -> &'static RuntimePaths {
    &DEFAULTS.runtime[&rt]
}

pub fn work_root(home: &Path) -> PathBuf {
    home.join(&DEFAULTS.work)
}

/// Only path settings can enter a service definition.
#[derive(Debug, Clone, Default)]
pub struct AccountPaths {
    overrides: BTreeMap<String, PathBuf>,
}

impl AccountPaths {
    pub fn capture(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let keys = [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "GH_CONFIG_DIR",
            "HGL_AI_USAGE_AGY_HOME",
            "GIT_CONFIG_GLOBAL",
        ];
        let overrides = keys
            .into_iter()
            .chain(
                DEFAULTS
                    .runtime
                    .values()
                    .filter_map(|rt| rt.variable.as_deref()),
            )
            .filter_map(|key| {
                let path = PathBuf::from(var(key)?);
                (!path.as_os_str().is_empty() && (!key.starts_with("XDG_") || path.is_absolute()))
                    .then(|| (key.to_owned(), path))
            })
            .collect();
        Self { overrides }
    }

    pub fn current() -> Self {
        Self::capture(|key| std::env::var_os(key))
    }

    pub fn overrides(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.overrides
            .iter()
            .map(|(key, path)| (key.as_str(), path.as_path()))
    }

    fn path(&self, key: &str, home: &Path, default: &str) -> PathBuf {
        self.overrides
            .get(key)
            .cloned()
            .unwrap_or_else(|| home.join(default))
    }

    pub fn config_home(&self, home: &Path) -> PathBuf {
        self.path("XDG_CONFIG_HOME", home, &DEFAULTS.config)
    }

    pub fn config_dir(&self, home: &Path) -> PathBuf {
        self.config_home(home).join("hgl-ai")
    }

    pub fn data_dir(&self, home: &Path) -> PathBuf {
        self.path("XDG_DATA_HOME", home, &DEFAULTS.data)
            .join("hgl-ai")
    }

    pub fn cache_dir(&self, home: &Path) -> PathBuf {
        self.path("XDG_CACHE_HOME", home, &DEFAULTS.cache)
            .join("hgl-ai")
    }

    pub fn cargo_home(&self, home: &Path) -> PathBuf {
        self.path("CARGO_HOME", home, &DEFAULTS.cargo)
    }

    pub fn rustup_home(&self, home: &Path) -> PathBuf {
        self.path("RUSTUP_HOME", home, &DEFAULTS.rustup)
    }

    pub fn git_config(&self, home: &Path) -> PathBuf {
        self.path("GIT_CONFIG_GLOBAL", home, &DEFAULTS.git)
    }

    pub fn gh_dir(&self, home: &Path) -> PathBuf {
        self.overrides
            .get("GH_CONFIG_DIR")
            .cloned()
            .unwrap_or_else(|| self.config_home(home).join("gh"))
    }

    pub fn runtime_home(&self, home: &Path, rt: Runtime) -> PathBuf {
        let native = runtime(rt);
        native
            .variable
            .as_ref()
            .and_then(|key| self.overrides.get(key))
            .cloned()
            .unwrap_or_else(|| home.join(&native.home))
    }

    pub fn agy_usage(&self, home: &Path) -> PathBuf {
        self.overrides
            .get("HGL_AI_USAGE_AGY_HOME")
            .cloned()
            .unwrap_or_else(|| {
                self.runtime_home(home, Runtime::Agy)
                    .join("antigravity-cli")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_paths_follow_the_account_and_explicit_legacy_paths_survive() {
        let account = AccountPaths::capture(|key| match key {
            "XDG_DATA_HOME" => Some("/fixture/state".into()),
            "XDG_CONFIG_HOME" => Some("relative".into()),
            _ => None,
        });
        let home = Path::new("/fixture/target");
        assert_eq!(
            account.config_home(home),
            AccountPaths::default().config_home(home)
        );
        let path = home.join("alternate/config.toml");
        let cfg = crate::Config::parse_at("host = 'fixture'", &path, &account).unwrap();
        assert_eq!(
            cfg.hub.token_file,
            path.with_file_name("hub.token").display().to_string()
        );
        assert_eq!(cfg.data_dir().unwrap(), Path::new("/fixture/state/hgl-ai"));
        let old = "host = 'fixture'\n[paths]\nwork_root = '~/prior-work'\ndata_dir = '~/prior-data'\n[hub]\nurl = 'nats://fixture.test:4222'\ntoken_file = '~/prior-seat'";
        let cfg = crate::Config::parse_at(old, &path, &account).unwrap();
        assert_eq!(cfg.paths.work_root, "~/prior-work");
        assert_eq!(cfg.paths.data_dir, "~/prior-data");
        assert_eq!(cfg.hub.token_file, "~/prior-seat");
    }
}
