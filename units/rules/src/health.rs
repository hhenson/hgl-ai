//! Offline diagnostic health checks (`hgl-ai rules health [--json]`, `health.v1`)
//! and the unit's CLI entrypoint.

use crate::{validate, ways};
use anyhow::Result;
use async_nats::ServerAddr;
use hgl_ai_kit::UtcClock;
use hgl_ai_kit::command::{self, Command, Ctx, Done, Usage, WithValue};
use hgl_ai_kit::hub::nats::NatsHub;
use hgl_ai_kit::redact;
use hgl_ai_kit::settings;
use hgl_ai_kit::way::{self, Check};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::sync::Arc;

pub const HEALTH_USAGE: &str = "usage: rules health [--json]";
const DETAIL_MAX_BYTES: usize = 512;
const PATH_MAX_BYTES: usize = 512;

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

/// The `hgl-ai-rules` command implementation.
pub struct Rules;

impl Command for Rules {
    fn unit(&self) -> &str {
        "rules"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        checks(ctx)
    }

    fn run(&self, ctx: &Ctx) -> Result<Done> {
        let words: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        if let ["rules", "health", rest @ ..] = words.as_slice() {
            return run_health(self, ctx, rest);
        }
        // A person's command and the service go with `[rules.hub]`. A command in a control
        // seat's turn goes by the turn's relay, where there may be no host file.
        let settings = || -> Result<settings::HubSettings> {
            Ok(settings::load_from::<Settings>(&ctx.host_file()?, "rules")?.hub)
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if ctx.args.is_empty() || ctx.args == ["serve"] {
                    let cfg = settings()?;
                    let clock = Arc::new(UtcClock);
                    let cred = cfg.credential_path()?;
                    let hub = NatsHub::connect(&cfg.url, &cred, clock).await?;
                    crate::start(Arc::new(hub)).await?.join().await?;
                    return Ok(Done::new(Value::Null, ""));
                }
                let hub = command::hub(ctx, settings).await?;
                crate::command::run(hub.as_ref(), &ctx.args, ctx.request.as_ref()).await
            })
    }
}

/// Check raw CLI arguments for `health` usage errors (extra arguments or `--request`)
/// before `hgl_ai_kit::command::parse` reads and decodes any request payload, so
/// malformed JSON or an open stdin still returns `Usage` (exit 2) without blocking.
pub fn usage_error(args: &[String]) -> Option<Usage> {
    let mut words = Vec::new();
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--json" if inline.is_none() => {}
            "--host-file" => {
                if inline.is_none() {
                    it.next();
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let rest = match words.as_slice() {
        ["rules", "health", rest @ ..] | ["health", rest @ ..] => rest,
        _ => return None,
    };
    if let Some(extra) = rest.first() {
        let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
        return Some(Usage(msg));
    }
    if has_request {
        let msg = format!("health takes no --request; {HEALTH_USAGE}");
        return Some(Usage(msg));
    }
    None
}

/// Dispatch CLI arguments while rejecting invalid `health` invocations before decoding
/// any `--request` payload.
pub fn run_args(
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn Read) -> Result<Ctx>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let parsed = match usage_error(args) {
        Some(usage) => Err(usage.into()),
        None => parse(args, stdin),
    };
    command::run_parsed(&Rules, args, parsed, stdin, out, err)
}

/// Collect offline diagnostic checks for the rules unit.
pub fn checks(ctx: &Ctx) -> Vec<Check> {
    let (settings_check, hub) = check_settings(ctx);
    let mut out = vec![settings_check];
    if let Some(hub) = &hub {
        out.push(check_credential(hub));
    }
    out.push(check_defaults());
    out
}

fn run_health(cmd: &dyn Command, ctx: &Ctx, args: &[&str]) -> Result<Done> {
    if let Some(arg) = args.first() {
        let msg = format!("unexpected argument {arg:?}; {HEALTH_USAGE}");
        return Err(Usage(msg).into());
    }
    if ctx.request.is_some() {
        let msg = format!("health takes no --request; {HEALTH_USAGE}");
        return Err(Usage(msg).into());
    }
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

fn clean_path(s: &str) -> String {
    let escaped = redact::escape(&redact::credentials(s));
    let cleaned = redact::cut(escaped, PATH_MAX_BYTES);
    if cleaned.is_empty() {
        "-".to_owned()
    } else {
        cleaned
    }
}

fn clean_detail(s: &str) -> String {
    let escaped = redact::escape(&redact::credentials(s));
    redact::cut(escaped, DETAIL_MAX_BYTES)
}

fn parse_hub_url(url: &str) -> Option<ServerAddr> {
    if url.trim().is_empty() || url.chars().any(char::is_control) {
        return None;
    }
    let addr = url.parse::<ServerAddr>().ok()?;
    let host = addr.host();
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    Some(addr)
}

fn format_hub_url(addr: &ServerAddr) -> String {
    let host = addr.host();
    if host.contains(':') && !host.starts_with('[') {
        format!("{}://[{}]:{}", addr.scheme(), host, addr.port())
    } else {
        format!("{}://{}:{}", addr.scheme(), host, addr.port())
    }
}

fn check_settings(ctx: &Ctx) -> (Check, Option<settings::HubSettings>) {
    let path = match ctx.host_file() {
        Ok(path) => path,
        Err(e) => {
            let detail = clean_detail(&format!("{e:#}"));
            let fix = "set HGL_AI_HOST_FILE, XDG_CONFIG_HOME or HOME, or pass --host-file";
            return (Check::fail("settings", detail, fix), None);
        }
    };
    let shown_host = clean_path(&path.display().to_string());
    let cfg: Settings = match settings::load_from(&path, "rules") {
        Ok(cfg) => cfg,
        Err(e) => {
            let detail = clean_detail(&e.to_string());
            let fix = "configure [rules.hub] in the host file";
            return (Check::fail("settings", detail, fix), None);
        }
    };
    let Some(addr) = parse_hub_url(&cfg.hub.url) else {
        let detail = format!("[rules.hub] of {shown_host}: invalid `url`");
        let fix = "set [rules.hub] url in the host file";
        return (Check::fail("settings", detail, fix), None);
    };
    let display_url = format_hub_url(&addr);
    let shown_url = clean_detail(&display_url);
    let detail = format!("url={shown_url} ({shown_host})");
    (Check::ok("settings", detail), Some(cfg.hub))
}

fn check_credential(hub: &settings::HubSettings) -> Check {
    if hub.credential.trim().is_empty() {
        let detail = "[rules.hub] credential path is empty";
        let fix = "set [rules.hub] credential in the host file";
        return Check::fail("credential", detail, fix);
    }
    let path = match hub.credential_path() {
        Ok(path) => path,
        Err(e) => {
            let detail = clean_detail(&e.to_string());
            let fix = "set HOME or use an absolute [rules.hub] credential path";
            return Check::fail("credential", detail, fix);
        }
    };
    let shown = clean_path(&path.display().to_string());
    // Inspect metadata before opening: opening a FIFO would block waiting for a writer.
    let meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let detail = format!("{shown} does not exist");
            let fix = "create the credential file or update [rules.hub] credential";
            return Check::fail("credential", detail, fix);
        }
        Err(e) => {
            let msg = format!("cannot inspect {shown}: {e}");
            let fix = "check permissions on [rules.hub] credential in the host file";
            return Check::fail("credential", clean_detail(&msg), fix);
        }
    };
    if !meta.is_file() {
        let detail = format!("{shown} is not a regular file");
        let fix = "point [rules.hub] credential at a readable credential file";
        return Check::fail("credential", detail, fix);
    }
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) => {
            let msg = format!("cannot read {shown}: {e}");
            let fix = "grant read permission on the [rules.hub] credential file";
            return Check::fail("credential", clean_detail(&msg), fix);
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = file.take(1).read_to_end(&mut buf) {
        let msg = format!("cannot read {shown}: {e}");
        let fix = "grant read permission on the [rules.hub] credential file";
        return Check::fail("credential", clean_detail(&msg), fix);
    }
    Check::ok("credential", format!("readable ({shown})"))
}

fn check_defaults() -> Check {
    check_defaults_str(include_str!("defaults.json"))
}

pub(crate) fn check_defaults_str(raw: &str) -> Check {
    let fix = "rebuild rules with a valid defaults.json";
    let doc: Value = match serde_json::from_str(raw) {
        Ok(doc) => doc,
        Err(e) => {
            let msg = format!("embedded defaults.json failed to parse: {e}");
            return Check::fail("defaults", clean_detail(&msg), fix);
        }
    };
    if let Err(e) = ways::check(&doc, &json!({})) {
        let msg = format!("embedded defaults.json is invalid: {e:#}");
        return Check::fail("defaults", clean_detail(&msg), fix);
    }
    if let Err(e) = validate::typed(&doc) {
        let msg = format!("embedded defaults.json is invalid: {e:#}");
        return Check::fail("defaults", clean_detail(&msg), fix);
    }
    let sections = doc.as_object().map_or(0, serde_json::Map::len);
    let detail = format!("embedded defaults.json valid ({sections} sections, doc.rules.v2)");
    Check::ok("defaults", detail)
}
