//! The Kimi half of the adaptor: what only this vendor's CLI does.

pub mod auth;
pub mod capture;
pub mod command;
pub mod login;
pub mod parser;
pub mod renewal;
pub mod run;
pub mod session;
#[cfg(test)]
pub(crate) mod testing;
pub mod usage;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_kit::adaptor::child;
use hgl_ai_kit::adaptor::frame::NotInstalled;
use hgl_ai_kit::adaptor::kept;
use hgl_ai_kit::adaptor::login::{LoginError, Logins};
use hgl_ai_kit::adaptor::proc::{Limits, LoginEnv};
use hgl_ai_kit::adaptor::unattended;
use hgl_ai_kit::command::Ctx;
use serde::Deserialize;

/// The runtime, as the contracts name it.
pub const RUNTIME: &str = "kimi";
/// The unit, and its table of the host file.
pub const UNIT: &str = "seat-kimi";
/// The environment variable pointing Kimi Code CLI at its state directory.
pub const KIMI_CODE_HOME: &str = "KIMI_CODE_HOME";

/// cmd.seat.run.v1 limits the complete result diagnostic to 500 characters.
pub(crate) fn run_error(message: &str) -> String {
    message.chars().take(500).collect()
}

// The only login is the selected OS user's saved OAuth file login.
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
        // Any of them can point the CLI at another login, host or model, or have
        // it trust the checkout's MCP servers (KIMI_CODE_TRUST_WORKSPACE).
        "KIMI_",
        "MOONSHOT_",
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
    "KIMI_API_KEY",
    "MOONSHOT_API_KEY",
];

// Keep v2's unattended settings in addition to the kit's BROWSER default.
const UNATTENDED: &[(&str, &str)] = &[
    ("GH_BROWSER", "/usr/bin/false"),
    ("GH_PROMPT_DISABLED", "1"),
    ("NO_COLOR", "1"),
    // A turn neither replaces the program nor reports to the vendor.
    ("KIMI_CODE_NO_AUTO_UPDATE", "1"),
    ("KIMI_DISABLE_TELEMETRY", "1"),
];

/// `[seat-kimi]` of the host file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Name of the single native login on this OS user.
    /// setting: none | file | rights: local account or filesystem access
    pub account: Option<String>,
    /// The OS user's home, which holds the native login and toolchain: an
    /// absolute path spelled as cap's service HOME. Default `$HOME`.
    /// setting: account home | file | rights: local account or filesystem access
    pub home: Option<String>,
    /// Where the adaptor keeps bindings. `~/` is the home directory.
    /// Default the home's `.config/hgl-ai/seat-kimi/logins`.
    /// setting: account configuration directory | file | keys: login or signing material
    pub logins: Option<String>,
    /// The CLI; default `<home>/.kimi-code/bin/kimi` if executable, else `kimi` on `PATH`.
    /// setting: kimi of the login, else on PATH | file | rights: trusted code or destination
    pub program: Option<String>,
    /// The host's label in a usage record; default the host name.
    /// setting: system hostname | file | rights: local account or filesystem access
    pub host: Option<String>,
    /// The longest line of the CLI's output kept, in bytes.
    /// setting: 16777216 | file | move: service policy #7611
    pub max_line: Option<usize>,
    /// How long one usage or version probe may take (`2m`).
    /// setting: 120s | file | move: service policy #7611
    pub usage_timeout: Option<serde_json::Value>,
    /// How long one sign-in may take (`15m`).
    /// setting: 900s | file | move: service policy #7611
    pub login_timeout: Option<serde_json::Value>,
    /// How long the CLI's killed process group may take to go (`5s`).
    /// setting: 5s | file | move: service policy #7611
    pub cleanup_timeout: Option<serde_json::Value>,
    /// How long output may stay open after the CLI's exit (`2s`).
    /// setting: 2s | file | move: service policy #7611
    pub drain_timeout: Option<serde_json::Value>,
    /// How long the transcript of an ended task is kept (`14d`).
    /// setting: 14d | file | move: service policy #7611
    pub keep_transcripts: Option<serde_json::Value>,
    /// Trusted regional usage origins and managed provider profile (`[seat-kimi.usage]`).
    /// setting: none | file | rights: trusted code or destination
    pub usage: Option<usage::KimiUsage>,
}

/// The settings, resolved.
#[derive(Clone)]
pub struct Config {
    pub env: Vec<(OsString, OsString)>,
    /// The host's `CARGO_HOME`, which `env` leaves out: its binaries go on a
    /// turn's `PATH`, while Cargo's state stays in the binding (#2802).
    pub cargo_home: Option<OsString>,
    pub account: Option<String>,
    pub home: PathBuf,
    pub logins: Logins,
    pub program: PathBuf,
    pub host: String,
    pub limits: Limits,
    pub kept: kept::Kept,
    pub usage: Option<usage::KimiUsage>,
    /// The time now. The unit tests have one that stands still.
    pub clock: fn() -> chrono::DateTime<chrono::Utc>,
    /// Why a confined run would not find what a command here prepares, if so.
    pub apart: Option<String>,
}

const USAGE: &str = "usage_timeout";
const USAGE_TIMEOUT: Duration = Duration::from_secs(120);
const LOGIN: &str = "login_timeout";
const CLEANUP: &str = "cleanup_timeout";
const DRAIN: &str = "drain_timeout";
const TRANSCRIPTS: &str = "keep_transcripts";
const KEEP_TRANSCRIPTS: Duration = Duration::from_secs(14 * 86_400);

impl Config {
    pub fn usage_timeout(&self) -> Duration {
        self.kept.get(USAGE, USAGE_TIMEOUT)
    }

    pub fn login_timeout(&self) -> Duration {
        self.kept.get(LOGIN, login::TIMEOUT)
    }

    pub fn cleanup(&self) -> child::Cleanup {
        let default = child::Cleanup::default();
        child::Cleanup {
            gone: self.kept.get(CLEANUP, default.gone),
            drain: self.kept.get(DRAIN, default.drain),
        }
    }

    pub fn keep_transcripts(&self) -> Duration {
        self.kept.get(TRANSCRIPTS, KEEP_TRANSCRIPTS)
    }

    /// The managed provider profile name in `.kimi-code/config.toml`.
    pub fn managed(&self) -> &str {
        self.usage
            .as_ref()
            .map_or(auth::DEFAULT_MANAGED, |u| u.managed.as_str())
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
                let h = service_home(ctx, seatbelt, account_home)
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
            None => home.join(".config/hgl-ai/seat-kimi/logins"),
        };
        let mut limits = Limits::default();
        if let Some(n) = s.max_line {
            limits.max_line = n;
        }
        let program = match &s.program {
            Some(p) => {
                let program = expand(p);
                anyhow::ensure!(
                    valid_program(&program),
                    "[{UNIT}] program: expected a bare command name or an absolute path: {p}"
                );
                program
            }
            None => default_program(&home),
        };
        anyhow::ensure!(
            s.account
                .as_deref()
                .is_none_or(hgl_ai_kit::adaptor::binding::account_ok),
            "invalid account"
        );
        if let Some(u) = &s.usage {
            u.validate().map_err(anyhow::Error::msg)?;
        }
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
                Some(h) if h.trim().is_empty() => {
                    anyhow::bail!("[{UNIT}] host: empty; leave it out for the host name")
                }
                Some(h) => h.clone(),
                None => host_name(),
            },
            limits,
            kept: Self::resolve_kept(s),
            usage: s.usage.clone(),
            clock: chrono::Utc::now,
            apart: None,
        })
    }

    /// [`Self::resolve`], with what this host's sandbox asks of the home.
    fn resolve_here(s: &Settings, ctx: &Ctx) -> anyhow::Result<Self> {
        let mut cfg = Self::resolve(s, ctx)?;
        if cfg!(target_os = "macos") && s.home.is_none() {
            cfg.apart = homes_apart(&cfg.home, account_home().as_deref());
        }
        Ok(cfg)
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

    /// `[seat-kimi]` of `path`; a host file that is not there is an empty table.
    pub fn load(path: &Path, ctx: &Ctx) -> anyhow::Result<Self> {
        Self::load_with(ctx, || Self::read(path))
    }

    /// `load` for `health`: it makes, locks and writes nothing.
    pub fn look(path: &Path, ctx: &Ctx) -> anyhow::Result<Self> {
        let defaults = Self::resolve_kept(&Settings::default());
        let mut seen = Self::resolve_here(&Self::read(path)?, ctx)?;
        if seen.kept.recall(&seen.logins, defaults.good()) {
            seen.kept.foresee_logins(&seen.logins);
        }
        Ok(seen)
    }

    fn read(path: &Path) -> anyhow::Result<Settings> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(hgl_ai_kit::settings::parse_at(&text, path, UNIT)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => anyhow::bail!("reading {}: {e}", path.display()),
        }
    }

    fn load_with(
        ctx: &Ctx,
        mut read: impl FnMut() -> anyhow::Result<Settings>,
    ) -> anyhow::Result<Self> {
        let defaults = Self::resolve_kept(&Settings::default());
        loop {
            let mut seen = Self::resolve_here(&read()?, ctx)?;
            if !seen.kept.recall(&seen.logins, defaults.good()) {
                return Ok(seen);
            }
            let Some((root, lock)) = kept::lock(&seen.logins) else {
                seen.kept.unsure = Some("the kept settings cannot be locked".into());
                return Ok(seen);
            };
            let mut now = Self::resolve_here(&read()?, ctx)?;
            if kept::safe_root(&now.logins).as_deref() != Some(root.as_path()) {
                continue;
            }
            if now.kept.recall(&now.logins, defaults.good()) {
                now.kept.keep(&root, &lock);
            }
            return Ok(now);
        }
    }
}

/// The home of the OS user. `cap` gives a run on macOS a private one, `<TMPDIR>/home` in a
/// directory `seatbelt-*` (units/cap/src/seatbelt/mod.rs), and keeps the real one for
/// seat-agy alone. The native login and the bindings are in the real one, by the system's
/// list of users. `[seat-kimi] home` comes before both.
fn service_home(
    ctx: &Ctx,
    confined: impl FnOnce() -> bool,
    account: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let var = |key: &str| {
        let value = ctx.env.get(OsStr::new(key)).filter(|v| !v.is_empty());
        value.map(PathBuf::from)
    };
    let home = var("HOME")?;
    let scratch = var("TMPDIR").is_some_and(|tmp| {
        home == tmp.join("home")
            && tmp
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"seatbelt-"))
    });
    if scratch && confined() {
        return account();
    }
    Some(home)
}

/// Why a run with a scratch home would look for the login elsewhere than in `home`: it can
/// ask only the system's list for the user's own ([`service_home`]), which a service with
/// another `HOME` is not in. So `where` prepares nothing there until `home` is set.
fn homes_apart(home: &Path, account: Option<&Path>) -> Option<String> {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if account.is_some_and(|account| real(account) == real(home)) {
        return None;
    }
    Some(format!(
        "HOME is not this user's home by the system's list, where a run in the sandbox looks: \
         set home in [{UNIT}] of the host file"
    ))
}

/// Whether this process is in a Seatbelt sandbox, as seat-agy and cap ask it.
#[cfg(target_os = "macos")]
fn seatbelt() -> bool {
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            op: *const libc::c_char,
            kind: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    // SAFETY: null operation, no filter, our own PID.
    unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) == 1 }
}

#[cfg(not(target_os = "macos"))]
fn seatbelt() -> bool {
    false
}

/// The home of this user in the system's list, which a Seatbelt profile lets a run read.
fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut buffer = vec![0; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: the row is plain data, and every pointer is valid for its length. A row that
    // was found points into the buffer, which outlives the copy of its directory.
    let dir = unsafe {
        let mut row: libc::passwd = std::mem::zeroed();
        let uid = libc::geteuid();
        let failed = libc::getpwuid_r(uid, &mut row, buffer.as_mut_ptr(), buffer.len(), &mut found);
        if failed != 0 || found.is_null() || row.pw_dir.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(row.pw_dir).to_bytes().to_vec()
    };
    Some(PathBuf::from(OsString::from_vec(dir))).filter(|dir| dir.is_absolute())
}

/// v2's `runtime_program` (`crates/seats/src/lib.rs`): prefer `<home>/.kimi-code/bin/kimi`
/// when executable, else `kimi` on `PATH`.
pub fn default_program(home: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let candidate = home.join(auth::NATIVE).join("bin").join(RUNTIME);
    if candidate
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return candidate;
    }
    PathBuf::from(RUNTIME)
}

const MAX_VERSION_OUTPUT: usize = 4096;

/// The CLI version reported by `kimi --version`.
pub async fn version(cfg: &Config) -> Result<String, NotInstalled> {
    use child::Failure;
    let other = |why: String| NotInstalled {
        not_installed: false,
        why,
    };
    let mut cmd = unattended::command(&cfg.program, &cfg.env, UNATTENDED)
        .map_err(|e| other(format!("cannot prepare the CLI: {e}")))?;
    cmd.env(KIMI_CODE_HOME, cfg.home.join(auth::NATIVE))
        .arg("--version")
        .stderr(std::process::Stdio::null());
    let out = child::output(cmd, MAX_VERSION_OUTPUT, cfg.usage_timeout(), cfg.cleanup())
        .await
        .map_err(|e| match e {
            Failure::Start(e) if e.kind() == std::io::ErrorKind::NotFound => NotInstalled {
                not_installed: true,
                why: "the CLI is not installed".into(),
            },
            Failure::Start(e) => other(format!("could not start the CLI: {e}")),
            Failure::Read(e) => other(format!("reading the CLI's version: {e}")),
            Failure::Wait(e) => other(format!("waiting for the CLI: {e}")),
            Failure::TooLarge => other("the CLI gave no version".into()),
            Failure::TimedOut => other("the CLI's version was not given in time".into()),
        })?;
    version_of(&String::from_utf8_lossy(&out.stdout))
        .filter(|_| out.ok)
        .ok_or_else(|| other("the CLI gave no version".into()))
}

/// The version in `kimi --version`'s text: its first version word, which begins with a
/// digit and holds a dot (`2.8.1`, `2.10.0-beta.1`, `2.8.1+abc`).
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

fn check_home_components(h: &Path) -> anyhow::Result<()> {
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

fn valid_program(p: &Path) -> bool {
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
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn version_parses_kimi_version_output() {
        assert_eq!(version_of("kimi 2.8.1\n").as_deref(), Some("2.8.1"));
        assert_eq!(
            version_of("kimi, version v2.10.0-beta.1\n").as_deref(),
            Some("2.10.0-beta.1")
        );
        assert_eq!(version_of("kimi: not found"), None);
        assert_eq!(version_of(""), None);
    }

    /// #2846 and #2816: refuse root or symlinked home, and relative program paths.
    #[test]
    fn home_and_program_validation_refuses_unsafe_paths() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = d.path().canonicalize().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let ctx = Ctx {
            env: [("HOME".into(), real.clone().into())].into(),
            ..Default::default()
        };
        for bad_home in ["/", "/a/b/", "/a//b", "relative", link.to_str().unwrap()] {
            let s = Settings {
                home: Some(bad_home.into()),
                ..Default::default()
            };
            assert!(Config::resolve(&s, &ctx).is_err(), "{bad_home}");
        }
        for bad_prog in ["./kimi", "bin/kimi", "../kimi", "/a/../kimi"] {
            let s = Settings {
                program: Some(bad_prog.into()),
                ..Default::default()
            };
            assert!(Config::resolve(&s, &ctx).is_err(), "{bad_prog}");
        }
        assert!(valid_program(Path::new("kimi")));
        assert!(valid_program(Path::new("/usr/local/bin/kimi")));
    }

    /// v2 `runtime_program`: `~/.kimi-code/bin/kimi` wins when executable.
    #[test]
    fn default_program_uses_native_bin_when_executable() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        assert_eq!(default_program(&home), PathBuf::from("kimi"));
        let bin = home.join(".kimi-code/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("kimi");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(default_program(&home), PathBuf::from("kimi"));
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(default_program(&home), exe);
    }

    #[test]
    fn login_env_excludes_kimi_and_other_vendor_credentials() {
        for key in [
            "KIMI_CODE_HOME",
            "KIMI_API_KEY",
            "KIMI_CODE_OAUTH_HOST",
            "KIMI_CODE_TRUST_WORKSPACE",
            "KIMI_MODEL_NAME",
            "MOONSHOT_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "GH_TOKEN",
            "HGL_AI_HUB_CREDENTIAL",
        ] {
            assert!(!LOGIN_ENV.allows(key.as_ref()), "{key}");
        }
    }

    /// `cap` on macOS: the run's home is a scratch directory, the login's is not.
    #[test]
    fn a_seatbelt_scratch_home_gives_way_to_the_users_own() {
        let ctx = |home: &str, tmp: &str| Ctx {
            env: [("HOME".into(), home.into()), ("TMPDIR".into(), tmp.into())].into(),
            ..Default::default()
        };
        let users = || Some(PathBuf::from("/u/worker"));
        let found = |home, tmp, confined| service_home(&ctx(home, tmp), || confined, users);
        let (home, tmp) = ("/s/seatbelt-Ab1/home", "/s/seatbelt-Ab1");
        assert_eq!(found(home, tmp, true), users());
        // No sandbox, or a home that somebody chose: that one is used.
        assert_eq!(found(home, tmp, false), Some(home.into()));
        assert_eq!(found("/other", tmp, true), Some("/other".into()));
        assert_eq!(found("/s/t/home", "/s/t", true), Some("/s/t/home".into()));
        assert!(account_home().is_some_and(|home| home.is_absolute()));
    }

    /// A service with a `HOME` of its own: its runs would look in the user's.
    #[test]
    fn a_home_that_a_confined_run_cannot_find_is_named() {
        let d = tempfile::tempdir().unwrap();
        let (one, two) = (d.path().join("one"), d.path().join("two"));
        for home in [&one, &two] {
            std::fs::create_dir(home).unwrap();
        }
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&one, &link).unwrap();
        assert_eq!(homes_apart(&one, Some(&one)), None);
        assert_eq!(homes_apart(&one, Some(&link)), None);
        for account in [Some(two.as_path()), None] {
            let why = homes_apart(&one, account).unwrap();
            assert!(why.contains("set home in [seat-kimi]"), "{why}");
        }
    }

    #[test]
    fn kept_settings_fall_back_on_bad_values_and_look_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let root = home.join("logins");
        let host = home.join("host.toml");
        let ctx = Ctx {
            env: [("HOME".into(), home.clone().into())].into(),
            ..Default::default()
        };
        let write = |extra: &str| {
            std::fs::write(
                &host,
                format!(
                    "[seat-kimi]\nhome = \"{}\"\nlogins = \"{}\"\n{extra}\n",
                    home.display(),
                    root.display()
                ),
            )
            .unwrap();
        };

        write("usage_timeout = \"45s\"\nkeep_transcripts = \"0d\"");
        let seen = Config::look(&host, &ctx).unwrap();
        assert_eq!(seen.usage_timeout(), Duration::from_secs(45));
        assert_eq!(seen.keep_transcripts(), Duration::ZERO);
        assert_eq!(seen.kept.unsure, None);
        assert!(!root.exists());

        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.usage_timeout(), Duration::from_secs(45));
        assert_eq!(loaded.keep_transcripts(), Duration::ZERO);
        assert!(root.join(kept::FILE).is_file());

        write("usage_timeout = \"0s\"\nkeep_transcripts = \"soon\"");
        let fallback = Config::load(&host, &ctx).unwrap();
        assert_eq!(fallback.usage_timeout(), Duration::from_secs(45));
        assert_eq!(fallback.keep_transcripts(), Duration::ZERO);
        assert_eq!(fallback.kept.bad().count(), 2);

        std::fs::remove_file(root.join(kept::FILE)).unwrap();
        std::fs::create_dir(root.join(kept::FILE)).unwrap();
        write("keep_transcripts = \"1d\"");
        let blocked = Config::look(&host, &ctx).unwrap();
        assert!(blocked.kept.unsure.is_some());
    }
}
