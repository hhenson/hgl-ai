//! Read-only credential preflight for unattended CLI probes. Never start a CLI
//! or request access to a keyring to discover whether a login exists.
pub use crate::kimi::kimi_file_login;

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use hgl_ai_proto::Runtime;
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct ProbeCredentials {
    claude: Option<PathBuf>,
    pub(crate) codex: Option<PathBuf>,
    pub(crate) agy: Option<PathBuf>,
    pub(crate) kimi: Option<PathBuf>,
    /// The Kimi CLI managed profile name from `[usage.kimi]`; set by
    /// [`Sources::with_kimi`]. Without it Kimi is never reported signed in.
    pub(crate) kimi_managed: Option<String>,
    gh: Option<PathBuf>,
    claude_env: bool,
    codex_env: bool,
    gemini_env: bool,
    gh_env: bool,
    gh_enterprise_env: bool,
}

impl ProbeCredentials {
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::new(home.as_deref(), |key| std::env::var_os(key))
    }

    /// The screen inherits only Claude's config directory, never bridge tokens.
    pub fn screen(&self) -> Self {
        let mut file_only = self.clone();
        file_only.claude_env = false;
        file_only
    }

    pub fn claude_login(&self, dir: &Path) -> Self {
        let mut login = self.screen();
        login.claude = Some(dir.to_path_buf());
        login
    }

    /// Attach the Kimi CLI managed profile name from `[usage.kimi]`, so
    /// `present(Kimi)` reads the saved OAuth login ([`Sources::with_kimi`] sets
    /// the same field for the collector). Without it Kimi is never reported
    /// signed in (hgl-ai#942).
    pub fn with_kimi_managed(mut self, managed: Option<String>) -> Self {
        self.kimi_managed = managed;
        self
    }

    /// Judge availability using the same saved CLI logins as the precheck worker.
    pub fn saved_agent(&self) -> Self {
        let mut saved = self.screen();
        saved.codex_env = false;
        saved.gemini_env = false;
        saved
    }

    /// Capture paths and presence flags only. Check files afresh at each probe.
    pub fn new(home: Option<&Path>, var: impl Fn(&str) -> Option<OsString>) -> Self {
        let paths = hgl_ai_config::AccountPaths::capture(&var);
        let base = home.unwrap_or(Path::new(""));
        let available = |p: PathBuf| (home.is_some() || p.is_absolute()).then_some(p);
        let has =
            |key: &str| var(key).is_some_and(|v| v.to_str().is_some_and(|s| !s.trim().is_empty()));
        Self {
            claude: available(paths.runtime_home(base, Runtime::Claude)),
            codex: available(paths.runtime_home(base, Runtime::Codex)),
            agy: available(paths.agy_usage(base)),
            kimi: available(paths.runtime_home(base, Runtime::Kimi)),
            gh: available(paths.gh_dir(base)),
            kimi_managed: None,
            claude_env: has("CLAUDE_CODE_OAUTH_TOKEN")
                || has("ANTHROPIC_API_KEY")
                || has("ANTHROPIC_AUTH_TOKEN"),
            codex_env: has("OPENAI_API_KEY"),
            gemini_env: has("GEMINI_API_KEY"),
            gh_env: has("GH_TOKEN") || has("GITHUB_TOKEN"),
            gh_enterprise_env: has("GH_ENTERPRISE_TOKEN") || has("GITHUB_ENTERPRISE_TOKEN"),
        }
    }

    pub fn present(&self, rt: Runtime) -> bool {
        match rt {
            Runtime::Claude => {
                self.claude_env
                    || self.claude.as_ref().is_some_and(|dir| {
                        let v = json(&dir.join(".credentials.json"));
                        token(&v["claudeAiOauth"]["accessToken"])
                            || token(&v["claudeAiOauth"]["refreshToken"])
                    })
            }
            Runtime::Codex => {
                self.codex_env
                    || self.codex.as_ref().is_some_and(|dir| {
                        let v = json(&dir.join("auth.json"));
                        token(&v["OPENAI_API_KEY"])
                            || token(&v["tokens"]["access_token"])
                            || token(&v["tokens"]["refresh_token"])
                    })
            }
            Runtime::Agy => self.agy.as_ref().is_some_and(|dir| {
                read(&dir.join("antigravity-oauth-token"))
                    .is_some_and(|b| b.iter().any(|c| !c.is_ascii_whitespace()))
                    || (self.gemini_env
                        && json(&dir.join("settings.json"))["modelProvider"] == "gemini")
            }),
            Runtime::Kimi => self
                .kimi
                .as_deref()
                .zip(self.kimi_managed.as_deref())
                .is_some_and(|(home, managed)| crate::kimi::signed_in(home, managed)),
        }
    }

    pub fn github(&self, hostname: &str, public_host: &str) -> bool {
        let env_token = if hostname.eq_ignore_ascii_case(public_host) {
            self.gh_env
        } else {
            self.gh_enterprise_env
        };
        if env_token {
            return true;
        }
        let Some(bytes) = self
            .gh
            .as_ref()
            .and_then(|dir| read(&dir.join("hosts.yml")))
        else {
            return false;
        };
        let Ok(hosts) = serde_yaml_ng::from_slice::<serde_yaml_ng::Value>(&bytes) else {
            return false;
        };
        let host = &hosts[hostname];
        // gh can retain inactive accounts and keyring-backed usernames. Only
        // the host-wide token or the active user's inline token authorizes a probe.
        let inline = |v: &serde_yaml_ng::Value| {
            v["oauth_token"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        };
        inline(host)
            || host["user"]
                .as_str()
                .is_some_and(|user| inline(&host["users"][user]))
    }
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
    const LIMIT: u64 = 256 * 1024;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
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

    #[test]
    fn saved_logins_follow_the_usage_override_and_selected_forge_host() {
        let d = tempfile::tempdir().unwrap();
        let agy = d.path().join("agy-state");
        let xdg = d.path().join("settings");
        let probe = ProbeCredentials::new(Some(d.path()), |key| match key {
            "XDG_CONFIG_HOME" => Some(xdg.clone().into_os_string()),
            "HGL_AI_USAGE_AGY_HOME" => Some(agy.clone().into_os_string()),
            _ => None,
        });
        fs::create_dir_all(xdg.join("gh")).unwrap();
        fs::write(
            xdg.join("gh/hosts.yml"),
            "first.example:\n  oauth_token: fixture\n",
        )
        .unwrap();
        assert!(probe.github("first.example", "public.example"));
        assert!(!probe.github("second.example", "public.example"));
        fs::create_dir_all(&agy).unwrap();
        fs::write(agy.join("antigravity-oauth-token"), "fixture").unwrap();
        assert!(probe.present(Runtime::Agy));
    }

    #[test]
    fn checks_configured_credentials_and_rechecks_files_after_logout() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let auth = ProbeCredentials::new(Some(home), |k| match k {
            "CLAUDE_CONFIG_DIR" | "CODEX_HOME" => Some(home.join(k).into_os_string()),
            "GEMINI_API_KEY" => Some("fixture".into()),
            "GH_TOKEN" | "ANTHROPIC_API_KEY" => Some("  ".into()),
            _ => None,
        });
        for rt in Runtime::ALL {
            assert!(!auth.present(*rt));
        }
        assert!(!auth.github("code.example", "public.example"));
        for (rt, path, data) in [
            (
                Runtime::Claude,
                "CLAUDE_CONFIG_DIR/.credentials.json",
                r#"{"claudeAiOauth":{"refreshToken":"fixture"}}"#,
            ),
            (
                Runtime::Codex,
                "CODEX_HOME/auth.json",
                r#"{"OPENAI_API_KEY":"fixture"}"#,
            ),
            (
                Runtime::Agy,
                ".gemini/antigravity-cli/settings.json",
                r#"{"modelProvider":"gemini"}"#,
            ),
        ] {
            let path = home.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            assert!(auth.present(rt), "{rt}");
            fs::remove_file(path).unwrap();
            assert!(!auth.present(rt), "{rt}");
        }
    }
}
