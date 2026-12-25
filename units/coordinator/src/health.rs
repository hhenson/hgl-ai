//! Offline diagnostic checks for `hgl-ai coordinator health [--json]` and
//! `hgl-ai-coordinator health [--json]` (`health.v1`, #5532).
use crate::{LandingSettings, Settings, Tuning, redact};
use anyhow::{Error, Result};
use hgl_ai_kit::{
    Check,
    command::{self, Command, Done, Usage, WithValue},
    settings::{self, HubSettings},
    way,
};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    path::Path,
};

pub const USAGE: &str = "usage: hgl-ai coordinator health [--json]";

const SETTINGS_FIX: &str = "correct [coordinator] in the host file";
const BIND_FIX: &str = "set coordinator.bind_seconds to a positive integer in the host file";
const CREDENTIAL_FIX: &str = "check coordinator.hub.credential in the host file";
const LANDING_FIX: &str = "check coordinator.landing in the host file";
const LANDING_PARSE_FIX: &str = "correct the landing policy TOML file";

fn usage(why: &str) -> Error {
    Error::from(Usage(format!("{why}; {USAGE}")))
}

/// Validate raw `health` arguments before `command::parse` reads any `--request`
/// file or collapses repeated global flags (`--json`, `--host-file`).
/// Returns `Ok(true)` for a valid `health` invocation, `Ok(false)` for any
/// other subcommand, and `Err(Usage)` for invalid `health` arguments.
pub fn check_raw(args: &[String]) -> Result<bool> {
    let mut words: Vec<&str> = Vec::new();
    let mut json_count = 0usize;
    let mut host_file_count = 0usize;
    let mut missing_host_file = false;
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--json" if inline.is_none() => json_count += 1,
            "--host-file" => {
                host_file_count += 1;
                if inline.is_none() && it.next().is_none() {
                    missing_host_file = true;
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    let _ = it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let (["health", rest @ ..] | ["coordinator", "health", rest @ ..]) = words.as_slice() else {
        return Ok(false);
    };
    if has_request {
        return Err(usage("no request file is taken"));
    }
    if json_count > 1 {
        return Err(usage("--json is given twice"));
    }
    if host_file_count > 1 {
        return Err(usage("--host-file is given twice"));
    }
    if missing_host_file {
        return Err(usage("--host-file needs a file"));
    }
    if let Some(arg) = rest.first() {
        return Err(usage(&format!("unexpected argument {arg:?}")));
    }
    Ok(true)
}

/// Parse raw command arguments, validating `health` flags and extra arguments
/// before [`command::parse`] reads any `--request` file or collapses duplicates.
pub fn parse_args(args: &[String], stdin: &mut dyn Read) -> Result<command::Ctx> {
    check_raw(args)?;
    command::parse(args, stdin)
}

/// Whether the parsed arguments ask for `health`. Rejects extra arguments and
/// `--request` with [`Usage`] before any file is read.
pub fn asked(ctx: &command::Ctx) -> Result<bool> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (["health", rest @ ..] | ["coordinator", "health", rest @ ..]) = args.as_slice() else {
        return Ok(false);
    };
    if ctx.request.is_some() {
        return Err(usage("no request file is taken"));
    }
    if let Some(arg) = rest.first() {
        return Err(usage(&format!("unexpected argument {arg:?}")));
    }
    Ok(true)
}

enum OpenError {
    Open(std::io::Error),
    Read(std::io::Error),
    NotRegular,
}

#[cfg(unix)]
fn nonblock_flag() -> Option<i32> {
    if cfg!(target_os = "macos") {
        return Some(0x0004);
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Some(0o4000);
    }
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        return Some(0o4000);
    }
    None
}

/// Open `path` without blocking on a FIFO, then verify the opened file
/// descriptor refers to a regular file before returning it.
fn open_regular(path: &Path) -> std::result::Result<File, OpenError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    let nonblock = match nonblock_flag() {
        Some(flag) => {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(flag);
            true
        }
        None => false,
    };
    #[cfg(not(unix))]
    let nonblock = false;
    if !nonblock {
        let meta = std::fs::metadata(path).map_err(OpenError::Open)?;
        if !meta.is_file() {
            return Err(OpenError::NotRegular);
        }
    }
    let file = opts.open(path).map_err(OpenError::Open)?;
    let meta = file.metadata().map_err(OpenError::Read)?;
    if !meta.is_file() {
        return Err(OpenError::NotRegular);
    }
    Ok(file)
}

/// The kind of a TOML syntax fault, in our own words so no raw file text leaks.
fn parse_kind(message: &str) -> &'static str {
    if message.starts_with("duplicate key") {
        "duplicate key"
    } else if message.contains("string") || message.contains("escape") {
        "invalid string"
    } else if ["number", "integer", "float"]
        .iter()
        .any(|w| message.contains(w))
    {
        "invalid number"
    } else if message.starts_with("invalid") {
        "invalid value"
    } else {
        "not valid TOML"
    }
}

/// 1-based line and character column of byte `at` in `text`.
fn position(text: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let before = &text[..at];
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, before[start..].chars().count() + 1)
}

/// Plain identifier characters allowed in a reported key path.
fn plain(key: &str, most: usize, dots: bool) -> Option<&str> {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-' || (dots && c == '.');
    (!key.is_empty() && key.len() <= most && key.chars().all(ok)).then_some(key)
}

/// Describe a `LandingSettings` deserialization fault without quoting file values.
fn landing_fault(error: &toml::de::Error) -> String {
    let message = error.message();
    let quoted = |after: &str| {
        let key = message.strip_prefix(after)?.strip_prefix('`')?;
        plain(key.split('`').next()?, 64, false)
    };
    let kind = if let Some(key) = quoted("unknown field ") {
        format!("unknown key `{key}`")
    } else if let Some(key) = quoted("missing field ") {
        format!("missing key `{key}`")
    } else if let Some(key) = quoted("duplicate field ") {
        format!("duplicate key `{key}`")
    } else if message.starts_with("invalid type") {
        "a value of the wrong type".to_owned()
    } else if message.starts_with("invalid value") || message.starts_with("invalid length") {
        "a value out of range".to_owned()
    } else {
        "a value that is not accepted".to_owned()
    };
    let shown = error.to_string();
    let at = shown
        .trim_end()
        .lines()
        .last()
        .and_then(|l| l.strip_prefix("in `")?.strip_suffix('`'))
        .and_then(|k| plain(k, 128, true));
    match at {
        Some(key) => format!("{kind}, in `{key}`"),
        None => kind,
    }
}

fn check_credential(hub: &HubSettings) -> Check {
    let path = match hub.credential_path() {
        Ok(path) => path,
        Err(error) => {
            let detail = redact::line(&format!("{error:#}"));
            return Check::fail("credential", detail, CREDENTIAL_FIX);
        }
    };
    let mut file = match open_regular(&path) {
        Ok(file) => file,
        Err(OpenError::Open(error)) => {
            let raw = format!("opening {}: {error}", path.display());
            return Check::fail("credential", redact::line(&raw), CREDENTIAL_FIX);
        }
        Err(OpenError::Read(error)) => {
            let raw = format!("reading {}: {error}", path.display());
            return Check::fail("credential", redact::line(&raw), CREDENTIAL_FIX);
        }
        Err(OpenError::NotRegular) => {
            let raw = format!("{} is not a regular file", path.display());
            return Check::fail("credential", redact::line(&raw), CREDENTIAL_FIX);
        }
    };
    let mut buf = [0u8; 1];
    if let Err(error) = file.read(&mut buf) {
        let raw = format!("reading {}: {error}", path.display());
        return Check::fail("credential", redact::line(&raw), CREDENTIAL_FIX);
    }
    Check::ok("credential", "readable")
}

fn check_landing(path: &Path) -> Check {
    let mut file = match open_regular(path) {
        Ok(file) => file,
        Err(OpenError::Open(error) | OpenError::Read(error)) => {
            let raw = format!("reading {}: {error}", path.display());
            return Check::fail("landing", redact::line(&raw), LANDING_FIX);
        }
        Err(OpenError::NotRegular) => {
            let raw = format!("{} is not a regular file", path.display());
            return Check::fail("landing", redact::line(&raw), LANDING_FIX);
        }
    };
    let mut text = String::new();
    if let Err(error) = file.read_to_string(&mut text) {
        let raw = format!("reading {}: {error}", path.display());
        return Check::fail("landing", redact::line(&raw), LANDING_FIX);
    }
    let table: toml::Table = match toml::from_str(&text) {
        Ok(table) => table,
        Err(error) => {
            let kind = parse_kind(error.message());
            let loc = match error.span().map(|s| position(&text, s.start)) {
                Some((line, col)) => format!(" at line {line}, column {col}"),
                None => String::new(),
            };
            let raw = format!("invalid landing policy {}: {kind}{loc}", path.display());
            return Check::fail("landing", redact::line(&raw), LANDING_PARSE_FIX);
        }
    };
    match table.try_into::<LandingSettings>() {
        Ok(landing) => {
            let shown = landing.shown();
            let detail = if shown.is_empty() {
                "loaded (no repositories)".to_owned()
            } else {
                redact::line(&shown)
            };
            Check::ok("landing", detail)
        }
        Err(error) => {
            let fault = landing_fault(&error);
            let raw = format!("invalid landing policy {}: {fault}", path.display());
            Check::fail("landing", redact::line(&raw), LANDING_PARSE_FIX)
        }
    }
}

/// Offline checks for what `serve` needs: `[coordinator]` settings, hub
/// credential readability, `landing` policy parsing, and `[coordinator.tuning]`.
pub fn checks(ctx: &command::Ctx) -> Vec<Check> {
    let path = match ctx.host_file() {
        Ok(path) => path,
        Err(error) => {
            let detail = redact::line(&format!("{error:#}"));
            return vec![Check::fail("settings", detail, SETTINGS_FIX)];
        }
    };
    let mut file = match open_regular(&path) {
        Ok(file) => file,
        Err(OpenError::Open(error) | OpenError::Read(error)) => {
            let detail = redact::line(&format!("reading {}: {error}", path.display()));
            return vec![Check::fail("settings", detail, SETTINGS_FIX)];
        }
        Err(OpenError::NotRegular) => {
            let detail = redact::line(&format!("{} is not a regular file", path.display()));
            return vec![Check::fail("settings", detail, SETTINGS_FIX)];
        }
    };
    let mut text = String::new();
    if let Err(error) = file.read_to_string(&mut text) {
        let detail = redact::line(&format!("reading {}: {error}", path.display()));
        return vec![Check::fail("settings", detail, SETTINGS_FIX)];
    }
    let config = match settings::parse_at::<Settings>(&text, &path, "coordinator") {
        Ok(config) => config,
        Err(error) => {
            let detail = redact::line(&format!("{error:#}"));
            return vec![Check::fail("settings", detail, SETTINGS_FIX)];
        }
    };
    let settings = if config.bind_seconds > 0 {
        let detail = format!("bind_seconds {}", config.bind_seconds);
        Check::ok("settings", detail)
    } else {
        let detail = "bind_seconds must be greater than 0";
        Check::fail("settings", detail, BIND_FIX)
    };
    let credential = check_credential(&config.hub);
    let landing = check_landing(&config.landing);
    let (tuning, bad) = Tuning::from_table(config.tuning.as_ref());
    let tuning = tuning.check(&bad);
    vec![settings, credential, landing, tuning]
}

/// Emit `health.v1` JSON and concise plain-text check lines, matching the
/// kit's built-in `health` handler.
pub fn run(cmd: &dyn Command, ctx: &command::Ctx) -> Result<Done> {
    let checks = cmd.checks(ctx);
    let value = way::health(cmd.unit(), cmd.version(), &checks);
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let text = format!("{} {}\n{}", cmd.unit(), cmd.version(), lines.join("\n"));
    if way::any_fail(&checks) {
        let err = anyhow::anyhow!("a check failed");
        return Err(WithValue::new(err, value).text(text).into());
    }
    Ok(Done::new(value, text))
}
