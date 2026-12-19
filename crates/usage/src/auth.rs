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

    /// A login profile's directory for `rt` (hgl-ai#2453): only that directory's saved
    /// login counts, never a credential in the bridge's environment.
    pub fn login(&self, rt: Runtime, dir: &Path) -> Self {
        let mut login = self.screen();
        match rt {
            Runtime::Claude => login.claude = Some(dir.to_path_buf()),
            Runtime::Codex => {
                login.codex = Some(dir.to_path_buf());
                login.codex_env = false;
            }
            Runtime::Agy | Runtime::Kimi => {}
        }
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
            codex_env: has("OPENAI_API_KEY") || has("CODEX_API_KEY"),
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
                AGY_TOKEN_FILES.iter().any(|name| {
                    read(&dir.join(name))
                        .is_some_and(|b| b.iter().any(|c| !c.is_ascii_whitespace()))
                }) || (self.gemini_env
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

/// Why login profile `name` would fail every turn (hgl-ai#2433, hgl-ai#2453): its
/// directory is missing or unusable, or it holds no saved login. Reads files only; the
/// text names the command that signs the directory in.
pub fn login_refusal(cfg: &hgl_ai_config::Config, name: &str) -> Option<String> {
    let profile = cfg.profile.get(name)?;
    let runtime = profile.runtime;
    let dir = profile.config_dir.as_deref()?;
    let sign_in = |dir: &Path| {
        let quoted = format!("'{}'", dir.to_string_lossy().replace('\'', "'\\''"));
        hgl_ai_config::login::sign_in(runtime, &quoted)
            .map_or_else(String::new, |(login, status)| {
                format!("; sign it in with `{login}`, then check `{status}`")
            })
    };
    match hgl_ai_config::login::checked_dir(cfg, name) {
        Err(why) => {
            let path = hgl_ai_config::expand(dir).ok();
            // Only a valid directory that does not exist yet takes the create-and-
            // sign-in fix; another refusal (platform, path form, overlap, mode) names
            // its own cause.
            let missing = cfg!(target_os = "linux")
                && path.as_deref().is_some_and(|p| {
                    hgl_ai_config::provider::plain_absolute(p)
                        && std::fs::symlink_metadata(p)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                });
            let shown = path.as_deref().unwrap_or(Path::new(dir)).display();
            Some(match path.as_deref().filter(|_| missing) {
                Some(path) => format!(
                    "profile {name}: {why}: {shown}; create it with `mkdir -m 700` as the bridge user{}",
                    sign_in(path)
                ),
                None => format!("profile {name}: {why}: {shown}"),
            })
        }
        Ok((runtime, dir)) => (!ProbeCredentials::new(None, |_| None)
            .login(runtime, &dir)
            .present(runtime))
        .then(|| {
            format!(
                "profile {name}: the {runtime} login at {} is not signed in{}",
                dir.display(),
                sign_in(&dir)
            )
        }),
    }
}

/// agy's saved file login: 1.6 writes `-unified` (hgl-ai#2458), 1.5 the plain name.
pub const AGY_TOKEN_FILES: [&str; 2] =
    ["antigravity-oauth-token-unified", "antigravity-oauth-token"];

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

    /// hgl-ai#2458: agy 1.6's `-unified` token file and 1.5's plain one each count as
    /// a saved login; the session file alone does not.
    #[test]
    fn agy_file_login_is_read_in_both_layouts() {
        for name in AGY_TOKEN_FILES {
            let d = tempfile::tempdir().unwrap();
            let probe = ProbeCredentials::new(Some(d.path()), |_| None);
            let agy = d.path().join(".gemini/antigravity-cli");
            fs::create_dir_all(&agy).unwrap();
            fs::write(agy.join("antigravity-oauth-token-unified-session"), "s").unwrap();
            assert!(!probe.present(Runtime::Agy), "{name}");
            fs::write(agy.join(name), " \n").unwrap();
            assert!(!probe.present(Runtime::Agy), "{name}: blank");
            fs::write(agy.join(name), "fixture").unwrap();
            assert!(probe.present(Runtime::Agy), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_login_profile_is_refused_until_its_directory_is_signed_in() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("codex-b");
        let cfg: hgl_ai_config::Config = toml::from_str(&format!(
            "host = \"test\"\n[profile.codex-b]\nruntime = \"codex\"\nconfig_dir = \"{}\"\n",
            dir.display()
        ))
        .unwrap();
        let why = login_refusal(&cfg, "codex-b").unwrap();
        assert!(why.contains("mkdir -m 700"), "{why}");
        assert!(why.contains("codex login --device-auth"), "{why}");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let why = login_refusal(&cfg, "codex-b").unwrap();
        assert!(why.contains("is not signed in"), "{why}");
        assert!(
            why.contains(&format!(
                "CODEX_HOME='{}' codex login status",
                dir.display()
            )),
            "{why}"
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let why = login_refusal(&cfg, "codex-b").unwrap();
        assert!(why.contains("private directory"), "{why}");
        assert!(
            !why.contains("mkdir") && !why.contains("codex login"),
            "{why}"
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            dir.join("auth.json"),
            r#"{"tokens":{"refresh_token":"fixture"}}"#,
        )
        .unwrap();
        assert_eq!(login_refusal(&cfg, "codex-b"), None);
        assert_eq!(login_refusal(&cfg, "unknown"), None);
        // A relative path that does not exist names the path rule, not mkdir.
        let relative: hgl_ai_config::Config = toml::from_str(
            "host = \"test\"\n[profile.codex-r]\nruntime = \"codex\"\nconfig_dir = \"no-such-login-dir\"\n",
        )
        .unwrap();
        let why = login_refusal(&relative, "codex-r").unwrap();
        assert!(why.contains("absolute path"), "{why}");
        assert!(
            !why.contains("mkdir") && !why.contains("codex login"),
            "{why}"
        );
    }

    /// `CODEX_API_KEY` alone is a native codex login; the seat's filtered
    /// environment keeps it (`seats::proc`). A login profile still drops it.
    #[test]
    fn a_codex_api_key_alone_is_a_native_login() {
        let d = tempfile::tempdir().unwrap();
        let native = ProbeCredentials::new(Some(d.path()), |k| {
            (k == "CODEX_API_KEY").then(|| "fixture".into())
        });
        assert!(native.present(Runtime::Codex));
        assert!(
            !native
                .login(Runtime::Codex, d.path())
                .present(Runtime::Codex)
        );
    }

    #[test]
    fn a_codex_login_reads_only_its_own_directory() {
        let d = tempfile::tempdir().unwrap();
        let native = d.path().join("native");
        let profile = d.path().join("profile");
        fs::create_dir_all(&native).unwrap();
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            native.join("auth.json"),
            r#"{"tokens":{"refresh_token":"fixture"}}"#,
        )
        .unwrap();
        let bridge = ProbeCredentials::new(Some(d.path()), |k| match k {
            "CODEX_HOME" => Some(native.clone().into_os_string()),
            "OPENAI_API_KEY" => Some("fixture".into()),
            _ => None,
        });
        assert!(bridge.present(Runtime::Codex));
        let login = bridge.login(Runtime::Codex, &profile);
        assert!(!login.present(Runtime::Codex));
        fs::write(
            profile.join("auth.json"),
            r#"{"tokens":{"access_token":"fixture"}}"#,
        )
        .unwrap();
        assert!(login.present(Runtime::Codex));
        assert!(!login.present(Runtime::Claude));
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
