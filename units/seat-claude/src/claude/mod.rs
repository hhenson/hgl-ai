//! The Claude Code half of the adaptor: what only this vendor's CLI does.
//!
//! The variable, the inherited credentials that a run drops and the sign-in commands are
//! the claude arm of v2's `crates/config/src/login.rs` (`variable`,
//! `overriding_credentials`, `sign_in`; PR #2456).

pub mod auth;
pub mod capture;
mod child;
pub mod command;
pub mod keychain;
pub mod login;
pub mod parser;
pub mod renewal;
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

/// The runtime, as the contracts name it.
pub const RUNTIME: &str = "claude";
/// The unit, and its table of the host file.
pub const UNIT: &str = "seat-claude";
/// The variable naming the CLI's login directory (v2 `login::variable`).
pub const VARIABLE: &str = "CLAUDE_CONFIG_DIR";

/// Inherited variables that would override a login directory: a run drops them
/// (v2 `login::overriding_credentials`). The login environment excludes them.
pub const OVERRIDING_CREDENTIALS: [&str; 3] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];

const LOGIN_ENV: LoginEnv<'static> = LoginEnv {
    exclude: &[
        VARIABLE,
        "CLAUDE_CODE_OAUTH_TOKEN",
        // With it `claude auth login` asks no person.
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "CLAUDE_CODE_OAUTH_SCOPES",
        "CODEX_HOME",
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
    // The account's connectors, mail among them, are no worker's tools
    // (hgl-ai#3661). `command` keeps out every other MCP server of a run.
    ("ENABLE_CLAUDEAI_MCP_SERVERS", "false"),
    ("GH_BROWSER", "/usr/bin/false"),
    ("GH_PROMPT_DISABLED", "1"),
    ("AGY_CLI_NONINTERACTIVE_HEADLESS", "1"),
    ("AGY_CLI_INTERACTIVE_HEADLESS", "0"),
    #[cfg(target_os = "macos")]
    ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
];

/// Whether this platform keeps a login in a directory of its own. v2's login profiles
/// require Linux (`login::checked_dir_with`); on macOS [`keychain`] makes it so
/// (hgl-ai#5426). Elsewhere `describe` says not available.
pub const LOGIN_DIR: bool = cfg!(any(target_os = "linux", target_os = "macos"));

/// The commands that sign `quoted_dir` in from a remote terminal, and that show the
/// result (v2 `login::sign_in`, the claude arm).
pub fn sign_in(quoted_dir: &str) -> (String, String) {
    let prefix = format!(
        "env -u CLAUDE_CODE_OAUTH_TOKEN -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN {VARIABLE}={quoted_dir} claude auth"
    );
    (format!("{prefix} login"), format!("{prefix} status"))
}

/// `[seat-claude]` of the host file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Where the logins are: account `A`'s directory is `<logins>/A`. `~/` is the home
    /// directory. Default `$HOME`'s `.config/hgl-ai/seat-claude/logins`.
    pub logins: Option<String>,
    /// The CLI; default `claude` on `PATH`.
    pub program: Option<String>,
    /// The host's label in a usage record; default the host name.
    pub host: Option<String>,
    /// The longest line of the CLI's output kept, in bytes.
    pub max_line: Option<usize>,
    /// How long one usage probe may take (`2m`).
    pub usage_timeout: Option<String>,
    /// How long before its end a login's sign-in is renewed (`30m`). Any value is read: a
    /// bad one must not stop the workers ([`Renewal`]).
    pub renew_before: Option<serde_json::Value>,
    /// The bridge's `usage_every_s`, where that is not its default (`15m`).
    pub usage_every: Option<serde_json::Value>,
    /// How long the transcript of an ended task is kept (`14d`; hgl-ai#3765). Any value is
    /// read, as for `renew_before` ([`Kept`]).
    pub keep_transcripts: Option<serde_json::Value>,
}

/// How long the transcript of an ended task is kept. A bad value must not delete what the
/// last good one keeps, and each command is a process of its own, so that one is in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub time: Duration,
    /// Why the value in force is not the one written.
    pub bad: Option<String>,
    last_good: PathBuf,
}

const KEEP_TRANSCRIPTS: Duration = Duration::from_secs(14 * 86_400);

impl Kept {
    fn of(written: &Option<serde_json::Value>, logins: &std::path::Path) -> Self {
        // No account's name begins with a dot.
        let last_good = logins.join(".keep_transcripts");
        let read = |s: &str| hgl_ai_kit::settings::parse_duration(s);
        let (time, bad) = match written {
            None => (KEEP_TRANSCRIPTS, None),
            Some(v) => match v.as_str().and_then(read) {
                Some(time) => (time, None),
                None => {
                    let last = std::fs::read_to_string(&last_good).ok();
                    (
                        last.and_then(|s| read(&s)).unwrap_or(KEEP_TRANSCRIPTS),
                        Some(format!("keep_transcripts is not a duration (`14d`): {v}")),
                    )
                }
            },
        };
        Kept {
            time,
            bad,
            last_good,
        }
    }

    /// Note a good value that comes into force.
    pub fn note(&self) -> std::io::Result<()> {
        let text = format!("{}s", self.time.as_secs());
        if self.bad.is_some()
            || std::fs::read_to_string(&self.last_good).is_ok_and(|last| last == text)
        {
            return Ok(());
        }
        let part = self
            .last_good
            .with_extension(format!("{}", std::process::id()));
        std::fs::write(&part, text)?;
        std::fs::rename(part, &self.last_good)
    }
}

/// How often the bridge reads each login's usage, which renews it in time: the default of
/// its own `usage_every_s`.
const USAGE_EVERY: Duration = Duration::from_secs(15 * 60);
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 60);
/// More of the 8 hours of a sign-in would be given away.
const RENEW_BEFORE_MOST: Duration = Duration::from_secs(4 * 3600);

/// When a login is renewed, and what is wrong with the settings, where another value is
/// used in place of the one written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Renewal {
    before: Duration,
    /// The least that leaves a reading of the bridge in the window: its interval, the
    /// time of one probe, and what the CLI of a worker leaves.
    least: Duration,
    bad: Option<String>,
}

impl Renewal {
    fn of(s: &Settings, probe: Duration) -> Self {
        let mut bad = Vec::new();
        let mut read = |key: &str,
                        written: &Option<serde_json::Value>,
                        default,
                        ok: &dyn Fn(Duration) -> bool,
                        range: String| {
            let Some(v) = written else { return default };
            match v.as_str().and_then(hgl_ai_kit::settings::parse_duration) {
                Some(d) if ok(d) => d,
                _ => {
                    bad.push(format!("{key} is not a duration {range}: {v}"));
                    default
                }
            }
        };
        let beside = probe + renewal::CLI_RENEWS;
        let every = read(
            "usage_every",
            &s.usage_every,
            USAGE_EVERY,
            &|d| !d.is_zero() && d + beside <= RENEW_BEFORE_MOST,
            "that fits in 4h".into(),
        );
        let least = every + beside;
        let default = RENEW_BEFORE.max(least);
        let range = format!("from {}s to 4h", least.as_secs());
        let before = read(
            "renew_before",
            &s.renew_before,
            default,
            &|d| (least..=RENEW_BEFORE_MOST).contains(&d),
            range,
        );
        Renewal {
            before,
            least,
            bad: (!bad.is_empty()).then(|| bad.join("; ")),
        }
    }
}

/// The settings, resolved.
#[derive(Clone)]
pub struct Config {
    pub env: Vec<(OsString, OsString)>,
    pub login_dir: bool,
    pub device: bool,
    /// Whether the CLI's own renewal wants a keychain ([`renewal`]).
    pub keychain: bool,
    pub logins: Logins,
    pub program: PathBuf,
    pub host: String,
    pub limits: Limits,
    pub usage_timeout: Duration,
    pub renew_before: Duration,
    pub renew_before_least: Duration,
    /// Why a value in force is not the one written.
    pub renew_before_bad: Option<String>,
    pub keep_transcripts: Kept,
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
            None => expand("~")?.join(".config/hgl-ai/seat-claude/logins"),
        };
        let usage_timeout = match &s.usage_timeout {
            Some(t) => hgl_ai_kit::settings::parse_duration(t)
                .ok_or_else(|| anyhow::anyhow!("[{UNIT}] usage_timeout: not a duration: {t}"))?,
            None => Duration::from_secs(120),
        };
        let renewal = Renewal::of(s, usage_timeout);
        let keep_transcripts = Kept::of(&s.keep_transcripts, &logins);
        let mut limits = Limits::default();
        if let Some(n) = s.max_line {
            limits.max_line = n;
        }
        Ok(Config {
            env: LOGIN_ENV.inherited(ctx),
            login_dir: LOGIN_DIR,
            device: false,
            keychain: keychain::PREFERRED,
            logins: Logins {
                root: logins,
                native: home.as_ref().map(|h| h.join(".claude")),
            },
            program: match &s.program {
                Some(p) => expand(p)?,
                None => PathBuf::from("claude"),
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
            renew_before: renewal.before,
            renew_before_least: renewal.least,
            renew_before_bad: renewal.bad,
            keep_transcripts,
        })
    }

    /// `[seat-claude]` of `path`; a host file that is not there is an empty table.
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

/// The most of `claude --version`'s output read.
const MAX_VERSION_OUTPUT: usize = 4096;

/// The CLI's version (`claude --version`: `2.1.0 (Claude Code)`).
pub async fn version(cfg: &Config) -> Result<String, NoVersion> {
    use child::Failure;
    let mut cmd = keychain::command(&cfg.program, &cfg.env, None)
        .map_err(|e| NoVersion::other(format!("cannot prepare the CLI: {e}")))?;
    cmd.arg("--version").stderr(std::process::Stdio::null());
    let (ok, bytes) = child::output(cmd, MAX_VERSION_OUTPUT, cfg.usage_timeout)
        .await
        .map_err(|e| match e {
            Failure::Start(e) if e.kind() == std::io::ErrorKind::NotFound => NoVersion {
                not_installed: true,
                why: "the CLI is not installed".into(),
            },
            Failure::Start(e) => NoVersion::other(format!("could not start the CLI: {e}")),
            Failure::Read(e) => NoVersion::other(format!("reading the CLI's version: {e}")),
            Failure::Wait(e) => NoVersion::other(format!("waiting for the CLI: {e}")),
            Failure::TooLarge => NoVersion::other("the CLI gave no version"),
            Failure::TimedOut => NoVersion::other("the CLI's version was not given in time"),
        })?;
    version_of(&String::from_utf8_lossy(&bytes))
        .filter(|_| ok)
        .ok_or_else(|| NoVersion::other("the CLI gave no version"))
}

/// The version in `claude --version`'s text: its first word, which begins with a digit
/// and holds a dot (`2.1.0`, `2.1.0-beta.1`, `2.1.0+abc`).
pub fn version_of(text: &str) -> Option<String> {
    text.split_whitespace()
        .next()
        .filter(|w| {
            w.starts_with(|c: char| c.is_ascii_digit())
                && w.contains('.')
                && w.len() <= 64
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
        })
        .map(str::to_string)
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
    use hgl_ai_kit::adaptor::unattended;

    /// v2's `claude_and_codex_name_their_login_variable_and_sign_in`, the claude arm.
    #[test]
    fn claude_names_its_login_variable_and_sign_in() {
        assert_eq!(VARIABLE, "CLAUDE_CONFIG_DIR");
        let (login, status) = sign_in("'/state/claude-b'");
        assert_eq!(
            login,
            "env -u CLAUDE_CODE_OAUTH_TOKEN -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN CLAUDE_CONFIG_DIR='/state/claude-b' claude auth login"
        );
        assert_eq!(
            status,
            "env -u CLAUDE_CODE_OAUTH_TOKEN -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN CLAUDE_CONFIG_DIR='/state/claude-b' claude auth status"
        );
        let exchange = [
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
            "CLAUDE_CODE_OAUTH_SCOPES",
        ];
        for key in OVERRIDING_CREDENTIALS.iter().chain(&exchange) {
            assert!(!LOGIN_ENV.allows(key.as_ref()), "{key}");
        }
    }

    /// Every start of the CLI goes through `unattended::command` with these overrides
    /// (hgl-ai#3661): nothing the service inherits turns the connectors back on.
    #[test]
    fn every_start_of_the_cli_turns_the_accounts_connectors_off() {
        let key = "ENABLE_CLAUDEAI_MCP_SERVERS";
        for inherited in [vec![], vec![(key.into(), "true".into())]] {
            let cmd = unattended::command("claude", &inherited, UNATTENDED).unwrap();
            let set = cmd.get_envs().find(|(k, _)| *k == key);
            assert_eq!(set, Some((key.as_ref(), Some("false".as_ref()))));
        }
    }

    #[test]
    fn the_version_is_the_first_word() {
        assert_eq!(
            version_of("2.1.332 (Claude Code)\n").as_deref(),
            Some("2.1.332")
        );
        assert_eq!(version_of("claude: not found"), None);
        assert_eq!(version_of(""), None);
        assert_eq!(version_of(". (Claude Code)"), None);
        assert_eq!(
            version_of("2.1.0-beta.1 (Claude Code)").as_deref(),
            Some("2.1.0-beta.1")
        );
    }

    /// hgl-ai#3765: a slip in the setting deletes nothing that the value before it keeps.
    #[test]
    fn a_bad_time_for_transcripts_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let read = |line: &str| {
            let logins = d.path().display();
            let text = format!("[seat-claude]\nlogins = \"{logins}\"\n{line}\n");
            std::fs::write(&host, text).unwrap();
            let kept = Config::load(&host, &Ctx::default())
                .unwrap()
                .keep_transcripts;
            kept.note().unwrap();
            (kept.time.as_secs() / 86_400, kept.bad.is_some())
        };
        for (line, days, bad) in [
            ("keep_transcripts = \"soon\"", 14, true),
            ("keep_transcripts = \"90d\"", 90, false),
            ("keep_transcripts = \"90 days\"", 90, true),
            ("keep_transcripts = 3", 90, true),
            ("keep_transcripts = \"48h\"", 2, false),
            ("keep_transcripts = \"\"", 2, true),
            // Left out, the default is the value in force.
            ("", 14, false),
            ("keep_transcripts = \"-1d\"", 14, true),
            ("keep_transcripts = \"0d\"", 0, false),
        ] {
            assert_eq!(read(line), (days, bad), "{line}");
        }
    }

    #[test]
    fn settings_resolve_and_refuse_what_they_do_not_know() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), d.path().into());
        assert_eq!(
            Config::load(&host, &ctx).unwrap().program,
            PathBuf::from("claude"),
            "no host file: the defaults"
        );
        std::fs::write(
            &host,
            "[seat-claude]\nlogins = \"/l\"\nprogram = \"/bin/claude\"\nhost = \"h\"\nusage_timeout = \"30s\"\n",
        )
        .unwrap();
        let c = Config::load(&host, &ctx).unwrap();
        assert_eq!(c.logins.root, PathBuf::from("/l"));
        assert_eq!(c.host, "h");
        assert_eq!(c.usage_timeout, Duration::from_secs(30));
        // A bad value stops no worker: the default is in force, and health says so.
        assert_eq!((c.renew_before, c.renew_before_bad), (RENEW_BEFORE, None));
        // With a probe of 2m, a reading each 15m and the CLI's 5m, 22m is the least.
        for (written, minutes, bad) in [
            ("renew_before = \"1h\"", 60, false),
            ("renew_before = \"22m\"", 22, false),
            ("renew_before = \"21m\"", 30, true),
            ("renew_before = \"9h\"", 30, true),
            ("renew_before = \"soon\"", 30, true),
            ("renew_before = 20", 30, true),
            // The bridge reads less often: the default follows it.
            ("usage_every = \"30m\"", 37, false),
            ("usage_every = \"30m\"\nrenew_before = \"30m\"", 37, true),
            ("usage_every = \"5m\"\nrenew_before = \"12m\"", 12, false),
            ("usage_every = \"0s\"", 30, true),
            ("usage_every = \"9h\"", 30, true),
        ] {
            std::fs::write(&host, format!("[seat-claude]\n{written}\n")).unwrap();
            let c = Config::load(&host, &ctx).unwrap();
            assert_eq!(
                c.renew_before,
                Duration::from_secs(minutes * 60),
                "{written}"
            );
            assert_eq!(c.renew_before_bad.is_some(), bad, "{written}");
        }
        std::fs::write(&host, "[seat-claude]\nlogin = \"/l\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err());
        std::fs::write(&host, "[seat-claude]\nhost = \"\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err(), "an empty host");
    }
}
