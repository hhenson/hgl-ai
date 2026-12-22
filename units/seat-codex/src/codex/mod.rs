//! The Codex half of the adaptor: what only this vendor's CLI does.
//!
//! The variable, the inherited credentials that a run drops and the sign-in commands are
//! the codex arm of v2's `crates/config/src/login.rs` (`variable`,
//! `overriding_credentials`, `sign_in`; PR #2456).

mod app_server;
pub mod auth;
pub mod capture;
mod child;
pub mod command;
pub mod login;
pub mod parser;
pub mod run;
pub mod session;
pub mod usage;

use hgl_ai_kit::command::Ctx;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use hgl_ai_kit::adaptor::login::Logins;
use hgl_ai_kit::adaptor::proc::{Limits, LoginEnv};
use hgl_ai_kit::adaptor::unattended;

/// The runtime, as the contracts name it.
pub const RUNTIME: &str = "codex";
/// The unit, and its table of the host file.
pub const UNIT: &str = "seat-codex";
/// The variable naming the CLI's login directory (v2 `login::variable`).
pub const VARIABLE: &str = "CODEX_HOME";

/// Inherited variables that would override a login directory: a run drops them
/// (v2 `login::overriding_credentials`). The login environment excludes them.
pub const OVERRIDING_CREDENTIALS: [&str; 2] = ["OPENAI_API_KEY", "CODEX_API_KEY"];

const LOGIN_ENV: LoginEnv<'static> = LoginEnv {
    exclude: &[
        VARIABLE,
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CONFIG_DIR",
        "HGL_AI_HUB_CREDENTIAL",
        "HGL_AI_CREDENTIAL",
        "GEMINI_API_KEY",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
    ],
    exclude_prefixes: &["ANTHROPIC_"],
};

// The kit always masks the per-turn note token.
const SECRET_KEYS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
];

// Keep v2's unattended settings in addition to the kit's BROWSER default.
const UNATTENDED: &[(&str, &str)] = &[
    ("GH_BROWSER", "/usr/bin/false"),
    ("GH_PROMPT_DISABLED", "1"),
    ("AGY_CLI_NONINTERACTIVE_HEADLESS", "1"),
    ("AGY_CLI_INTERACTIVE_HEADLESS", "0"),
    #[cfg(target_os = "macos")]
    ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
];

/// Codex places its file login under CODEX_HOME on both targets.
pub const LOGIN_DIR: bool = true;

/// Login and binding homes must both use the selected file, regardless of platform defaults.
const FILE_STORE: &str = r#"cli_auth_credentials_store="file""#;

/// The commands that sign `quoted_dir` in from a remote terminal, and that show the
/// result (v2 `login::sign_in`, the codex arm).
pub fn sign_in(quoted_dir: &str) -> (String, String) {
    let prefix = format!(
        "env -u OPENAI_API_KEY -u CODEX_API_KEY {VARIABLE}={quoted_dir} codex login -c '{FILE_STORE}'"
    );
    (
        format!("{prefix} --device-auth"),
        format!("{prefix} status"),
    )
}

/// `[seat-codex]` of the host file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Where the logins are: account `A`'s directory is `<logins>/A`. `~/` is the home
    /// directory. Default `$HOME`'s `.config/hgl-ai/seat-codex/logins`.
    pub logins: Option<String>,
    /// The CLI; default `codex` on `PATH`.
    pub program: Option<String>,
    /// The host's label in a usage record; default the host name.
    pub host: Option<String>,
    /// The longest line of the CLI's output kept, in bytes.
    pub max_line: Option<usize>,
    /// How long the CLI version probe may take (`2m`), and the read of the current
    /// limits, which has 30 s at most.
    pub usage_timeout: Option<String>,
}

/// The settings, resolved.
#[derive(Clone)]
pub struct Config {
    pub env: Vec<(OsString, OsString)>,
    pub login_dir: bool,
    pub logins: Logins,
    pub program: PathBuf,
    pub host: String,
    pub limits: Limits,
    pub usage_timeout: Duration,
}

impl Config {
    pub fn resolve(s: &Settings, ctx: &Ctx) -> anyhow::Result<Self> {
        let home = ctx
            .env
            .get(OsStr::new("HOME"))
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        let expand = |p: &str| -> anyhow::Result<PathBuf> {
            if p == "~" || p.starts_with("~/") {
                let dir = home
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
                Ok(match p.strip_prefix("~/") {
                    Some(rest) => dir.join(rest),
                    None => dir.clone(),
                })
            } else {
                Ok(p.into())
            }
        };
        let logins = match &s.logins {
            Some(p) => expand(p)?,
            None => expand("~")?.join(".config/hgl-ai/seat-codex/logins"),
        };
        let usage_timeout = match &s.usage_timeout {
            Some(t) => hgl_ai_kit::settings::parse_duration(t)
                .ok_or_else(|| anyhow::anyhow!("[{UNIT}] usage_timeout: not a duration: {t}"))?,
            None => Duration::from_secs(120),
        };
        let mut limits = Limits::default();
        if let Some(n) = s.max_line {
            limits.max_line = n;
        }
        Ok(Config {
            env: LOGIN_ENV.inherited(ctx),
            login_dir: LOGIN_DIR,
            logins: Logins {
                root: logins,
                native: home.as_ref().map(|h| h.join(".codex")),
            },
            program: match &s.program {
                Some(p) => expand(p)?,
                None => PathBuf::from("codex"),
            },
            host: match &s.host {
                // A usage record's `host` has at least one character.
                Some(h) if h.trim().is_empty() => {
                    anyhow::bail!("[{UNIT}] host: empty; leave it out for the host name")
                }
                Some(h) => h.clone(),
                None => host_name(),
            },
            limits,
            usage_timeout,
        })
    }

    /// `[seat-codex]` of `path`; a host file that is not there is an empty table.
    pub fn load(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        let settings = match std::fs::read_to_string(path) {
            Ok(text) => hgl_ai_kit::settings::parse_at(&text, path, UNIT)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => anyhow::bail!("reading {}: {e}", path.display()),
        };
        Self::resolve(&settings, ctx)
    }
}

/// Why there is no version: the CLI is not installed (`not-installed`), or another
/// failure, which has no code of the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoVersion {
    pub not_installed: bool,
    pub why: String,
}

impl NoVersion {
    fn other(why: impl Into<String>) -> Self {
        NoVersion {
            not_installed: false,
            why: why.into(),
        }
    }
}

/// The most of `codex --version`'s output read.
const MAX_VERSION_OUTPUT: u64 = 4096;

/// The CLI's version (`codex --version`: `codex-cli 0.172.0`).
pub async fn version(cfg: &Config) -> Result<String, NoVersion> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;
    let base = unattended::command(&cfg.program, &cfg.env, UNATTENDED)
        .map_err(|e| NoVersion::other(format!("cannot prepare the CLI: {e}")))?;
    let mut cmd = tokio::process::Command::from(base);
    cmd.arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => NoVersion {
            not_installed: true,
            why: "the CLI is not installed".into(),
        },
        _ => NoVersion::other(format!("could not start the CLI: {e}")),
    })?;
    let stdout = child.stdout.take();
    let read = async {
        let mut bytes = Vec::new();
        if let Some(s) = stdout {
            s.take(MAX_VERSION_OUTPUT)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| NoVersion::other(format!("reading the CLI's version: {e}")))?;
        }
        let status = child
            .wait()
            .await
            .map_err(|e| NoVersion::other(format!("waiting for the CLI: {e}")))?;
        Ok::<_, NoVersion>((status.success(), bytes))
    };
    let (ok, bytes) = tokio::time::timeout(cfg.usage_timeout, read)
        .await
        .map_err(|_| NoVersion::other("the CLI's version was not given in time"))??;
    version_of(&String::from_utf8_lossy(&bytes))
        .filter(|_| ok)
        .ok_or_else(|| NoVersion::other("the CLI gave no version"))
}

/// The version in `codex --version`'s text: the word after codex-cli, which begins with a digit
/// and holds a dot (`0.172.0`, `0.172.0-beta.1`, `0.172.0+abc`).
pub fn version_of(text: &str) -> Option<String> {
    text.trim()
        .strip_prefix("codex-cli ")?
        .split_whitespace()
        .next()
        .filter(|w| version_ok(w))
        .map(str::to_string)
}

fn version_ok(w: &str) -> bool {
    w.starts_with(|c: char| c.is_ascii_digit())
        && w.contains('.')
        && w.len() <= 64
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
}

fn host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes at most that.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    match std::str::from_utf8(&buf[..end]) {
        Ok(h) if ok && !h.is_empty() => h.split('.').next().unwrap_or(h).to_string(),
        _ => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v2's `claude_and_codex_name_their_login_variable_and_sign_in`, the codex arm.
    #[test]
    fn codex_names_its_login_variable_and_sign_in() {
        assert_eq!(VARIABLE, "CODEX_HOME");
        let (login, status) = sign_in("'/state/codex-b'");
        assert_eq!(
            login,
            r#"env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME='/state/codex-b' codex login -c 'cli_auth_credentials_store="file"' --device-auth"#
        );
        assert_eq!(
            status,
            r#"env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME='/state/codex-b' codex login -c 'cli_auth_credentials_store="file"' status"#
        );
        for key in OVERRIDING_CREDENTIALS {
            assert!(!LOGIN_ENV.allows(key.as_ref()), "{key}");
        }
    }

    #[test]
    fn the_version_follows_codex_cli() {
        assert_eq!(
            version_of("codex-cli 0.172.0\n").as_deref(),
            Some("0.172.0")
        );
        assert_eq!(version_of("codex: not found"), None);
        assert_eq!(version_of(""), None);
        assert_eq!(version_of(". (Codex)"), None);
        assert_eq!(
            version_of("codex-cli 0.172.0-beta.1").as_deref(),
            Some("0.172.0-beta.1")
        );
    }

    #[test]
    fn settings_resolve_and_refuse_what_they_do_not_know() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), d.path().into());
        assert_eq!(
            Config::load(&host, &ctx).unwrap().program,
            PathBuf::from("codex"),
            "no host file: the defaults"
        );
        std::fs::write(
            &host,
            "[seat-codex]\nlogins = \"/l\"\nprogram = \"/bin/codex\"\nhost = \"h\"\nusage_timeout = \"30s\"\n",
        )
        .unwrap();
        let c = Config::load(&host, &ctx).unwrap();
        assert_eq!(c.logins.root, PathBuf::from("/l"));
        assert_eq!(c.host, "h");
        assert_eq!(c.usage_timeout, Duration::from_secs(30));
        std::fs::write(&host, "[seat-codex]\nlogin = \"/l\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err());
        std::fs::write(&host, "[seat-codex]\nhost = \"\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err(), "an empty host");
    }
}
