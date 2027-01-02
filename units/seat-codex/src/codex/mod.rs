//! The Codex half of the adaptor: what only this vendor's CLI does.
//!
//! The variable, the inherited credentials that a run drops and the sign-in commands are
//! the codex arm of v2's `crates/config/src/login.rs` (`variable`,
//! `overriding_credentials`, `sign_in`; PR #2456).

mod app_server;
pub mod auth;
pub mod capture;
pub mod child;
pub mod command;
pub mod kept;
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
    /// The adaptor's byte budget, independent of the runtime's character limit.
    pub max_prompt: Option<usize>,
    pub max_prompt_chars: Option<usize>,
    /// How long the CLI version probe may take (`2m`), and the read of the current
    /// limits, which has 30 s at most. Any value reads: a bad or zero one leaves
    /// the last good one in force.
    pub usage_timeout: Option<serde_json::Value>,
    /// How long one sign-in may take (`15m`). Any value reads, as for
    /// `usage_timeout`.
    pub login_timeout: Option<serde_json::Value>,
    /// How long the CLI's killed process group may take to go (`5s`).
    pub cleanup_timeout: Option<serde_json::Value>,
    /// How long output may stay open after the CLI's exit (`2s`). Any value of
    /// these two reads: a bad or zero one leaves the last good one in force.
    pub drain_timeout: Option<serde_json::Value>,
    /// How long the transcript of an ended task is kept (`14d`; hgl-ai#4125). Any value is
    /// read: a bad one must not stop the workers ([`Kept`]).
    pub keep_transcripts: Option<serde_json::Value>,
}

/// How long the transcript of an ended task is kept. A bad value must not delete what the
/// last good one keeps, and each command is a process of its own, so that one is in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// `None`: the value before a bad one cannot be read, and nothing is deleted.
    pub time: Option<Duration>,
    /// Why the value in force is not the one written.
    pub bad: Option<String>,
    /// Why a good value could not be kept for the next bad one: nothing is deleted by it.
    pub unsure: Option<String>,
    /// What the next bad value falls back on, where that is known.
    last: Option<Duration>,
}

const KEEP_TRANSCRIPTS: Duration = Duration::from_secs(14 * 86_400);
/// No account's name begins with a dot.
const LAST_KEPT: &str = ".keep_transcripts";

impl Kept {
    /// The value that the file in `logins` holds. The default needs no file.
    fn last(logins: &Logins) -> Result<Duration, String> {
        let root = kept::safe_root(logins).ok_or("the logins' directory is not safe")?;
        match kept::read_checked(&root.join(LAST_KEPT)) {
            Ok(bytes) => std::str::from_utf8(&bytes)
                .ok()
                .and_then(hgl_ai_kit::settings::parse_duration)
                .ok_or_else(|| "it holds no duration".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(KEEP_TRANSCRIPTS),
            Err(e) => Err(e.to_string()),
        }
    }

    fn of(written: &Option<serde_json::Value>, logins: &Logins) -> Self {
        let last = Self::last(logins);
        let known = last.as_ref().ok().copied();
        let (time, bad) = match written {
            None => (Some(KEEP_TRANSCRIPTS), None),
            Some(v) => match v.as_str().and_then(hgl_ai_kit::settings::parse_duration) {
                Some(time) => (Some(time), None),
                None => {
                    let bad = format!("keep_transcripts is not a duration (`14d`): {v}");
                    match last {
                        Ok(time) => (Some(time), Some(bad)),
                        Err(e) => {
                            let file = logins.root.join(LAST_KEPT);
                            let file = file.display();
                            (None, Some(format!("{bad}; the last good one, {file}: {e}")))
                        }
                    }
                }
            },
        };
        Kept {
            time,
            bad,
            unsure: None,
            last: known,
        }
    }

    /// The good value in force, where the file does not have it.
    fn unsaved(&self) -> Option<Duration> {
        self.time
            .filter(|time| self.bad.is_none() && self.last != Some(*time))
    }

    /// Say without a write whether [`Kept::save`] would fail.
    fn foresee(&mut self, logins: &Logins) {
        if self.unsaved().is_some()
            && let Some(why) = kept::obstacle(logins, LAST_KEPT)
        {
            self.unsure = Some(format!("keep_transcripts cannot be kept: {why}"));
        }
    }

    /// Keep a good value, read under the lock of the settings in `root`.
    fn save(&mut self, root: &std::path::Path, _lock: &kept::Lock) {
        use std::io::Write as _;
        let Some(time) = self.unsaved() else { return };
        let saved = tempfile::NamedTempFile::new_in(root).and_then(|mut part| {
            write!(part, "{}s", time.as_secs())?;
            Ok(part.persist(root.join(LAST_KEPT))?)
        });
        if let Err(e) = saved {
            self.unsure = Some(format!("keep_transcripts cannot be kept: {e}"));
        }
    }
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
    pub max_prompt: usize,
    pub max_prompt_chars: usize,
    /// The wait settings that keep their last good value.
    pub kept: kept::Kept,
    pub keep_transcripts: Kept,
}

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
            None => expand("~")?.join(".config/hgl-ai/seat-codex/logins"),
        };
        let logins = Logins {
            root: logins,
            native: home.as_ref().map(|h| h.join(".codex")),
        };
        let keep_transcripts = Kept::of(&s.keep_transcripts, &logins);
        let mut limits = Limits::default();
        if let Some(n) = s.max_line {
            limits.max_line = n;
        }
        let max_prompt = s.max_prompt.unwrap_or(run::MAX_PROMPT);
        anyhow::ensure!(
            (1..=run::MAX_PROMPT).contains(&max_prompt),
            "[{UNIT}] max_prompt must be between 1 and {} bytes",
            run::MAX_PROMPT
        );
        let max_prompt_chars = s.max_prompt_chars.unwrap_or(run::DEFAULT_PROMPT_CHARS);
        anyhow::ensure!(
            (1..=run::MAX_PROMPT).contains(&max_prompt_chars),
            "[{UNIT}] max_prompt_chars must be between 1 and {} characters",
            run::MAX_PROMPT
        );
        Ok(Config {
            env: LOGIN_ENV.inherited(ctx),
            login_dir: LOGIN_DIR,
            logins,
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
            max_prompt,
            max_prompt_chars,
            kept: Self::resolve_kept(s),
            keep_transcripts,
        })
    }

    fn resolve_kept(s: &Settings) -> kept::Kept {
        let default = child::Cleanup::default();
        let mut kept = kept::Kept::default();
        kept.set(USAGE, s.usage_timeout.as_ref(), USAGE_TIMEOUT);
        kept.set(LOGIN, s.login_timeout.as_ref(), login::TIMEOUT);
        kept.set(CLEANUP, s.cleanup_timeout.as_ref(), default.gone);
        kept.set(DRAIN, s.drain_timeout.as_ref(), default.drain);
        kept
    }

    /// `[seat-codex]` of `path`; a host file that is not there is an empty table.
    pub fn load(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        Self::load_with(ctx, || Self::read(path))
    }

    /// `load` for `health`: it makes, locks and writes nothing.
    pub fn look(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        let defaults = Self::resolve_kept(&Settings::default());
        let mut seen = Self::resolve(&Self::read(path)?, ctx)?;
        seen.kept.recall(&seen.logins, defaults.good());
        seen.keep_transcripts.foresee(&seen.logins);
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
            let mut seen = Self::resolve(&read()?, ctx)?;
            let unsaved = seen.keep_transcripts.unsaved().is_some();
            if !seen.kept.recall(&seen.logins, defaults.good()) && !unsaved {
                return Ok(seen);
            }
            let Some((root, lock)) = kept::lock(&seen.logins) else {
                if unsaved {
                    let why = "keep_transcripts cannot be kept: no lock in the logins' directory";
                    seen.keep_transcripts.unsure = Some(why.into());
                }
                return Ok(seen);
            };
            // What was read before the lock may be older than what another
            // command has kept meanwhile. Only a read under it is in order.
            let mut now = Self::resolve(&read()?, ctx)?;
            if kept::safe_root(&now.logins).as_deref() != Some(root.as_path()) {
                continue;
            }
            if now.kept.recall(&now.logins, defaults.good()) {
                now.kept.keep(&root, &lock);
            }
            now.keep_transcripts.save(&root, &lock);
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

/// The most of `codex --version`'s output read.
const MAX_VERSION_OUTPUT: usize = 4096;

/// The CLI's version (`codex --version`: `codex-cli 0.172.0`).
pub async fn version(cfg: &Config) -> Result<String, NoVersion> {
    use child::Failure;
    let mut cmd = unattended::command(&cfg.program, &cfg.env, UNATTENDED)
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

    /// hgl-ai#4125: a slip in the setting deletes nothing that the value before it keeps.
    #[test]
    fn a_bad_time_for_transcripts_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let read = |line: &str| {
            let logins = d.path().display();
            let text = format!("[seat-codex]\nlogins = \"{logins}\"\n{line}\n");
            std::fs::write(&host, text).unwrap();
            let kept = Config::load(&host, &Ctx::default())
                .unwrap()
                .keep_transcripts;
            (kept.time.map(|t| t.as_secs() / 86_400), kept.bad.is_some())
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
        // The one before is not known: no other takes its place, until a good one comes.
        let last = d.path().join(".keep_transcripts");
        std::fs::write(&last, "x").unwrap();
        assert_eq!(read("keep_transcripts = \"soon\""), (None, true));
        std::fs::remove_file(&last).unwrap();
        std::fs::create_dir(&last).unwrap();
        assert_eq!(read("keep_transcripts = \"soon\""), (None, true));
        // A good one that cannot be kept deletes nothing either.
        let unkept = Config::load_with(&Ctx::default(), || {
            Ok(Settings {
                logins: Some(d.path().to_str().unwrap().into()),
                keep_transcripts: Some("1d".into()),
                ..Settings::default()
            })
        });
        assert!(unkept.unwrap().keep_transcripts.unsure.is_some());
        std::fs::remove_dir(&last).unwrap();
        // A FIFO holds no command up, and a good value takes its place.
        let fifo = std::ffi::CString::new(last.to_str().unwrap()).unwrap();
        // SAFETY: the name is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(read("keep_transcripts = \"soon\""), (None, true));
        assert_eq!(read(""), (Some(14), false));
        assert!(last.is_file());
        assert_eq!(read("keep_transcripts = \"30d\""), (Some(30), false));
        assert_eq!(read("keep_transcripts = \"soon\""), (Some(30), true));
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
            PathBuf::from("codex"),
            "no host file: the defaults"
        );
        assert_eq!(defaults.usage_timeout(), Duration::from_secs(120));
        assert_eq!(defaults.login_timeout(), Duration::from_secs(900));
        let text = format!(
            "[seat-codex]\nlogins = \"{}\"\nprogram = \"/bin/codex\"\nhost = \"h\"\nusage_timeout = \"30s\"\nlogin_timeout = \"5m\"\ncleanup_timeout = \"9s\"\ndrain_timeout = \"4s\"\n",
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
        std::fs::write(&host, "[seat-codex]\nlogin = \"/l\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err());
        std::fs::write(&host, "[seat-codex]\nhost = \"\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err(), "an empty host");
    }

    /// A bad or zero edit of a wait stops no command: the last good one stays in force.
    #[test]
    fn a_bad_or_zero_cleanup_setting_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        // The waits in force, and how many of the file's values are bad.
        let load = |settings: &str| {
            let text = format!(
                "[seat-codex]\nlogins = \"{}\"\n{settings}\n",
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
        std::fs::write(root.join(kept::FILE), "x").unwrap();
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
        assert_eq!(load("drain_timeout = \"4s\""), (5, 4, 0));
        assert_eq!(load("drain_timeout = \"0s\""), (5, 4, 1));
        // A manually tampered zero value in the kept file is never adopted.
        std::fs::write(
            root.join(kept::FILE),
            r#"{"cleanup_timeout":{"secs":0,"nanos":0},"drain_timeout":{"secs":0,"nanos":0}}"#,
        )
        .unwrap();
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
    }

    /// A bad or zero usage_timeout or login_timeout stops no command: the last good
    /// one stays in force and `kept.bad()` records the fault.
    #[test]
    fn a_bad_or_zero_usage_or_login_timeout_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        let load = |settings: &str| {
            let text = format!(
                "[seat-codex]\nlogins = \"{}\"\n{settings}\n",
                root.display()
            );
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
            let setting = format!("usage_timeout = {bad}\nlogin_timeout = \"10m\"");
            assert_eq!(load(&setting), (45, 600, 1), "usage_timeout = {bad}");
            let setting = format!("usage_timeout = \"45s\"\nlogin_timeout = {bad}");
            assert_eq!(load(&setting), (45, 600, 1), "login_timeout = {bad}");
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
        // Even a zero duration written into `.hgl-settings.json` is never adopted.
        let mut zero = kept::Good::new();
        zero.insert(USAGE.into(), Duration::ZERO);
        zero.insert(LOGIN.into(), Duration::ZERO);
        std::fs::write(root.join(kept::FILE), serde_json::to_vec(&zero).unwrap()).unwrap();
        assert_eq!(
            load("usage_timeout = \"soon\"\nlogin_timeout = \"soon\""),
            (120, 900, 2)
        );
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
            let root = root.display();
            let text = format!("[seat-codex]\nlogins = \"{root}\"\nlogin_timeout = {value}\n");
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

    /// hgl-ai#7496: nor an older time for the transcripts, which would delete them at the
    /// next slip in the setting.
    #[test]
    fn a_slow_command_shortens_no_newer_time_for_transcripts() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let ctx = Ctx::default();
        let keep = |time: &str| Settings {
            logins: Some(root.to_str().unwrap().into()),
            keep_transcripts: Some(time.into()),
            ..Settings::default()
        };
        let days = |c: Config| {
            assert_eq!(c.keep_transcripts.unsure, None);
            c.keep_transcripts.time.unwrap().as_secs() / 86_400
        };
        let load = |time: &str| days(Config::load_with(&ctx, || Ok(keep(time))).unwrap());
        // As an earlier version left it.
        std::fs::write(root.join(".keep_transcripts"), "7776000s").unwrap();
        assert_eq!(load("soon"), 90);
        let mut reads = 0;
        let slow = Config::load_with(&ctx, || {
            reads += 1;
            if reads > 1 {
                return Ok(keep("30d"));
            }
            assert_eq!(load("30d"), 30);
            Ok(keep("0d"))
        });
        assert_eq!((days(slow.unwrap()), reads), (30, 2));
        assert_eq!(load("soon"), 30);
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
                "[seat-codex]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\ndrain_timeout = \"4s\"\n",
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

        let native = home.join(".codex/logins");
        let text = format!(
            "[seat-codex]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\n",
            native.display()
        );
        std::fs::write(&host, text).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, Duration::from_secs(9));
        assert!(!home.join(".codex").exists());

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
            "[seat-codex]\nlogins = \"{}\"\ncleanup_timeout = \"soon\"\ndrain_timeout = \"0s\"\n",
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
            "[seat-codex]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\n",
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
            "[seat-codex]\nlogins = \"{}\"\ncleanup_timeout = \"9s\"\n",
            fifo_root.display()
        );
        std::fs::write(&host, fifo_cfg).unwrap();
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.cleanup().gone, Duration::from_secs(9));
    }
}
