//! The program: the service with `serve`, else one command of `command.rs`.
use crate::{BesideReads, HostVersion, Projector, Shown, redact::single_line};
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
use std::{collections::HashSet, fs, sync::Arc, time::Duration};

const BUILT_SCHEMAS: &str = include_str!(concat!(env!("OUT_DIR"), "/schemas.json"));

#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
    /// As it stands in the file: only the service and the health look at it, so a
    /// bad one stops no command.
    usual_durations: Option<Value>,
    /// The same.
    ///
    /// setting: 1000 | no | move: service policy #7628
    beside_reads_per_second: Option<Value>,
    /// setting: from the history | no | move: service handoff wait #7284
    handoff_seconds: Option<Value>,
    rebuild_attempts: Option<Value>,
    /// As `usual_durations`.
    ///
    /// setting: 1 | no | move: version of doc.state.host until its readers take v2 #7995
    host_version: Option<Value>,
    /// How long the service waits for the hub's answer to one write or read.
    answer_for: Option<Value>,
}
impl Settings {
    fn load(ctx: &Ctx) -> Result<Self> {
        Ok(settings::load_from(&ctx.host_file()?, "state")?)
    }
    /// None: as long as a full read of the history can take.
    fn handoff(&self) -> Result<Option<chrono::Duration>> {
        let Some(given) = &self.handoff_seconds else {
            return Ok(None);
        };
        let seconds = given.as_i64().filter(|n| (1..=86400).contains(n));
        let seconds =
            seconds.context("[state]: handoff_seconds must be a whole number from 1 to 86400")?;
        Ok(Some(chrono::Duration::seconds(seconds)))
    }
    fn shown(&self) -> Result<Shown> {
        number(&self.usual_durations, "usual_durations", Shown::new)
    }
    fn attempts(&self) -> Result<crate::rebuild::Attempts> {
        number(
            &self.rebuild_attempts,
            "rebuild_attempts",
            crate::rebuild::Attempts::new,
        )
    }
    /// The hub can stall for longer than the kit waits as it takes the first write to an
    /// old key, and a stop there loses the whole fold.
    fn answer_for(&self) -> Result<Duration> {
        let Some(given) = &self.answer_for else {
            return Ok(Duration::from_secs(60));
        };
        given
            .as_str()
            .and_then(settings::parse_duration)
            .filter(|wait| (6..=600).contains(&wait.as_secs()))
            .context("[state]: answer_for is not a duration from 6s to 600s")
    }
    fn beside(&self) -> Result<BesideReads> {
        let name = "beside_reads_per_second";
        number(&self.beside_reads_per_second, name, BesideReads::new)
    }
    fn hosts(&self) -> Result<HostVersion> {
        number(&self.host_version, "host_version", HostVersion::new)
    }
}

fn number<T: Default>(
    given: &Option<Value>,
    name: &str,
    new: impl Fn(i64) -> Result<T>,
) -> Result<T> {
    let Some(given) = given else {
        return Ok(T::default());
    };
    let number = given.as_i64();
    new(number.with_context(|| format!("[state]: {name} is not a whole number"))?)
        .context("[state]")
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
        match load_settings(ctx) {
            Ok(settings) => {
                checks.push(
                    match settings
                        .shown()
                        .and_then(|_| settings.beside())
                        .and_then(|_| settings.attempts())
                        .and_then(|_| settings.handoff())
                        .and_then(|_| settings.answer_for())
                        .and_then(|_| settings.hosts())
                    {
                        Ok(_) => Check::ok("settings", "[state.hub] loaded"),
                        Err(error) => Check::fail(
                            "settings",
                            single_line(&format!("{error:#}"), 256),
                            "correct that key in [state] of the host file, or take it out",
                        ),
                    },
                );
                checks.push(check_credential(&settings.hub));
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
        let settings = || -> Result<HubSettings> { Ok(Settings::load(ctx)?.hub) };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                // The service connects as itself, never by a turn's relay.
                if ctx.args.is_empty() || ctx.args == ["serve"] {
                    let settings = Settings::load(ctx)?;
                    let cfg = &settings.hub;
                    let (shown, beside) = (settings.shown()?, settings.beside()?);
                    let limit = settings.handoff()?;
                    let attempts = settings.attempts()?;
                    let hosts = settings.hosts()?;
                    let clock = Arc::new(UtcClock);
                    let (key, wait) = (cfg.credential_path()?, settings.answer_for()?);
                    let hub = NatsHub::connect_waiting(&cfg.url, &key, clock, wait).await?;
                    let projector = Projector::configured_with_attempts(shown, beside, attempts)
                        .with_hosts(hosts);
                    crate::serve(Arc::new(hub), projector, limit, stops()?).await?;
                    return Ok(Done::new(Value::Null, ""));
                }
                // In a control seat's turn there may be no host file: it is read only
                // where there is no relay.
                let hub = hub(ctx, settings).await?;
                crate::command::run(hub.as_ref(), &ctx.args).await
            })
    }
}

#[cfg(unix)]
fn stops() -> Result<impl futures::Stream<Item = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let term = signal(SignalKind::terminate())?;
    Ok(futures::stream::unfold(term, |mut term| async move {
        term.recv().await.map(|()| ((), term))
    }))
}

#[cfg(not(unix))]
fn stops() -> Result<impl futures::Stream<Item = ()>> {
    Ok(futures::stream::pending())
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

fn load_settings(ctx: &Ctx) -> Result<Settings> {
    let settings = Settings::load(ctx)?;
    let url = settings.hub.url.trim();
    anyhow::ensure!(!url.is_empty(), "[state.hub] url is empty");
    Ok(settings)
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

    /// `good` is a value that `key` takes and what it is then.
    fn only_the_service_reads<T: PartialEq + std::fmt::Debug>(
        key: &str,
        value: impl Fn(&Settings) -> Result<T>,
        default: T,
        good: (&str, T),
        bad: &[&str],
    ) {
        let read = |line: &str| {
            let table =
                format!("[state]\n{line}\n[state.hub]\nurl = \"hub\"\ncredential = \"key\"\n");
            let path = std::path::Path::new("host.toml");
            settings::parse_at::<Settings>(&table, path, "state").unwrap()
        };
        assert_eq!(value(&read("")).unwrap(), default);
        let given = read(&format!("{key} = {}", good.0));
        assert_eq!(value(&given).unwrap(), good.1);
        for bad in bad {
            // A command takes the hub from the same table.
            let settings = read(&format!("{key} = {bad}"));
            assert_eq!(settings.hub.url, "hub", "{bad}");
            let why = format!("{:#}", value(&settings).unwrap_err());
            assert!(why.contains(key), "{bad}: {why}");
        }
    }

    #[test]
    fn a_command_ignores_what_only_the_service_reads() {
        only_the_service_reads(
            "usual_durations",
            Settings::shown,
            Shown::default(),
            ("7", Shown::new(7).unwrap()),
            &["0", "-3", "51", "1.5", "\"many\"", "[]"],
        );
        only_the_service_reads(
            "rebuild_attempts",
            Settings::attempts,
            crate::rebuild::Attempts::default(),
            ("3", crate::rebuild::Attempts::new(3).unwrap()),
            &["0", "-3", "256", "1.5", "\"many\"", "[]"],
        );
        only_the_service_reads(
            "beside_reads_per_second",
            Settings::beside,
            BesideReads::default(),
            ("40", BesideReads::new(40).unwrap()),
            &["0", "-3", "10001", "1.5", "\"many\"", "[]"],
        );
        only_the_service_reads(
            "handoff_seconds",
            Settings::handoff,
            None,
            ("30", Some(chrono::Duration::seconds(30))),
            &["0", "-3", "86401", "1.5", "\"many\"", "[]"],
        );
        only_the_service_reads(
            "answer_for",
            Settings::answer_for,
            Duration::from_secs(60),
            ("\"2m\"", Duration::from_secs(120)),
            &["60", "\"5s\"", "\"601s\"", "\"many\"", "[]"],
        );
        only_the_service_reads(
            "host_version",
            Settings::hosts,
            HostVersion::V1,
            ("2", HostVersion::V2),
            &["0", "-1", "3", "1.5", "\"v2\"", "[]"],
        );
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
