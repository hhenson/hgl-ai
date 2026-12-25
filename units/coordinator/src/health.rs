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
use std::{fs::File, io::Read, path::Path};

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

/// Escape control characters and Unicode line separators so displayed paths or
/// errors cannot forge check lines or inject terminal control sequences.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

fn check_credential(hub: &HubSettings) -> Check {
    let path = match hub.credential_path() {
        Ok(path) => path,
        Err(error) => {
            let detail = sanitize(&format!("{error:#}"));
            return Check::fail("credential", detail, CREDENTIAL_FIX);
        }
    };
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            let detail = sanitize(&format!("opening {}: {error}", path.display()));
            return Check::fail("credential", detail, CREDENTIAL_FIX);
        }
    };
    match file.metadata() {
        Ok(meta) if !meta.is_file() => {
            let detail = sanitize(&format!("{} is not a regular file", path.display()));
            return Check::fail("credential", detail, CREDENTIAL_FIX);
        }
        Err(error) => {
            let detail = sanitize(&format!("reading {}: {error}", path.display()));
            return Check::fail("credential", detail, CREDENTIAL_FIX);
        }
        Ok(_) => {}
    }
    let mut buf = [0u8; 1];
    if let Err(error) = file.read(&mut buf) {
        let detail = sanitize(&format!("reading {}: {error}", path.display()));
        return Check::fail("credential", detail, CREDENTIAL_FIX);
    }
    Check::ok("credential", "readable")
}

fn check_landing(path: &Path) -> Check {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            let detail = sanitize(&format!("reading {}: {error}", path.display()));
            return Check::fail("landing", detail, LANDING_FIX);
        }
    };
    match toml::from_str::<LandingSettings>(&text) {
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
            let path = sanitize(&path.display().to_string());
            let why = redact::line(error.message());
            let detail = format!("invalid landing policy {path}: {why}");
            Check::fail("landing", detail, LANDING_PARSE_FIX)
        }
    }
}

/// Offline checks for what `serve` needs: `[coordinator]` settings, hub
/// credential readability, `landing` policy parsing, and `[coordinator.tuning]`.
pub fn checks(ctx: &command::Ctx) -> Vec<Check> {
    let path = match ctx.host_file() {
        Ok(path) => path,
        Err(error) => {
            let detail = sanitize(&format!("{error:#}"));
            return vec![Check::fail("settings", detail, SETTINGS_FIX)];
        }
    };
    let config = match settings::load_from::<Settings>(&path, "coordinator") {
        Ok(config) => config,
        Err(error) => {
            let detail = sanitize(&format!("{error:#}"));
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
    let (tuning, bad) = Tuning::of_command(ctx);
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
