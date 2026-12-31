//! The unit's program: `src/main.rs` runs it as it is here.

use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::{Context, Result};
use hgl_ai_kit::command::{self, Command, Ctx, Done, Usage as UsageErr, WithValue};
use hgl_ai_kit::hub::nats::NatsHub;
use hgl_ai_kit::{Check, UtcClock, settings, way};

use crate::{command as usage_cmd, schema, seat, way as usage_way};

const MAX_SEAT_DAYS: usize = 366;
const HEALTH_USAGE: &str = "usage: hgl-ai usage health [--json]";
const SETTINGS_FIX: &str = "configure [usage] and [usage.hub] in the host file";
const CREDENTIAL_FIX: &str =
    "correct [usage.hub] in the host file, or let this login read the file";

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
    /// How many days `doc.usage.seat` shows.
    #[serde(default = "default_seat_days")]
    seat_days: usize,
    #[serde(default = "default_cache_bytes")]
    done_cache_bytes: usize,
    #[serde(default = "crate::spent::default_retry")]
    spent_retry_s: std::num::NonZeroU32,
}

fn default_cache_bytes() -> usize {
    crate::rollup::MAX_PUBLIC_BYTES
}

fn default_seat_days() -> usize {
    seat::DAYS.get()
}

/// The `hgl-ai-usage` command.
pub struct Usage;

/// Check raw CLI arguments for `health` usage errors (extra arguments or `--request`)
/// before `hgl_ai_kit::command::parse` reads and decodes any request payload, so
/// malformed JSON or an open stdin still returns `Usage` (exit 2) without blocking.
pub fn health_usage_error(args: &[String]) -> Option<UsageErr> {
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
        ["usage", "health", rest @ ..] | ["health", rest @ ..] => rest,
        _ => return None,
    };
    if let Some(extra) = rest.first() {
        let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
        return Some(UsageErr(msg));
    }
    if has_request {
        let msg = format!("health takes no --request; {HEALTH_USAGE}");
        return Some(UsageErr(msg));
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
    let parsed = match health_usage_error(args) {
        Some(usage) => Err(usage.into()),
        None => parse(args, stdin),
    };
    command::run_parsed(&Usage, args, parsed, stdin, out, err)
}

fn check_settings(ctx: &Ctx) -> (Check, Option<settings::HubSettings>) {
    let path = match ctx.host_file() {
        Ok(path) => path,
        Err(e) => {
            let fix = "set HGL_AI_HOST_FILE, XDG_CONFIG_HOME or HOME, or pass --host-file";
            return (Check::fail("settings", format!("{e:#}"), fix), None);
        }
    };
    let cfg: Settings = match settings::load_from(&path, "usage") {
        Ok(cfg) => cfg,
        Err(e) => return (Check::fail("settings", e.to_string(), SETTINGS_FIX), None),
    };
    if cfg.hub.url.trim().is_empty() {
        let check = Check::fail(
            "settings",
            "[usage.hub] url is empty",
            "set [usage.hub] url in the host file",
        );
        return (check, Some(cfg.hub));
    }
    if !(1..=MAX_SEAT_DAYS).contains(&cfg.seat_days) {
        let detail = format!(
            "[usage] seat_days must be in 1..={MAX_SEAT_DAYS} (got {})",
            cfg.seat_days
        );
        let fix = "set [usage] seat_days to a value in 1..=366";
        return (Check::fail("settings", detail, fix), Some(cfg.hub));
    }
    let detail = format!("seat_days = {}", cfg.seat_days);
    (Check::ok("settings", detail), Some(cfg.hub))
}

fn check_credential(hub: &settings::HubSettings) -> Check {
    if hub.credential.trim().is_empty() {
        return Check::fail(
            "credential",
            "[usage.hub] credential is empty",
            CREDENTIAL_FIX,
        );
    }
    let path = match hub.credential_path() {
        Ok(path) => path,
        Err(e) => return Check::fail("credential", format!("{e:#}"), CREDENTIAL_FIX),
    };
    let said = || format!("reading {}", path.display());
    // Looked at first: to open a pipe would wait for its writer.
    let meta = match std::fs::metadata(&path).with_context(said) {
        Ok(meta) => meta,
        Err(e) => return Check::fail("credential", format!("{e:#}"), CREDENTIAL_FIX),
    };
    if !meta.is_file() {
        let detail = format!("{} is not a regular file", path.display());
        return Check::fail("credential", detail, CREDENTIAL_FIX);
    }
    match std::fs::File::open(&path)
        .and_then(|mut file| std::io::copy(&mut file, &mut std::io::sink()))
        .with_context(said)
    {
        Ok(_) => Check::ok("credential", "readable"),
        Err(e) => Check::fail("credential", format!("{e:#}"), CREDENTIAL_FIX),
    }
}

fn check_schemas() -> Check {
    match schema::verify() {
        Ok((schemas, patterns)) => {
            let detail = format!("{schemas} built-in schemas, {patterns} patterns compiled");
            Check::ok("schemas", detail)
        }
        Err(why) => Check::fail("schemas", why, "rebuild and reinstall usage"),
    }
}

impl Usage {
    fn run_health(&self, ctx: &Ctx, rest: &[&str]) -> Result<Done> {
        if let Some(extra) = rest.first() {
            let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
            return Err(UsageErr(msg).into());
        }
        if ctx.request.is_some() {
            let msg = format!("health takes no --request; {HEALTH_USAGE}");
            return Err(UsageErr(msg).into());
        }
        let checks = self.checks(ctx);
        let value = way::health(self.unit(), self.version(), &checks);
        let lines: Vec<String> = checks.iter().map(Check::line).collect();
        let text = format!("{} {}\n{}", self.unit(), self.version(), lines.join("\n"));
        if way::any_fail(&checks) {
            let failed = anyhow::anyhow!("a check failed");
            return Err(WithValue::new(failed, value).text(text).into());
        }
        Ok(Done::new(value, text))
    }
}

impl Command for Usage {
    fn unit(&self) -> &str {
        "usage"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let (settings_check, hub) = check_settings(ctx);
        let mut checks = vec![settings_check];
        if let Some(hub) = hub {
            checks.push(check_credential(&hub));
        }
        checks.push(check_schemas());
        checks
    }

    fn run(&self, ctx: &Ctx) -> Result<Done> {
        // Before the settings are read: the group word alone needs none.
        let serve = usage_cmd::serves(&ctx.args)?;
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["usage"]).unwrap_or(&args);
        if let ["health", rest @ ..] = args {
            return self.run_health(ctx, rest);
        }
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let order = match args {
            ["override", ..] if ctx.request.is_some() => {
                return Err(UsageErr("override takes no --request".into()).into());
            }
            ["override"] => return Ok(usage_way::list()),
            ["override", rest @ ..] => Some(usage_way::parse(rest)?),
            _ => None,
        };
        let parsed = if serve || order.is_some() {
            None
        } else {
            Some(usage_cmd::parse(&ctx.args)?)
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`. All else is the unit's, with `[usage.hub]`.
        let Settings {
            hub: cfg,
            seat_days,
            done_cache_bytes,
            spent_retry_s,
        } = if order.is_some() {
            Settings {
                hub: settings::load_from(&path, "hub")?,
                seat_days: default_seat_days(),
                done_cache_bytes: default_cache_bytes(),
                spent_retry_s: crate::spent::default_retry(),
            }
        } else {
            settings::load_from(&path, "usage")?
        };
        // More could outgrow a document of the hub.
        anyhow::ensure!(
            (1..=MAX_SEAT_DAYS).contains(&seat_days),
            "[usage] seat_days must be in 1..={MAX_SEAT_DAYS}"
        );
        let seat_days = NonZeroUsize::new(seat_days).expect("checked non-zero");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                if let Some(order) = order {
                    return order.send(&hub).await;
                }
                if serve {
                    crate::service::start_cached(
                        Arc::new(hub),
                        seat_days,
                        done_cache_bytes,
                        spent_retry_s,
                    )
                    .await?
                    .join()
                    .await?;
                    return Ok(Done::new(serde_json::Value::Null, ""));
                }
                if let Some(parsed) = parsed {
                    return parsed.run(&hub).await;
                }
                usage_cmd::run(&hub, &ctx.args).await
            })
    }
}
