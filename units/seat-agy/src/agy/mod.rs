//! The Agy half of the adaptor: what only this vendor's CLI does.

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

use hgl_ai_kit::adaptor::login::{LoginError, Logins};
use hgl_ai_kit::adaptor::proc::{Limits, LoginEnv};
use hgl_ai_kit::adaptor::unattended;

/// The runtime, as the contracts name it.
pub const RUNTIME: &str = "agy";
/// The unit, and its table of the host file.
pub const UNIT: &str = "seat-agy";

/// cmd.seat.run.v1 limits the complete result diagnostic to 500 characters.
pub(crate) fn run_error(message: &str) -> String {
    message.chars().take(500).collect()
}

// The only login is the selected OS user's saved file login.
const LOGIN_ENV: LoginEnv<'static> = LoginEnv {
    exclude: &[
        "GEMINI_API_KEY",
        "CODEX_HOME",
        "CODEX_API_KEY",
        "OPENAI_API_KEY",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "HGL_AI_HUB_CREDENTIAL",
        "HGL_AI_FORGE_TOKEN",
        "XDG_CONFIG_HOME",
        "CARGO_HOME",
        "GIT_CONFIG_GLOBAL",
        "GH_CONFIG_DIR",
    ],
    exclude_prefixes: &[
        "ANTIGRAVITY_",
        "AGY_",
        "GOOGLE_",
        "ANTHROPIC_",
        "CLAUDE_",
        "NATS_",
    ],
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
    ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
];

/// `[seat-agy]` of the host file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Name of the single native login on this OS user.
    pub account: Option<String>,
    /// The OS user's home, which holds the native login and toolchain: an
    /// absolute path spelled as cap's service HOME. Default `$HOME`. Set it
    /// where a confined launch replaces `HOME` with a scratch directory
    /// (macOS Seatbelt, #2793).
    pub home: Option<String>,
    /// Where the adaptor keeps bindings. `~/` is the home
    /// directory. Default the home's `.config/hgl-ai/seat-agy/logins`.
    pub logins: Option<String>,
    /// The CLI; default `agy` on `PATH`.
    pub program: Option<String>,
    /// The host's label in a usage record; default the host name.
    pub host: Option<String>,
    /// The longest line of the CLI's output kept, in bytes.
    pub max_line: Option<usize>,
    /// Maximum prompt length in bytes (default 160 KiB, ceiling 16 MiB).
    /// setting: 163840 bytes | file | move: prompt byte limit #7633
    pub max_prompt: Option<usize>,
    /// How long one usage probe may take (`2m`). Any value reads: a bad or zero
    /// one leaves the last good one in force.
    pub usage_timeout: Option<serde_json::Value>,
    /// How long one sign-in may take (`15m`). Any value reads, as for
    /// `usage_timeout`.
    pub login_timeout: Option<serde_json::Value>,
    /// How long the CLI's killed process group may take to go (`5s`).
    pub cleanup_timeout: Option<serde_json::Value>,
    /// How long output may stay open after the CLI's exit (`2s`). Any value of
    /// these two reads: a bad one leaves the last good one in force.
    pub drain_timeout: Option<serde_json::Value>,
    /// How long the transcript of an ended task is kept (`14d`; #4655). Any value reads,
    /// as for those two.
    pub keep_transcripts: Option<serde_json::Value>,
}

/// The settings, resolved.
#[derive(Clone)]
pub struct Config {
    pub env: Vec<(OsString, OsString)>,
    /// The host's `CARGO_HOME`, which `env` leaves out: its binaries go on a
    /// turn's `PATH`, while Cargo's state stays in the binding.
    pub cargo_home: Option<OsString>,
    pub account: Option<String>,
    pub home: PathBuf,
    pub logins: Logins,
    pub program: PathBuf,
    pub host: String,
    pub limits: Limits,
    pub max_prompt: usize,
    /// The settings that keep their last good value.
    pub kept: kept::Kept,
}

const USAGE: &str = "usage_timeout";
const USAGE_TIMEOUT: Duration = Duration::from_secs(120);
const LOGIN: &str = "login_timeout";
const CLEANUP: &str = "cleanup_timeout";
const DRAIN: &str = "drain_timeout";
const TRANSCRIPTS: &str = "keep_transcripts";
const KEEP_TRANSCRIPTS: Duration = Duration::from_secs(14 * 86_400);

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

    /// How long the transcript of an ended task is kept.
    pub fn keep_transcripts(&self) -> Duration {
        self.kept.get(TRANSCRIPTS, KEEP_TRANSCRIPTS)
    }

    pub fn native(&self, account: &str) -> Result<PathBuf, LoginError> {
        if self.account.as_deref() != Some(account) {
            return Err(LoginError::Missing(self.logins.dir(account)));
        }
        let native = self.home.join(auth::NATIVE);
        auth::check_dirs(&native)?;
        Ok(native)
    }

    pub fn check_login(&self, account: &str) -> Result<(), LoginError> {
        let native = self.native(account)?;
        if !auth::safe_login(&native) {
            return Err(LoginError::Unusable("unsafe native login"));
        }
        Ok(())
    }

    pub fn checked(&self, account: &str) -> Result<PathBuf, LoginError> {
        self.check_login(account)?;
        match self.logins.checked(account) {
            Err(LoginError::Missing(_)) => {
                self.logins
                    .create(account)
                    .map_err(|_| LoginError::Unusable("cannot create session root"))?;
                self.logins.checked(account)
            }
            result => result,
        }
    }

    pub fn resolve(s: &Settings, ctx: &Ctx) -> anyhow::Result<Self> {
        let home = match &s.home {
            Some(h) => {
                let h = PathBuf::from(h);
                // Cap compares login link targets byte for byte with the service
                // HOME and opens them without following symlinks, so `/`, `/.`,
                // `//`, a trailing `/` or a symlinked component grants no token read.
                anyhow::ensure!(
                    hgl_ai_kit::adaptor::login::plain_absolute(&h)
                        && h.parent().is_some()
                        && h.components().collect::<PathBuf>().as_os_str() == h.as_os_str(),
                    "[{UNIT}] home: expected a non-root absolute path with no `.`, `..`, \
                     repeated or trailing `/`"
                );
                h
            }
            None => {
                let h = ctx
                    .env
                    .get(OsStr::new("HOME"))
                    .filter(|h| !h.is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
                anyhow::ensure!(
                    hgl_ai_kit::adaptor::login::plain_absolute(&h) && h.parent().is_some(),
                    "expected a non-root absolute HOME"
                );
                h
            }
        };
        check_home_components(&home)?;
        let expand = |p: &str| -> PathBuf {
            if p == "~" {
                home.clone()
            } else if let Some(rest) = p.strip_prefix("~/") {
                home.join(rest)
            } else {
                p.into()
            }
        };
        let logins = match &s.logins {
            Some(p) => expand(p),
            None => home.join(".config/hgl-ai/seat-agy/logins"),
        };
        let mut limits = Limits::default();
        if let Some(n) = s.max_line {
            limits.max_line = n;
        }
        let max_prompt = s.max_prompt.unwrap_or(run::DEFAULT_MAX_PROMPT);
        anyhow::ensure!(
            (1..=run::MAX_PROMPT).contains(&max_prompt),
            "[{UNIT}] max_prompt must be between 1 and {} bytes",
            run::MAX_PROMPT
        );
        let program = match &s.program {
            Some(p) => {
                let program = expand(p);
                anyhow::ensure!(
                    valid_program(&program),
                    "[{UNIT}] program: expected a bare command name or an absolute path: {p}"
                );
                program
            }
            None => PathBuf::from("agy"),
        };
        anyhow::ensure!(
            s.account
                .as_deref()
                .is_none_or(hgl_ai_kit::adaptor::binding::account_ok),
            "invalid account"
        );
        // Every child, Cargo's path and the native login see the same home.
        let mut env = LOGIN_ENV.inherited(ctx);
        env.retain(|(key, _)| key != "HOME");
        env.push(("HOME".into(), home.clone().into()));
        Ok(Config {
            env,
            cargo_home: ctx.env.get(OsStr::new("CARGO_HOME")).cloned(),
            account: s.account.clone(),
            home: home.clone(),
            logins: Logins {
                root: logins,
                native: Some(home.join(auth::NATIVE)),
            },
            program,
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
            kept: Self::resolve_kept(s),
        })
    }

    fn resolve_kept(s: &Settings) -> kept::Kept {
        let default = child::Cleanup::default();
        let mut kept = kept::Kept::default();
        kept.set_positive(USAGE, s.usage_timeout.as_ref(), USAGE_TIMEOUT);
        kept.set_positive(LOGIN, s.login_timeout.as_ref(), login::TIMEOUT);
        kept.set(CLEANUP, s.cleanup_timeout.as_ref(), default.gone);
        kept.set(DRAIN, s.drain_timeout.as_ref(), default.drain);
        kept.set(TRANSCRIPTS, s.keep_transcripts.as_ref(), KEEP_TRANSCRIPTS);
        kept
    }

    /// `[seat-agy]` of `path`; a host file that is not there is an empty table.
    pub fn load(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        Self::load_with(ctx, || Self::read(path))
    }

    /// `load` for `health`: it makes, locks and writes nothing, and says what would keep
    /// the next command from doing so.
    pub fn look(path: &std::path::Path, ctx: &Ctx) -> anyhow::Result<Self> {
        let defaults = Self::resolve_kept(&Settings::default());
        let mut seen = Self::resolve(&Self::read(path)?, ctx)?;
        let root = seen.logins.root.clone();
        if seen.kept.recall(&root, defaults.good()) {
            seen.kept.foresee(&root);
        }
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
            let root = seen.logins.root.clone();
            if !seen.kept.recall(&root, defaults.good()) {
                return Ok(seen);
            }
            let Some(lock) = kept::lock(&root) else {
                seen.kept.unsure = Some("the kept settings cannot be locked".into());
                return Ok(seen);
            };
            // What was read before the lock may be older than what another
            // command has kept meanwhile. Only a read under it is in order.
            let mut now = Self::resolve(&read()?, ctx)?;
            if now.logins.root != root {
                continue;
            }
            if now.kept.recall(&root, defaults.good()) {
                now.kept.keep(&root, &lock);
            }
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

/// The most of `agy --version`'s output read.
const MAX_VERSION_OUTPUT: usize = 4096;

/// The CLI version reported by `agy --version`.
pub async fn version(cfg: &Config) -> Result<String, NoVersion> {
    use child::Failure;
    let mut cmd = unattended::command(&cfg.program, &cfg.env, UNATTENDED)
        .map_err(|e| NoVersion::other(format!("cannot prepare the CLI: {e}")))?;
    cmd.arg("--version").stderr(std::process::Stdio::null());
    let output = child::output(cmd, MAX_VERSION_OUTPUT, cfg.usage_timeout(), cfg.cleanup())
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
    version_of(&String::from_utf8_lossy(&output.stdout))
        .filter(|_| output.ok)
        .ok_or_else(|| NoVersion::other("the CLI gave no version"))
}

/// The version in `agy --version`'s text: its first version word, which begins with a digit
/// and holds a dot (`2.1.0`, `2.1.0-beta.1`, `2.1.0+abc`).
pub fn version_of(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|w| {
            w.starts_with(|c: char| c.is_ascii_digit())
                && w.contains('.')
                && w.len() <= 64
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
        })
        .map(str::to_string)
}

fn check_home_components(h: &std::path::Path) -> anyhow::Result<()> {
    let mut prefix = PathBuf::new();
    for component in h.components() {
        prefix.push(component);
        if matches!(component, std::path::Component::RootDir) {
            continue;
        }
        match std::fs::symlink_metadata(&prefix) {
            Ok(m) if m.is_symlink() => {
                anyhow::bail!(
                    "[{UNIT}] home: `{}` is a symlink; use the canonical path",
                    prefix.display()
                );
            }
            Ok(m) if !m.is_dir() => {
                anyhow::bail!("[{UNIT}] home: `{}` is not a directory", prefix.display());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(e) => {
                anyhow::bail!("[{UNIT}] home: inspecting `{}`: {e}", prefix.display());
            }
        }
    }
    Ok(())
}

fn valid_program(p: &std::path::Path) -> bool {
    if p.is_absolute() {
        return hgl_ai_kit::adaptor::login::plain_absolute(p) && p.file_name().is_some();
    }
    let mut components = p.components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(name)), None) if name == p.as_os_str()
    )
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

    #[test]
    fn exclude_other_credentials() {
        for key in [
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GEMINI_API_KEY",
            "HGL_AI_HUB_CREDENTIAL",
            "ANTIGRAVITY_CONFIG_REL_DIR",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "CARGO_HOME",
            "GIT_CONFIG_GLOBAL",
            "GH_CONFIG_DIR",
        ] {
            assert!(!LOGIN_ENV.allows(key.as_ref()));
        }
        assert!(LOGIN_ENV.allows("HGL_AI_NOTE_TOKEN".as_ref()));
    }

    #[test]
    fn the_version_is_the_first_version_word() {
        assert_eq!(version_of("agy version v1.6.1").as_deref(), Some("1.6.1"));
        assert_eq!(version_of("2.1.332 (Agy)\n").as_deref(), Some("2.1.332"));
        assert_eq!(version_of("agy: not found"), None);
        assert_eq!(version_of(""), None);
        assert_eq!(version_of(". (Agy)"), None);
        assert_eq!(
            version_of("2.1.0-beta.1 (Agy)").as_deref(),
            Some("2.1.0-beta.1")
        );
    }

    #[test]
    fn settings_resolve_and_refuse_what_they_do_not_know() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.into());
        let defaults = Config::load(&host, &ctx).unwrap();
        assert_eq!(
            defaults.program,
            PathBuf::from("agy"),
            "no host file: the defaults"
        );
        assert_eq!(defaults.usage_timeout(), Duration::from_secs(120));
        assert_eq!(defaults.login_timeout(), Duration::from_secs(900));
        assert_eq!(defaults.max_prompt, run::DEFAULT_MAX_PROMPT);
        std::fs::write(
            &host,
            "[seat-agy]\nlogins = \"/l\"\nprogram = \"/bin/agy\"\nhost = \"h\"\nusage_timeout = \"30s\"\nlogin_timeout = \"5m\"\ncleanup_timeout = \"9s\"\n",
        )
        .unwrap();
        let c = Config::load(&host, &ctx).unwrap();
        assert_eq!(c.logins.root, PathBuf::from("/l"));
        assert_eq!(c.host, "h");
        assert_eq!(c.usage_timeout(), Duration::from_secs(30));
        assert_eq!(c.login_timeout(), Duration::from_secs(300));
        assert_eq!(c.cleanup().gone, Duration::from_secs(9));
        assert_eq!(c.cleanup().drain, Duration::from_secs(2), "the default");
        std::fs::write(&host, "[seat-agy]\nlogin = \"/l\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err());
        std::fs::write(&host, "[seat-agy]\nhost = \"\"\n").unwrap();
        assert!(Config::load(&host, &ctx).is_err(), "an empty host");
        for bad in [
            "/", "~", "~/u", "u", "/u/../v", "", "/u/.", "/u/./v", "/u/", "//u", "/u//v",
        ] {
            std::fs::write(&host, format!("[seat-agy]\nhome = \"{bad}\"\n")).unwrap();
            assert!(Config::load(&host, &ctx).is_err(), "home {bad:?}");
        }
        std::fs::write(&host, "[seat-agy]\nhome = \"/u/v\"\n").unwrap();
        let c = Config::load(&host, &ctx).unwrap();
        assert_eq!(c.home.as_os_str(), "/u/v");
        assert_eq!(
            c.logins.native.unwrap().as_os_str(),
            "/u/v/.gemini/antigravity-cli"
        );
    }

    /// A bad edit of a wait stops no command: the last good one stays in force.
    #[test]
    fn a_bad_cleanup_setting_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        // The waits in force, and how many of the file's values are bad.
        let load = |settings: &str| {
            let text = format!("[seat-agy]\nlogins = \"{}\"\n{settings}\n", root.display());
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
        assert_eq!(load(""), (5, 2, 0));
        assert!(!root.exists(), "the defaults need no file");
        assert_eq!(load("cleanup_timeout = \"9s\""), (9, 2, 0));
        for bad in [
            "\"soon\"",
            "true",
            "-1",
            "\"\"",
            "\"99999999999999999999s\"",
            "[1]",
        ] {
            assert_eq!(
                load(&format!("cleanup_timeout = {bad}")),
                (9, 2, 1),
                "{bad}"
            );
        }
        // No wait ends after this one, though it is a duration.
        let endless = format!("cleanup_timeout = \"{}s\"", u64::MAX);
        assert_eq!(load(&endless), (9, 2, 1));
        // A good value beside a bad one is kept too.
        let both = |drain: &str| format!("cleanup_timeout = \"soon\"\ndrain_timeout = {drain}");
        assert_eq!(load(&both("3")), (9, 3, 1));
        assert_eq!(load(&both("\"late\"")), (9, 3, 2));
        // Without the settings the defaults are the good values again.
        assert_eq!(load(""), (5, 2, 0));
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
        // A damaged file of last values stops nothing and is replaced.
        std::fs::write(root.join(kept::FILE), "x").unwrap();
        assert_eq!(load(&both("\"late\"")), (5, 2, 2));
        assert_eq!(load("drain_timeout = \"4s\""), (5, 4, 0));
        assert_eq!(load("drain_timeout = \"late\""), (5, 4, 1));
    }

    /// A bad or zero usage_timeout or login_timeout stops no command: the last good
    /// one stays in force and `kept.bad()` records the fault.
    #[test]
    fn a_bad_usage_or_login_timeout_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        let load = |settings: &str| {
            let text = format!("[seat-agy]\nlogins = \"{}\"\n{settings}\n", root.display());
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
            assert_eq!(
                load(&format!("usage_timeout = {bad}\nlogin_timeout = \"10m\"")),
                (45, 600, 1),
                "usage_timeout = {bad}"
            );
            assert_eq!(
                load(&format!("usage_timeout = \"45s\"\nlogin_timeout = {bad}")),
                (45, 600, 1),
                "login_timeout = {bad}"
            );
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
            let text = format!("[seat-agy]\nlogins = \"{root}\"\nlogin_timeout = {value}\n");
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

    /// #4655: a bad time must not delete what the last good one keeps.
    #[test]
    fn a_bad_time_for_transcripts_keeps_the_last_good_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.clone().into());
        let root = home.join("logins");
        // The days in force, whether the value is bad, and whether they are in doubt.
        let load = |setting: &str| {
            let text = format!("[seat-agy]\nlogins = \"{}\"\n{setting}\n", root.display());
            std::fs::write(&host, text).unwrap();
            let c = Config::load(&host, &ctx).unwrap();
            let days = c.keep_transcripts().as_secs() / 86_400;
            (days, c.kept.bad().count() == 1, c.kept.unsure.is_some())
        };
        for (setting, days, bad) in [
            ("keep_transcripts = \"soon\"", 14, true),
            ("keep_transcripts = \"90d\"", 90, false),
            ("keep_transcripts = \"90 days\"", 90, true),
            ("keep_transcripts = \"\"", 90, true),
            ("keep_transcripts = \"48h\"", 2, false),
            ("keep_transcripts = \"-1d\"", 2, true),
            ("", 14, false),
            ("keep_transcripts = \"0d\"", 0, false),
            ("keep_transcripts = true", 0, true),
        ] {
            assert_eq!(load(setting), (days, bad, false), "{setting}");
        }
        // The last good one is lost: the default is in force, and in doubt.
        std::fs::write(root.join(kept::FILE), "x").unwrap();
        assert_eq!(load("keep_transcripts = \"soon\""), (14, true, true));
        assert_eq!(load("keep_transcripts = \"90d\""), (90, false, false));
        // A good one that cannot be kept is in doubt too.
        std::fs::remove_file(root.join(kept::FILE)).unwrap();
        std::fs::create_dir(root.join(kept::FILE)).unwrap();
        assert_eq!(load("keep_transcripts = \"30d\""), (30, false, true));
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
            let file = session::open_lock(&logins(root).join(".hgl-settings.lock"));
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

    /// #2802: the host's Cargo binaries, but not its Cargo state.
    #[test]
    fn a_turn_finds_the_hosts_cargo_home_only_on_its_path() {
        let ctx = Ctx {
            env: [
                ("HOME", "/u"),
                ("PATH", "/bin"),
                ("CARGO_HOME", "/opt/rust"),
            ]
            .map(|(k, v)| (k.into(), v.into()))
            .into(),
            ..Ctx::default()
        };
        let cfg = Config::resolve(&Settings::default(), &ctx).unwrap();
        let input = command::TurnInput {
            prompt: b"go",
            model: "gemini-4-neon",
            effort: None,
            resume: None,
            cwd: std::path::Path::new("/"),
            writable: &[],
        };
        let spec = command::command(&cfg.program, &input, &cfg.env, cfg.cargo_home.as_deref());
        let path = spec.env.iter().rev().find(|(k, _)| k == "PATH").unwrap();
        assert_eq!(path.1, "/bin:/opt/rust/bin");
        assert!(spec.env.iter().all(|(k, _)| k != "CARGO_HOME"));
    }

    /// #2793: Seatbelt's scratch HOME must not move the native home.
    #[test]
    fn the_home_setting_replaces_a_scratch_home_everywhere() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let user = root.join("user");
        let scratch = root.join("seatbelt-x/home");
        let at = |home: &std::path::Path, setting: Option<&std::path::Path>| {
            let mut ctx = Ctx::default();
            ctx.env.insert("HOME".into(), home.into());
            let s = Settings {
                home: setting.map(|p| p.to_str().unwrap().into()),
                program: Some("~/bin/agy".into()),
                host: Some("h".into()),
                ..Settings::default()
            };
            Config::resolve(&s, &ctx).unwrap()
        };
        let outside = at(&user, None);
        let inside = at(&scratch, Some(&user));
        assert_eq!(at(&scratch, None).home, scratch, "default: HOME");
        for c in [&outside, &inside] {
            assert_eq!(c.home, user);
            assert_eq!(c.logins.native, Some(user.join(auth::NATIVE)));
            assert_eq!(c.logins.root, user.join(".config/hgl-ai/seat-agy/logins"));
            assert_eq!(c.program, user.join("bin/agy"));
            let homes: Vec<_> = c.env.iter().filter(|(k, _)| k == "HOME").collect();
            assert_eq!(homes, [&("HOME".into(), user.clone().into_os_string())]);
        }
        // With no HOME at all, the setting is the home.
        let s = Settings {
            home: Some(user.to_str().unwrap().into()),
            host: Some("h".into()),
            ..Settings::default()
        };
        assert_eq!(Config::resolve(&s, &Ctx::default()).unwrap().home, user);
    }

    /// #2846: cap opens login paths without following symlinks, so a root or
    /// symlinked effective home (explicit `[seat-agy] home` or inherited `HOME`)
    /// would grant no login files.
    #[test]
    fn home_refuses_root_and_symlinked_components() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let dangling = root.join("dangling");
        std::os::unix::fs::symlink(root.join("missing"), &dangling).unwrap();
        let nested = link.join("nested");

        let explicit = |home: &std::path::Path| {
            Config::resolve(
                &Settings {
                    home: Some(home.to_string_lossy().into_owned()),
                    host: Some("h".into()),
                    ..Settings::default()
                },
                &Ctx::default(),
            )
        };
        let inherited = |home: &std::path::Path| {
            let mut ctx = Ctx::default();
            ctx.env.insert("HOME".into(), home.into());
            Config::resolve(
                &Settings {
                    host: Some("h".into()),
                    ..Settings::default()
                },
                &ctx,
            )
        };
        for bad in [
            std::path::Path::new("/"),
            link.as_path(),
            nested.as_path(),
            dangling.as_path(),
        ] {
            assert!(explicit(bad).is_err(), "explicit {}", bad.display());
            assert!(inherited(bad).is_err(), "inherited {}", bad.display());
        }
        assert_eq!(explicit(&real).unwrap().home, real);
        assert_eq!(inherited(&real).unwrap().home, real);
    }

    /// #2816: `[seat-agy] program` allows a bare command name or an absolute path,
    /// never a relative multi-component path.
    #[test]
    fn program_refuses_relative_multi_component_paths() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.into());
        let resolve = |program: &str| {
            Config::resolve(
                &Settings {
                    program: Some(program.into()),
                    host: Some("h".into()),
                    ..Settings::default()
                },
                &ctx,
            )
        };
        for good in ["agy", "my-agy", "/usr/bin/agy", "~/bin/agy"] {
            assert!(resolve(good).is_ok(), "{good:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "./agy",
            "../agy",
            "bin/agy",
            "a/b/agy",
            "agy/",
            "/",
            "/bin/../agy",
        ] {
            assert!(resolve(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn max_prompt_resolves_default_bounds_and_refuses_invalid() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let host = home.join("host.toml");
        let mut ctx = Ctx::default();
        ctx.env.insert("HOME".into(), home.into());

        assert_eq!(Config::load(&host, &ctx).unwrap().max_prompt, 160 << 10);

        for good in [1, 120_000, run::DEFAULT_MAX_PROMPT, run::MAX_PROMPT] {
            std::fs::write(&host, format!("[seat-agy]\nmax_prompt = {good}\n")).unwrap();
            assert_eq!(Config::load(&host, &ctx).unwrap().max_prompt, good);
            assert_eq!(Config::look(&host, &ctx).unwrap().max_prompt, good);
        }

        for out_of_range in [0, run::MAX_PROMPT + 1] {
            std::fs::write(&host, format!("[seat-agy]\nmax_prompt = {out_of_range}\n")).unwrap();
            let err = Config::load(&host, &ctx).err().unwrap().to_string();
            assert!(
                err.contains("[seat-agy] max_prompt must be between 1 and 16777216 bytes"),
                "{out_of_range}: {err}"
            );
            assert!(Config::look(&host, &ctx).is_err(), "{out_of_range}");
        }

        for malformed in ["-1", "\"160k\"", "true", "1.5"] {
            std::fs::write(&host, format!("[seat-agy]\nmax_prompt = {malformed}\n")).unwrap();
            assert!(Config::load(&host, &ctx).is_err(), "{malformed}");
            assert!(Config::look(&host, &ctx).is_err(), "{malformed}");
        }
    }
}
