//! The Claude Code half of the adaptor: what only this vendor's CLI does.
//!
//! The variable, the inherited credentials that a run drops and the sign-in commands are
//! the claude arm of v2's `crates/config/src/login.rs` (`variable`,
//! `overriding_credentials`, `sign_in`; PR #2456).

pub mod auth;
pub mod capture;
pub mod child;
pub mod command;
pub mod kept;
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
    /// How long one usage probe may take (`2m`). Any value reads: a bad or zero
    /// one leaves the last good one in force.
    pub usage_timeout: Option<serde_json::Value>,
    /// How long one sign-in may take (`15m`). Any value reads, as for
    /// `usage_timeout`.
    pub login_timeout: Option<serde_json::Value>,
    /// How long the CLI's killed process group may take to go (`5s`).
    pub cleanup_timeout: Option<serde_json::Value>,
    /// How long output may stay open after the CLI's exit (`2s`). Any value of
    /// these two reads: a bad or zero one leaves the last good one in force.
    pub drain_timeout: Option<serde_json::Value>,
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
    /// Absent when a bad setting leaves the retention period unknown, or a good one cannot
    /// be noted.
    pub time: Option<Duration>,
    /// Why the value in force is not the one written.
    pub bad: Option<String>,
    /// Where the last good value is. Absent where the logins root is not safe: nothing is
    /// read or noted there, and nothing is deleted by a setting that needs it.
    last_good: Option<PathBuf>,
}

const KEEP_TRANSCRIPTS: Duration = Duration::from_secs(14 * 86_400);
/// The last good value, beside the logins.
const LAST_GOOD: &str = ".keep_transcripts";

impl Kept {
    fn of(written: &Option<serde_json::Value>, logins: &Logins) -> Self {
        // No account's name begins with a dot.
        let last_good = kept::safe_root(logins).map(|root| root.join(LAST_GOOD));
        let (time, bad) = match written {
            None => (Some(KEEP_TRANSCRIPTS), None),
            Some(v) => match v.as_str().and_then(hgl_ai_kit::settings::parse_duration) {
                Some(time) => (Some(time), None),
                None => {
                    let bad = format!("keep_transcripts is not a duration (`14d`): {v}");
                    let last = match &last_good {
                        Some(file) => Self::read(file),
                        None => Err(format!("{LAST_GOOD} is not read: {UNSAFE_ROOT}")),
                    };
                    match last {
                        Ok(last) => (Some(last.unwrap_or(KEEP_TRANSCRIPTS)), Some(bad)),
                        Err(why) => (None, Some(format!("{bad}; {why}"))),
                    }
                }
            },
        };
        let mut kept = Kept {
            time,
            bad,
            last_good,
        };
        // An older value can be there, and would be in force after a slip once the root is
        // safe again. The default with no file needs no note: a slip gives the same.
        if kept.last_good.is_none() && kept.bad.is_none() {
            let none = std::fs::symlink_metadata(logins.root.join(LAST_GOOD))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if !none || time != Some(KEEP_TRANSCRIPTS) {
                kept.not_noted(UNSAFE_ROOT);
            }
        }
        kept
    }

    /// The last good value in `file`, or none where there is no file.
    fn read(file: &std::path::Path) -> Result<Option<Duration>, String> {
        match kept::read_checked(file) {
            Ok(bytes) => std::str::from_utf8(&bytes)
                .ok()
                .and_then(hgl_ai_kit::settings::parse_duration)
                .map(Some)
                .ok_or_else(|| format!("{LAST_GOOD} does not contain a duration")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {LAST_GOOD}: {e}")),
        }
    }

    /// The good value that is still to be noted: a bad one after it would give another.
    fn unnoted(&self) -> Option<Duration> {
        let time = self.time.filter(|_| self.bad.is_none())?;
        let last =
            Self::read(self.last_good.as_deref()?).map(|last| last.unwrap_or(KEEP_TRANSCRIPTS));
        (last != Ok(time)).then_some(time)
    }

    /// Note in `root` a good value that comes into force, read under the `lock` of `root`.
    fn note(&mut self, root: &std::path::Path, _lock: &kept::Lock) {
        if let Some(time) = self.unnoted() {
            let text = format!("{}s", time.as_secs());
            if let Err(e) = kept::write_atomic(root, LAST_GOOD, text.as_bytes()) {
                self.not_noted(&e.to_string());
            }
        }
    }

    /// `note` for `health`: what would keep a command from noting the value, without a write.
    fn foresee(&mut self) {
        if self.unnoted().is_none() {
            return;
        }
        let root = self.last_good.as_deref().and_then(std::path::Path::parent);
        if let Some(Err(e)) = root.map(|root| kept::foresee(root, LAST_GOOD)) {
            self.not_noted(&e.to_string());
        }
    }

    /// A value that cannot be noted deletes nothing: a slip after it would delete what it
    /// keeps.
    fn not_noted(&mut self, why: &str) {
        self.time = None;
        self.bad = Some(format!("cannot write {LAST_GOOD}: {why}"));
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
        let beside = probe.saturating_add(renewal::CLI_RENEWS);
        let every = read(
            "usage_every",
            &s.usage_every,
            USAGE_EVERY,
            &|d| !d.is_zero() && d.saturating_add(beside) <= RENEW_BEFORE_MOST,
            "that fits in 4h".into(),
        );
        let least = every.saturating_add(beside);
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
    /// The wait settings that keep their last good value.
    pub kept: kept::Kept,
    pub renew_before: Duration,
    pub renew_before_least: Duration,
    /// Why a value in force is not the one written.
    pub renew_before_bad: Option<String>,
    pub keep_transcripts: Kept,
}

const UNSAFE_ROOT: &str = "the logins root is not safe";

const USAGE: &str = "usage_timeout";
const USAGE_TIMEOUT: Duration = Duration::from_secs(120);
const LOGIN: &str = "login_timeout";
const CLEANUP: &str = "cleanup_timeout";
const DRAIN: &str = "drain_timeout";

impl Config {
    /// How long one usage or version probe may take.
    pub fn usage_timeout(&self) -> Duration {
        self.kept.get(USAGE, USAGE_TIMEOUT)
    }

    /// How long one sign-in may take.
    pub fn login_timeout(&self) -> Duration {
        self.kept.get(LOGIN, login::TIMEOUT)
    }

    /// The waits in force after a CLI's exit.
    pub fn cleanup(&self) -> child::Cleanup {
        let default = child::Cleanup::default();
        child::Cleanup {
            gone: self.kept.get(CLEANUP, default.gone),
            drain: self.kept.get(DRAIN, default.drain),
        }
    }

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
        let kept = Self::resolve_kept(s);
        let renewal = Renewal::of(s, kept.get(USAGE, USAGE_TIMEOUT));
        let logins = Logins {
            root: logins,
            native: home.as_ref().map(|h| h.join(".claude")),
        };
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
            logins,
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
            kept,
            renew_before: renewal.before,
            renew_before_least: renewal.least,
            renew_before_bad: renewal.bad,
            keep_transcripts,
        })
    }

    fn resolve_kept(s: &Settings) -> kept::Kept {
        let default = child::Cleanup::default();
        let mut kept = kept::Kept::default();
        kept.set_positive(USAGE, s.usage_timeout.as_ref(), USAGE_TIMEOUT);
        kept.set_positive(LOGIN, s.login_timeout.as_ref(), login::TIMEOUT);
        kept.set(CLEANUP, s.cleanup_timeout.as_ref(), default.gone);
        kept.set(DRAIN, s.drain_timeout.as_ref(), default.drain);
        kept
    }

    fn apply_renewal(&mut self, s: &Settings) {
        let renewal = Renewal::of(s, self.usage_timeout());
        self.renew_before = renewal.before;
        self.renew_before_least = renewal.least;
        self.renew_before_bad = renewal.bad;
    }

    /// `[seat-claude]` of `path`; a host file that is not there is an empty table.
    pub fn load(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        Self::load_with(ctx, || Self::read(path))
    }

    /// `load` for `health`: it makes, locks and writes nothing.
    pub fn look(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        let defaults = Self::resolve_kept(&Settings::default());
        let settings = Self::read(path)?;
        let mut seen = Self::resolve(&settings, ctx)?;
        seen.kept.recall(&seen.logins, defaults.good());
        seen.keep_transcripts.foresee();
        seen.apply_renewal(&settings);
        Ok(seen)
    }

    fn read(path: &std::path::Path) -> anyhow::Result<Settings> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(hgl_ai_kit::settings::parse_at(&text, path, UNIT)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => anyhow::bail!("reading {}: {e}", path.display()),
        }
    }

    /// `load`, from settings that can change between two calls of `read`.
    fn load_with(
        ctx: &Ctx,
        mut read: impl FnMut() -> anyhow::Result<Settings>,
    ) -> anyhow::Result<Self> {
        let defaults = Self::resolve_kept(&Settings::default());
        loop {
            let settings = read()?;
            let mut seen = Self::resolve(&settings, ctx)?;
            let unkept = seen.kept.recall(&seen.logins, defaults.good());
            let unnoted = seen.keep_transcripts.unnoted().is_some();
            if !unkept && !unnoted {
                seen.apply_renewal(&settings);
                return Ok(seen);
            }
            let Some((root, lock)) = kept::lock(&seen.logins) else {
                if unnoted {
                    seen.keep_transcripts
                        .not_noted("the settings cannot be locked");
                }
                seen.apply_renewal(&settings);
                return Ok(seen);
            };
            // What was read before the lock may be older than what another
            // command has kept meanwhile. Only a read under it is in order.
            let settings = read()?;
            let mut now = Self::resolve(&settings, ctx)?;
            if kept::safe_root(&now.logins).as_deref() != Some(root.as_path()) {
                continue;
            }
            if now.kept.recall(&now.logins, defaults.good()) {
                now.kept.keep(&root, &lock);
            }
            now.keep_transcripts.note(&root, &lock);
            now.apply_renewal(&settings);
            return Ok(now);
        }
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
    let (ok, bytes) = child::output(cmd, MAX_VERSION_OUTPUT, cfg.usage_timeout(), cfg.cleanup())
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
            (
                kept.time.map(|time| time.as_secs() / 86_400),
                kept.bad.is_some(),
            )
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
            assert_eq!(read(line), (Some(days), bad), "{line}");
        }

        let last_good = d.path().join(".keep_transcripts");
        std::fs::write(&last_good, "invalid").unwrap();
        assert_eq!(read("keep_transcripts = 3"), (None, true));
        assert_eq!(std::fs::read_to_string(&last_good).unwrap(), "invalid");
        std::fs::remove_file(&last_good).unwrap();
        std::fs::create_dir(&last_good).unwrap();
        assert_eq!(read("keep_transcripts = 3"), (None, true));
        assert!(last_good.is_dir());
        // A good one that cannot be noted is not in force.
        assert_eq!(read("keep_transcripts = \"30d\""), (None, true));
    }

    /// hgl-ai#7901: a command that read the host file before another noted a longer time
    /// does not put the shorter one back, and a slip after it deletes nothing.
    #[test]
    fn a_slow_command_undoes_no_longer_time_for_transcripts() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap().join("logins");
        let login = root.join("claude-a");
        let ended = login.join("sessions/.ended/worker.impl.demo.12.1.20261201T000000000Z");
        hgl_ai_kit::adaptor::login::private_dir(&ended).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-21T00:00:00Z")
            .unwrap()
            .to_utc();
        let at = |time: &str| Settings {
            logins: Some(root.to_str().unwrap().into()),
            keep_transcripts: Some(time.into()),
            ..Settings::default()
        };
        let ctx = Ctx::default();
        let load = |time: &str| Config::load_with(&ctx, || Ok(at(time))).unwrap();
        let days = |c: &Config| c.keep_transcripts.time.map(|t| t.as_secs() / 86_400);

        // It pauses between its first read and the lock.
        let mut reads = 0;
        let slow = Config::load_with(&ctx, || {
            reads += 1;
            if reads == 1 {
                assert_eq!(days(&load("30d")), Some(30));
                return Ok(at("0d"));
            }
            Ok(at("30d"))
        })
        .unwrap();
        assert_eq!((days(&slow), reads), (Some(30), 2));
        assert_eq!(days(&load("soon")), Some(30));

        // It pauses after its load: what it does later notes nothing.
        let slow = load("0d");
        load("30d");
        let other = root.join("claude-b");
        std::fs::create_dir_all(&other).unwrap();
        crate::commands::expire(&slow, &other, now);
        let slip = load("soon");
        assert_eq!(days(&slip), Some(30));
        crate::commands::expire(&slip, &login, now);
        assert!(ended.is_dir());
    }

    /// The time noted by an earlier version holds. In a root that is not safe none is read
    /// or noted, and neither a good one nor a bad one deletes anything.
    #[test]
    fn a_time_for_transcripts_is_noted_in_a_safe_root_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let (host, root) = (home.join("host.toml"), home.join("logins"));
        let last_good = root.join(LAST_GOOD);
        let mode = |path: &std::path::Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let both = |time: &str| {
            let logins = root.display();
            let text =
                format!("[seat-claude]\nlogins = \"{logins}\"\nkeep_transcripts = \"{time}\"\n");
            std::fs::write(&host, text).unwrap();
            [Config::look, Config::load].map(|read| {
                let kept = read(&host, &Ctx::default()).unwrap().keep_transcripts;
                (kept.time.map(|t| t.as_secs() / 86_400), kept.bad)
            })
        };
        std::fs::create_dir(&root).unwrap();
        mode(&root, 0o700);
        std::fs::write(&last_good, "7776000s").unwrap();
        mode(&last_good, 0o600);
        for (time, bad) in both("soon") {
            assert!(time == Some(90) && bad.is_some(), "{time:?} {bad:?}");
        }

        mode(&root, 0o775);
        // The default is no exception while another time is noted.
        for written in ["soon", "30d", "14d"] {
            for (time, bad) in both(written) {
                let bad = bad.unwrap();
                assert!(time.is_none() && bad.contains(UNSAFE_ROOT), "{bad}");
            }
        }
        assert_eq!(std::fs::read_to_string(&last_good).unwrap(), "7776000s");
        // Once the root is safe the good one is noted, and holds after a slip.
        mode(&root, 0o700);
        assert_eq!(both("30d")[1], (Some(30), None));
        assert_eq!(both("soon")[1].0, Some(30));
        std::fs::remove_file(&last_good).unwrap();
        std::fs::remove_file(root.join(".hgl-settings.lock")).unwrap();

        // With none noted the default needs no note; another time does.
        mode(&root, 0o775);
        assert_eq!(both("14d"), [(Some(14), None), (Some(14), None)]);
        assert!(both("30d").iter().all(|(time, _)| time.is_none()));
        assert!(!last_good.exists());
        assert!(!root.join(".hgl-settings.lock").exists());
    }

    /// Review of hgl-ai#7905: what is no regular file in place of the noted time holds up
    /// no command and gives no time, and a good one replaces it.
    #[test]
    fn a_substituted_time_for_transcripts_is_not_read() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap().join("logins");
        hgl_ai_kit::adaptor::login::private_dir(&root).unwrap();
        let last_good = root.join(LAST_GOOD);
        let elsewhere = d.path().join("elsewhere");
        std::fs::write(&elsewhere, "90d").unwrap();
        let load = |time: Option<&str>| {
            let settings = Settings {
                logins: Some(root.to_str().unwrap().into()),
                keep_transcripts: time.map(Into::into),
                ..Settings::default()
            };
            let load = Config::load_with(&Ctx::default(), || Ok(settings.clone()));
            let time = load.unwrap().keep_transcripts.time;
            time.map(|t| t.as_secs() / 86_400)
        };
        let fifo = || {
            let name = std::ffi::CString::new(last_good.to_str().unwrap()).unwrap();
            // SAFETY: the name is a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        };
        let link = || std::os::unix::fs::symlink(&elsewhere, &last_good).unwrap();
        for plant in [&fifo as &dyn Fn(), &link] {
            for (good, days) in [(None, 14), (Some("90d"), 90)] {
                plant();
                assert_eq!(load(Some("soon")), None);
                assert_eq!(load(good), Some(days));
                assert!(last_good.symlink_metadata().unwrap().is_file());
                assert_eq!(load(Some("soon")), Some(days));
                std::fs::remove_file(&last_good).unwrap();
            }
        }
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "90d");
    }

    #[test]
    fn settings_resolve_and_refuse_what_they_do_not_know() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let logins = d.path().join("logins");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), d.path().into());
        let defaults = Config::load(&host, &ctx).unwrap();
        assert_eq!(
            defaults.program,
            PathBuf::from("claude"),
            "no host file: the defaults"
        );
        assert_eq!(defaults.usage_timeout(), Duration::from_secs(120));
        assert_eq!(defaults.login_timeout(), Duration::from_secs(900));
        assert_eq!(defaults.cleanup().gone, Duration::from_secs(5));
        assert_eq!(defaults.cleanup().drain, Duration::from_secs(2));
        let text = format!(
            "[seat-claude]\nlogins = \"{}\"\nprogram = \"/bin/claude\"\nhost = \"h\"\nusage_timeout = \"30s\"\nlogin_timeout = \"5m\"\ncleanup_timeout = \"9s\"\ndrain_timeout = \"4s\"\n",
            logins.display()
        );
        std::fs::write(&host, text).unwrap();
        let c = Config::load(&host, &ctx).unwrap();
        assert_eq!(c.logins.root, logins);
        assert_eq!(c.host, "h");
        assert_eq!(c.usage_timeout(), Duration::from_secs(30));
        assert_eq!(c.login_timeout(), Duration::from_secs(300));
        assert_eq!(c.cleanup().gone, Duration::from_secs(9));
        assert_eq!(c.cleanup().drain, Duration::from_secs(4));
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

    /// A bad or zero edit of a wait stops no command: the last good one stays in force.
    #[test]
    fn a_bad_or_zero_cleanup_setting_keeps_the_last_good_one() {
        use std::os::unix::fs::PermissionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        let write_kept = |content: &str| {
            let path = root.join(kept::FILE);
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        // The waits in force, and how many of the file's values are bad.
        let load = |settings: &str| {
            let text = format!(
                "[seat-claude]\nlogins = \"{}\"\n{settings}\n",
                root.display()
            );
            std::fs::write(&host, text).unwrap();
            let c = Config::load(&host, &ctx).unwrap();
            let cleanup = c.cleanup();
            (
                cleanup.gone.as_secs(),
                cleanup.drain.as_secs(),
                c.kept.bad().count(),
            )
        };
        assert_eq!(load("cleanup_timeout = \"soon\""), (5, 2, 1), "none before");
        assert_eq!(load("cleanup_timeout = \"0s\""), (5, 2, 1), "zero");
        assert_eq!(load("drain_timeout = 0"), (5, 2, 1), "numeric zero");
        assert_eq!(load(""), (5, 2, 0));
        assert!(!root.exists(), "the defaults need no file");
        assert_eq!(load("cleanup_timeout = \"9s\""), (9, 2, 0));
        for bad in [
            "\"soon\"",
            "\"0s\"",
            "\"0m\"",
            "0",
            "true",
            "-1",
            "\"\"",
            "\"99999999999999999999s\"",
            "[1]",
        ] {
            let setting = format!("cleanup_timeout = {bad}");
            assert_eq!(load(&setting), (9, 2, 1), "{bad}");
        }
        // No wait ends after this one, though it is a duration.
        let endless = format!("cleanup_timeout = \"{}s\"", u64::MAX);
        assert_eq!(load(&endless), (9, 2, 1));
        // A good value beside a bad one is kept too.
        let both = |drain: &str| format!("cleanup_timeout = \"soon\"\ndrain_timeout = {drain}");
        assert_eq!(load(&both("3")), (9, 3, 1));
        assert_eq!(load(&both("\"late\"")), (9, 3, 2));
        assert_eq!(load(&both("\"0s\"")), (9, 3, 2));
        // Without the settings the defaults are the good values again.
        assert_eq!(load(""), (5, 2, 0));
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
        // A damaged file of last values stops nothing and is replaced.
        write_kept("x");
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
        assert_eq!(load("drain_timeout = \"4s\""), (5, 4, 0));
        assert_eq!(load("drain_timeout = \"0s\""), (5, 4, 1));
        // A manually tampered zero value in the kept file is never adopted.
        write_kept(
            r#"{"cleanup_timeout":{"secs":0,"nanos":0},"drain_timeout":{"secs":0,"nanos":0}}"#,
        );
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
    }

    /// A bad or zero usage_timeout or login_timeout stops no command: the last good
    /// one stays in force and `kept.bad()` records the fault.
    #[test]
    fn a_bad_or_zero_usage_or_login_timeout_keeps_the_last_good_one() {
        use std::os::unix::fs::PermissionsExt as _;

        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        let write_kept = |content: &str| {
            let path = root.join(kept::FILE);
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let load = |settings: &str| {
            let dir = root.display();
            let text = format!("[seat-claude]\nlogins = \"{dir}\"\n{settings}\n");
            std::fs::write(&host, text).unwrap();
            let c = Config::load(&host, &ctx).unwrap();
            (
                c.usage_timeout().as_secs(),
                c.login_timeout().as_secs(),
                c.kept.bad().count(),
            )
        };
        assert_eq!(load("usage_timeout = \"soon\""), (120, 900, 1));
        assert_eq!(load("login_timeout = \"0s\""), (120, 900, 1));
        assert_eq!(load(""), (120, 900, 0));
        assert!(!root.exists(), "the defaults need no file");

        assert_eq!(
            load("usage_timeout = \"45s\"\nlogin_timeout = \"10m\""),
            (45, 600, 0)
        );
        let endless = format!("\"{}s\"", u64::MAX);
        for bad in [
            "\"soon\"",
            "true",
            "-1",
            "\"\"",
            "\"0s\"",
            "\"0m\"",
            "\"0h\"",
            "\"0d\"",
            "\"0\"",
            "0",
            "\"99999999999999999999s\"",
            "[1]",
            endless.as_str(),
        ] {
            let usage = format!("usage_timeout = {bad}\nlogin_timeout = \"10m\"");
            assert_eq!(load(&usage), (45, 600, 1), "usage_timeout = {bad}");
            let login = format!("usage_timeout = \"45s\"\nlogin_timeout = {bad}");
            assert_eq!(load(&login), (45, 600, 1), "login_timeout = {bad}");
        }
        // A good value beside a bad one is kept too.
        assert_eq!(
            load("usage_timeout = \"0s\"\nlogin_timeout = 300"),
            (45, 300, 1)
        );
        assert_eq!(
            load("usage_timeout = \"bad\"\nlogin_timeout = \"0m\""),
            (45, 300, 2)
        );
        // Removing the settings restores the defaults as the good values.
        assert_eq!(load(""), (120, 900, 0));
        assert_eq!(
            load("usage_timeout = \"0s\"\nlogin_timeout = \"0s\""),
            (120, 900, 2)
        );
        // A manually tampered zero value in the kept file is never adopted.
        write_kept(
            r#"{"usage_timeout":{"secs":0,"nanos":0},"login_timeout":{"secs":0,"nanos":0}}"#,
        );
        assert_eq!(
            load("usage_timeout = \"soon\"\nlogin_timeout = \"soon\""),
            (120, 900, 2)
        );
        // Renewal bounds follow the recalled last-good `usage_timeout` in load and look.
        assert_eq!(load("usage_timeout = \"20m\""), (1200, 900, 0));
        let dir = root.display();
        let bad = format!("[seat-claude]\nlogins = \"{dir}\"\nusage_timeout = \"soon\"\n");
        std::fs::write(&host, bad).unwrap();
        for c in [
            Config::look(&host, &ctx).unwrap(),
            Config::load(&host, &ctx).unwrap(),
        ] {
            assert_eq!(c.usage_timeout(), Duration::from_secs(20 * 60));
            assert_eq!(c.renew_before_least, Duration::from_secs(40 * 60));
            assert_eq!(c.renew_before, Duration::from_secs(40 * 60));
            assert_eq!(c.renew_before_bad, None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn login_deadline_follows_configured_login_timeout() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let root = home.join("logins");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.into());
        let write = |value: &str| {
            let dir = root.display();
            let text = format!("[seat-claude]\nlogins = \"{dir}\"\nlogin_timeout = {value}\n");
            std::fs::write(&host, text).unwrap();
            Config::load(&host, &ctx).unwrap()
        };
        for cfg in [write("\"45s\""), write("\"0s\"")] {
            assert_eq!(cfg.login_timeout(), Duration::from_secs(45));
            let deadline = login::deadline(&cfg);
            tokio::pin!(deadline);
            tokio::select! {
                biased;
                () = &mut deadline => panic!("fired before login_timeout"),
                () = tokio::time::advance(Duration::from_secs(44)) => {}
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::select! {
                biased;
                () = &mut deadline => {}
                () = std::future::ready(()) => panic!("did not fire at login_timeout"),
            }
        }
    }

    /// A command that read the host file before another kept a newer value
    /// does not put the older one back.
    #[test]
    fn a_slow_command_keeps_no_older_setting_over_a_newer_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let logins = |name: &str| home.join(name);
        let at = |root: &str, wait: &str| Settings {
            logins: Some(logins(root).to_str().unwrap().into()),
            cleanup_timeout: Some(wait.into()),
            ..Settings::default()
        };
        let load = |s: &Settings| Config::load_with(&ctx, || Ok(s.clone())).unwrap();
        let gone = |c: &Config| c.cleanup().gone.as_secs();
        let mut reads = 0;
        let slow = Config::load_with(&ctx, || {
            reads += 1;
            if reads == 1 {
                // Between this read and its lock the file changes, and another
                // command runs whole.
                assert_eq!(gone(&load(&at("a", "10s"))), 10);
                return Ok(at("a", "9s"));
            }
            Ok(at("a", "10s"))
        })
        .unwrap();
        assert_eq!((gone(&slow), reads), (10, 2));
        assert_eq!(gone(&load(&at("a", "soon"))), 10);

        // The read that counts is under the lock, of the root it names.
        let locked = |root: &str| {
            let file = kept::open_lock(&logins(root).join(".hgl-settings.lock"));
            matches!(
                file.unwrap().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            )
        };
        let mut reads = 0;
        let moved = Config::load_with(&ctx, || {
            reads += 1;
            match reads {
                1 => return Ok(at("a", "11s")),
                2 => assert!(locked("a")),
                3 => assert!(!locked("a")),
                _ => assert!(locked("b")),
            }
            Ok(at("b", "12s"))
        })
        .unwrap();
        assert_eq!((gone(&moved), reads), (12, 4));
        assert_eq!(gone(&load(&at("a", "soon"))), 10);
        assert_eq!(gone(&load(&at("b", "soon"))), 12);
    }

    /// `look` creates nothing and kept persistence refuses unsafe logins roots.
    #[test]
    fn look_writes_nothing_and_unsafe_roots_are_not_touched() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        std::fs::write(
            &host,
            format!(
                "[seat-claude]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\ndrain_timeout = \"4s\"\n",
                root.display()
            ),
        )
        .unwrap();
        let looked = Config::look(&host, &ctx).unwrap();
        assert_eq!(looked.cleanup().gone, Duration::from_secs(9));
        assert_eq!(looked.cleanup().drain, Duration::from_secs(4));
        assert!(!root.exists());

        // Symlinked or native-overlapping roots are never written through.
        let elsewhere = home.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, Duration::from_secs(9));
        assert_eq!(elsewhere.read_dir().unwrap().count(), 0);
        std::fs::remove_file(&root).unwrap();

        let native = home.join(".claude/logins");
        let text = format!(
            "[seat-claude]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\n",
            native.display()
        );
        std::fs::write(&host, text).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, Duration::from_secs(9));
        assert!(!home.join(".claude").exists());

        // Group/other-writable root is neither read nor written.
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let shared = home.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o775)).unwrap();
        let planted = shared.join(kept::FILE);
        std::fs::write(
            &planted,
            r#"{"cleanup_timeout":{"secs":99,"nanos":0},"drain_timeout":{"secs":88,"nanos":0}}"#,
        )
        .unwrap();
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o600)).unwrap();
        let bad_cfg = format!(
            "[seat-claude]\nlogins = \"{}\"\ncleanup_timeout = \"soon\"\ndrain_timeout = \"0s\"\n",
            shared.display()
        );
        std::fs::write(&host, bad_cfg).unwrap();
        let looked = Config::look(&host, &ctx).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        for c in [looked, loaded] {
            assert_eq!(c.cleanup().gone, Duration::from_secs(5));
            assert_eq!(c.cleanup().drain, Duration::from_secs(2));
        }
        let good_cfg = format!(
            "[seat-claude]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\n",
            shared.display()
        );
        std::fs::write(&host, good_cfg).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, Duration::from_secs(9));
        assert!(!shared.join(".hgl-settings.lock").exists());

        // Foreign-owned root is rejected when running non-root.
        let top = std::path::Path::new("/");
        // SAFETY: geteuid has no preconditions.
        if top.symlink_metadata().unwrap().uid() != unsafe { libc::geteuid() } {
            let foreign = Logins {
                root: top.to_path_buf(),
                native: None,
            };
            assert!(kept::safe_root(&foreign).is_none());
        }

        // A FIFO at the lock path is rejected immediately without blocking.
        let fifo_root = home.join("fifo-root");
        hgl_ai_kit::adaptor::login::private_dir(&fifo_root).unwrap();
        let fifo = fifo_root.join(".hgl-settings.lock");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: the name is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(kept::open_lock(&fifo).is_err());
        let _keep_open = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        assert!(kept::open_lock(&fifo).is_err());
        let fifo_cfg = format!(
            "[seat-claude]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\n",
            fifo_root.display()
        );
        std::fs::write(&host, fifo_cfg).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, Duration::from_secs(9));
    }
}
