//! The installing user's environment, captured once so tests can substitute a
//! temporary home.

use std::path::{Component, Path, PathBuf};

use hgl_ai_config::install::InstallProfile;

use crate::sys::System;
use crate::{Result, other};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    MacOs,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }
}

#[derive(Debug, Clone)]
pub struct Env {
    pub install: InstallProfile,
    pub probe_credentials: hgl_ai_usage::auth::ProbeCredentials,
    pub home: PathBuf,
    /// The `config.toml` in use.
    pub config_path: PathBuf,
    /// Process credential for local probes. Installers still inspect installed files.
    pub credential_override: Option<String>,
    pub account_paths: hgl_ai_config::AccountPaths,
    /// `PATH` at install time; the bridge service gets this one.
    pub path_var: String,
    pub os: Os,
    /// `std::env::consts::ARCH`.
    pub arch: String,
    /// The running `hgl-ai` executable.
    pub exe: PathBuf,
    /// Inside a tmux client (`$TMUX` set).
    pub in_tmux: bool,
    /// Linux, when neither `XDG_RUNTIME_DIR` nor `DBUS_SESSION_BUS_ADDRESS` is set (a
    /// plain `sudo -u NAME`): where the user managers' runtime directories are
    /// (`/run/user`), so `systemctl --user` can still reach this user's.
    pub runtime_root: Option<PathBuf>,
}

impl Env {
    /// The real process environment.
    pub fn from_process(config_path: PathBuf) -> Result<Env> {
        Self::with_profile(config_path, InstallProfile::load()?)
    }

    /// [`Env::from_process`] with `install` in place of the host's profile: a fixture
    /// passes the bundled one (hgl-ai#1871).
    pub fn with_profile(config_path: PathBuf, install: InstallProfile) -> Result<Env> {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| other("HOME is not set"))?;
        let account_paths = hgl_ai_config::AccountPaths::current();
        for (key, path) in account_paths.overrides() {
            if !path.to_str().is_some_and(|p| !p.contains(char::is_control)) {
                return Err(other(format!("{key} is not a valid service path")));
            }
        }
        let config_path = std::path::absolute(&config_path).unwrap_or(config_path);
        let exe = std::env::current_exe()
            .map_err(|e| other(format!("locating the hgl-ai executable: {e}")))?;
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        Ok(Env {
            install,
            probe_credentials: hgl_ai_usage::auth::ProbeCredentials::new(Some(&home), |k| {
                std::env::var_os(k)
            }),
            home,
            config_path,
            credential_override: hgl_ai_config::credential_override(),
            account_paths,
            path_var: std::env::var("PATH").unwrap_or_default(),
            os: Os::current(),
            arch: std::env::consts::ARCH.to_string(),
            exe,
            in_tmux: std::env::var_os("TMUX").is_some_and(|t| !t.is_empty()),
            runtime_root: (Os::current() == Os::Linux
                && ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
                    .iter()
                    .all(|v| std::env::var_os(v).is_none_or(|x| x.is_empty())))
            .then(|| PathBuf::from("/run/user")),
        })
    }

    /// Expand a leading `~` against this environment's home.
    pub fn expand(&self, p: &str) -> PathBuf {
        if p == "~" {
            return self.home.clone();
        }
        match p.strip_prefix("~/") {
            Some(rest) => self.home.join(rest),
            None => PathBuf::from(p),
        }
    }

    /// The form stored in `config.toml`: `~/...` under home, else as given.
    pub fn contract(&self, p: &Path) -> String {
        match p.strip_prefix(&self.home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => p.display().to_string(),
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn new_config(&self, host: impl Into<String>) -> hgl_ai_config::Config {
        let mut cfg = hgl_ai_config::Config::new(host);
        cfg.paths.data_dir = self.contract(&self.account_paths.data_dir(&self.home));
        cfg.hub.token_file = self.contract(&self.client_token_path());
        cfg
    }

    pub fn xdg_config_home(&self) -> PathBuf {
        self.account_paths.config_home(&self.home)
    }

    /// Where `client install` keeps the hub token: beside `config.toml`.
    pub fn client_token_path(&self) -> PathBuf {
        self.config_dir().join("hub.token")
    }

    /// The executable user services run: the Homebrew `opt` path when running
    /// from a Cellar, so `brew upgrade` keeps working; else the current one.
    pub fn service_exe(&self, sys: &dyn System) -> PathBuf {
        match brew_opt_path(&self.exe) {
            Some(opt) if sys.exists(&opt) => opt,
            _ => self.exe.clone(),
        }
    }

    /// `PATH` for services and agent sessions: the install-time `PATH` with the
    /// directory of `exe` first, so agents find `hgl-ai`.
    pub fn service_path(&self, exe: &Path) -> String {
        let dir = exe
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        let mut parts: Vec<&str> = self.path_var.split(':').filter(|p| !p.is_empty()).collect();
        if !dir.is_empty() && !parts.contains(&dir.as_str()) {
            parts.insert(0, &dir);
        }
        parts.join(":")
    }
}

/// `<prefix>/Cellar/<name>/<version>/<rest>` → `<prefix>/opt/<name>/<rest>`.
pub fn brew_opt_path(exe: &Path) -> Option<PathBuf> {
    let comps: Vec<Component> = exe.components().collect();
    let i = comps.iter().position(|c| c.as_os_str() == "Cellar")?;
    if comps.len() < i + 4 {
        return None;
    }
    let mut out: PathBuf = comps[..i].iter().collect();
    out.push("opt");
    out.push(comps[i + 1]);
    for c in &comps[i + 3..] {
        out.push(c);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brew_opt() {
        assert_eq!(
            brew_opt_path(Path::new("/opt/homebrew/Cellar/hgl-ai/0.1.0/bin/hgl-ai")),
            Some(PathBuf::from("/opt/homebrew/opt/hgl-ai/bin/hgl-ai"))
        );
        assert_eq!(brew_opt_path(Path::new("/usr/local/bin/hgl-ai")), None);
        assert_eq!(brew_opt_path(Path::new("/x/Cellar/hgl-ai")), None);
    }

    #[test]
    fn expand_and_contract() {
        let env = crate::sys::fake::env(Path::new("/h"), Os::Linux);
        assert_eq!(env.expand("~/a/b"), PathBuf::from("/h/a/b"));
        assert_eq!(env.expand("/abs"), PathBuf::from("/abs"));
        assert_eq!(env.contract(Path::new("/h/.config/x")), "~/.config/x");
        assert_eq!(env.contract(Path::new("/elsewhere")), "/elsewhere");
    }

    #[test]
    fn service_path_puts_exe_dir_first() {
        let mut env = crate::sys::fake::env(Path::new("/h"), Os::Linux);
        env.path_var = "/usr/bin:/bin".into();
        assert_eq!(
            env.service_path(Path::new("/opt/x/bin/hgl-ai")),
            "/opt/x/bin:/usr/bin:/bin"
        );
        assert_eq!(
            env.service_path(Path::new("/usr/bin/hgl-ai")),
            "/usr/bin:/bin"
        );
    }
}
