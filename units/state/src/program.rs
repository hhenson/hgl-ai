//! The program: the service with `serve`, else one command of `command.rs`.
use crate::{Projector, Shown, redact::single_line};
use anyhow::{Context, Result};
use hgl_ai_kit::{
    Check, UtcClock,
    command::{Command, Ctx, Done, Usage, WithValue, hub},
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    way,
};
use regex::Regex;
use serde_json::Value;
use std::{collections::HashSet, fs, sync::Arc};

const BUILT_SCHEMAS: &str = include_str!(concat!(env!("OUT_DIR"), "/schemas.json"));

#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
}

/// What the service alone reads. A command takes [`Settings`], so a bad value here
/// stops none.
#[derive(serde::Deserialize)]
struct Served {
    hub: HubSettings,
    usual_durations: Option<i64>,
}
impl Served {
    fn load(ctx: &Ctx) -> Result<(HubSettings, Shown)> {
        settings::load_from::<Self>(&ctx.host_file()?, "state")?.checked()
    }
    fn checked(self) -> Result<(HubSettings, Shown)> {
        let shown = self.usual_durations.map(Shown::new).transpose();
        Ok((self.hub, shown.context("[state]")?.unwrap_or_default()))
    }
}

pub struct Program;

impl Command for Program {
    fn unit(&self) -> &str {
        "state"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let mut checks = Vec::with_capacity(3);
        match load_hub_settings(ctx) {
            Ok(hub) => {
                checks.push(match Served::load(ctx) {
                    Ok(_) => Check::ok("settings", "[state.hub] loaded"),
                    Err(error) => Check::fail(
                        "settings",
                        single_line(&format!("{error:#}"), 256),
                        "correct usual_durations in [state] of the host file, or take it out",
                    ),
                });
                checks.push(check_credential(&hub));
            }
            Err(error) => {
                checks.push(Check::fail(
                    "settings",
                    single_line(&format!("{error:#}"), 256),
                    "configure [state.hub] in the host file",
                ));
            }
        }
        checks.push(check_schemas(BUILT_SCHEMAS));
        checks
    }
    fn run(&self, ctx: &Ctx) -> Result<Done> {
        if ctx.args.first().map(String::as_str) == Some("state")
            && ctx.args.get(1).map(String::as_str) == Some("health")
        {
            if ctx.args.len() > 2 {
                return Err(Usage("state health takes no extra arguments".into()).into());
            }
            if ctx.request.is_some() {
                return Err(Usage("state health takes no --request".into()).into());
            }
            return run_health(self, ctx);
        }
        // The list of ways needs no hub.
        if let Some(done) = crate::command::ways(&ctx.args) {
            return Ok(done);
        }
        crate::command::check_args(&ctx.args)?;
        let settings = || -> Result<HubSettings> {
            Ok(settings::load_from::<Settings>(&ctx.host_file()?, "state")?.hub)
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                // The service connects as itself, never by a turn's relay.
                if ctx.args.is_empty() || ctx.args == ["serve"] {
                    let (cfg, shown) = Served::load(ctx)?;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    let projector = Projector::default().showing(shown);
                    let running = crate::start_with(Arc::new(hub), projector).await?;
                    running.join().await?;
                    return Ok(Done::new(Value::Null, ""));
                }
                // In a control seat's turn there may be no host file: it is read only
                // where there is no relay.
                let hub = hub(ctx, settings).await?;
                crate::command::run(hub.as_ref(), &ctx.args).await
            })
    }
}

fn run_health(cmd: &dyn Command, ctx: &Ctx) -> Result<Done> {
    let checks = cmd.checks(ctx);
    let value = way::health(cmd.unit(), cmd.version(), &checks);
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let text = format!("{} {}\n{}", cmd.unit(), cmd.version(), lines.join("\n"));
    if way::any_fail(&checks) {
        return Err(WithValue::new(anyhow::anyhow!("a check failed"), value)
            .text(text)
            .into());
    }
    Ok(Done::new(value, text))
}

fn load_hub_settings(ctx: &Ctx) -> Result<HubSettings> {
    let hub = settings::load_from::<Settings>(&ctx.host_file()?, "state")?.hub;
    anyhow::ensure!(!hub.url.trim().is_empty(), "[state.hub] url is empty");
    Ok(hub)
}

fn check_credential(hub: &HubSettings) -> Check {
    if hub.credential.trim().is_empty() {
        return Check::fail(
            "credential",
            "[state.hub] credential is empty",
            "set credential in [state.hub] of the host file",
        );
    }
    let path = match hub.credential_path() {
        Ok(path) => path,
        Err(error) => {
            return Check::fail(
                "credential",
                single_line(&format!("{error:#}"), 256),
                "check credential in [state.hub] of the host file",
            );
        }
    };
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(error) => {
            return Check::fail(
                "credential",
                single_line(&format!("opening {}: {error}", path.display()), 256),
                "check that the [state.hub] credential file exists and is readable",
            );
        }
    };
    if !meta.is_file() {
        return Check::fail(
            "credential",
            single_line(&format!("{} is not a regular file", path.display()), 256),
            "point [state.hub] credential at the state NKey file",
        );
    }
    match fs::File::open(&path) {
        Ok(file) => match file.metadata() {
            Ok(meta) if meta.is_file() => Check::ok("credential", "readable"),
            Ok(_) => Check::fail(
                "credential",
                single_line(&format!("{} is not a regular file", path.display()), 256),
                "point [state.hub] credential at the state NKey file",
            ),
            Err(error) => Check::fail(
                "credential",
                single_line(&format!("reading {}: {error}", path.display()), 256),
                "check permissions on the [state.hub] credential file",
            ),
        },
        Err(error) => Check::fail(
            "credential",
            single_line(&format!("opening {}: {error}", path.display()), 256),
            "check that the [state.hub] credential file exists and is readable",
        ),
    }
}

fn check_schemas(raw: &str) -> Check {
    match verify_schemas(raw) {
        Ok((schemas, patterns)) => Check::ok(
            "schemas",
            format!("{schemas} schemas, {patterns} patterns compiled"),
        ),
        Err(why) => Check::fail(
            "schemas",
            single_line(&why, 256),
            "rebuild state from a clean checkout",
        ),
    }
}

fn verify_schemas(raw: &str) -> std::result::Result<(usize, usize), String> {
    fn collect<'a>(v: &'a Value, seen: &mut HashSet<&'a str>) -> std::result::Result<(), String> {
        match v {
            Value::Object(m) => {
                if let Some(p) = m.get("pattern").and_then(Value::as_str)
                    && seen.insert(p)
                    && let Err(e) = Regex::new(p)
                {
                    return Err(format!("invalid schema pattern: {e}"));
                }
                for field in m.values() {
                    collect(field, seen)?;
                }
            }
            Value::Array(a) => {
                for field in a {
                    collect(field, seen)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    let value: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(e) => return Err(format!("parsing built-in schemas: {e}")),
    };
    let Some(schemas) = value.as_object() else {
        return Err("built-in schemas root is not an object".into());
    };
    if schemas.is_empty() {
        return Err("built-in schemas map is empty".into());
    }
    if schemas
        .keys()
        .filter(|id| id.starts_with("evt."))
        .any(|id| id.rsplit_once(".v").is_none())
    {
        return Err("built-in event schema key is missing version suffix".into());
    }
    let mut seen = HashSet::new();
    collect(&value, &mut seen)?;
    Ok((schemas.len(), seen.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::way::Level;

    #[test]
    fn built_in_schemas_compile_and_bad_inputs_fail() {
        let ok = check_schemas(BUILT_SCHEMAS);
        assert_eq!(ok.level, Level::Ok, "{ok:?}");
        assert!(ok.detail.contains("schemas,") && ok.detail.contains("patterns compiled"));

        for bad in [
            "not json",
            "[]",
            "{}",
            r#"{"evt.bad":{}}"#,
            r#"{"doc.state.task.v1":{"properties":{"x":{"pattern":"["}}}}"#,
        ] {
            let check = check_schemas(bad);
            assert_eq!(check.level, Level::Fail, "{bad}: {check:?}");
            assert!(check.fix.is_some(), "{bad}: {check:?}");
        }
    }

    #[test]
    fn only_the_service_reads_usual_durations() {
        let table = |line: &str| {
            format!("[state]\n{line}\n[state.hub]\nurl = \"hub\"\ncredential = \"key\"\n")
        };
        let path = std::path::Path::new("host.toml");
        let served = |line: &str| {
            let read = settings::parse_at::<Served>(&table(line), path, "state");
            read.map_err(anyhow::Error::from)
                .and_then(Served::checked)
                .map(|(_, shown)| shown)
        };
        assert_eq!(served("").unwrap(), Shown::default());
        assert_eq!(
            served("usual_durations = 7").unwrap(),
            Shown::new(7).unwrap()
        );
        for bad in ["0", "-3", "201", "1.5", "\"many\"", "[]"] {
            let line = format!("usual_durations = {bad}");
            let why = format!("{:#}", served(&line).unwrap_err());
            assert!(why.contains("usual_durations"), "{bad}: {why}");
            let command = settings::parse_at::<Settings>(&table(&line), path, "state");
            assert_eq!(command.unwrap().hub.url, "hub", "{bad}");
        }
    }

    #[test]
    fn empty_credential_fails_check() {
        let hub = HubSettings {
            url: "nats://127.0.0.1:4222".into(),
            credential: "   ".into(),
        };
        let check = check_credential(&hub);
        assert_eq!(check.level, Level::Fail);
        assert!(check.fix.is_some());
    }
}
