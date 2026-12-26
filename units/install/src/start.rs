//! Start staged services and wait for each one's own health report.
use crate::{
    client::{Host, Limits, Settings},
    hub, release,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{Check, Hub, UtcClock, hub::nats::NatsHub, testing::layout::Layout, way::Level};
use std::{future::Future, sync::Arc, time::Duration};

/// The lander judges by every event from the first one (#2410). It must start
/// while the hub still holds that one.
pub async fn first_event_is_there(js: &async_nats::jetstream::Context) -> Result<()> {
    let info = js.get_stream("EVT").await?.cached_info().state.clone();
    ensure!(
        info.last_sequence == 0 || info.first_sequence == 1,
        "the hub no longer holds its first event (the oldest is number {}). The lander cannot \
         prove what it missed, so it must not start. Ask the architect (hgl-ai#2426)",
        info.first_sequence
    );
    Ok(())
}

/// Stop the hub for a snapshot, or start it again. Starting waits until it is
/// ready. No service may lose it: `free` only checks that. `apart` gives those that use it
/// under a login of their own, which this login's manager does not know.
pub fn hub(
    verb: &str,
    control: impl Fn(&[&str]) -> Result<String>,
    apart: impl Fn() -> Result<Vec<String>>,
) -> Result<()> {
    if verb != "start" {
        for name in hub::APPLICATIONS {
            let slots = crate::pair::SLOTS.map(|s| crate::pair::slot(name, s));
            let uses = |service: &String| {
                let is = |ask: &str, yes: &str| control(&[ask, service]).is_ok_and(|s| s == yes);
                is("is-active", "active") || is("is-enabled", "enabled")
            };
            ensure!(
                !uses(&crate::pair::single(name)) && !slots.iter().any(uses),
                "{name} uses the hub. Stop and disable the v3 services first"
            );
        }
        let apart = apart()?;
        ensure!(
            apart.is_empty(),
            "the hub is in use by {}. As root, stop and disable what is named first",
            apart.join(", ")
        );
    }
    if verb == "free" {
        return Ok(());
    }
    control(&[verb, "hgl-v3-nats.service"]).with_context(|| format!("cannot {verb} the v3 hub"))?;
    Ok(())
}

/// The staged readers of the landing policy. Those that run are named, with the
/// one that starts first at the front. `stop` leaves none running.
pub fn readers(
    verb: &str,
    staged: impl Fn(&str) -> bool,
    label: impl Fn(&str) -> Result<String>,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<Vec<&'static str>> {
    let staged = crate::doctor::POLICY_READERS
        .into_iter()
        .filter(|name| staged(name));
    let state = |service: &str| control(&["show", "-p", "ActiveState", "--value", service]);
    let mut running = vec![];
    for name in staged {
        let service = label(name)?;
        if verb == "stop" {
            control(&["stop", &service]).with_context(|| format!("cannot stop {name}"))?;
        }
        match state(&service)?.as_str() {
            "inactive" | "failed" => (),
            "active" if verb != "stop" => {
                ensure!(
                    control(&["is-enabled", &service]).is_ok_and(|s| s == "enabled"),
                    "{name} runs but is not enabled. Enable {service} or stop it first"
                );
                running.push(name);
            }
            other => anyhow::bail!("{service} is {other:?}, neither running nor stopped"),
        }
    }
    Ok(running)
}

fn parse_wait(text: &str) -> Result<Duration> {
    hgl_ai_kit::settings::parse_duration(text).context("invalid wait")
}

/// Parse `install start [--wait DUR] [WAIT] NAMES...`.
/// An explicit `--wait DUR` (or `--wait=DUR`) or a leading positional duration overrides
/// `[limits] start_health_seconds`.
pub fn parse_args<'a>(args: &[&'a str]) -> Result<(Option<Duration>, Vec<&'a str>)> {
    let mut wait = None;
    let mut names = vec![];
    let mut i = 0;
    if let Some(&first) = args.first()
        && first.trim().starts_with(|c: char| c.is_ascii_digit())
    {
        wait = Some(parse_wait(first)?);
        i = 1;
    }
    while i < args.len() {
        let arg = args[i];
        if arg == "--wait" {
            ensure!(wait.is_none(), "wait given more than once");
            let dur = args.get(i + 1).context("invalid wait")?;
            wait = Some(parse_wait(dur)?);
            i += 2;
        } else if let Some(dur) = arg.strip_prefix("--wait=") {
            ensure!(wait.is_none(), "wait given more than once");
            wait = Some(parse_wait(dur)?);
            i += 1;
        } else if arg.starts_with('-') {
            bail!("unexpected option {arg}, see help install");
        } else {
            names.push(arg);
            i += 1;
        }
    }
    ensure!(
        wait.is_some() || !names.is_empty(),
        "expected at least one service name, see help install"
    );
    Ok((wait, names))
}

/// The health-report wait that `install start` uses: an explicit CLI override, or
/// `[limits] start_health_seconds` of the host file.
pub fn wait_for(limits: &Limits, given: Option<Duration>) -> Duration {
    given.unwrap_or_else(|| Duration::from_secs(limits.start_health_seconds.into()))
}

pub async fn run(
    host: &Host,
    names: &[&str],
    wait: Option<Duration>,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<()> {
    for name in names {
        ensure!(
            host.apart(name)?.is_none(),
            "{name} has a login of its own here, and its service is the host's. As root: \
             systemctl start {}, or install {name} FILE",
            crate::console::service(name)
        );
    }
    let settings = host.settings()?;
    for name in names {
        ensure!(
            hub::APPLICATIONS.contains(name) && settings.program.contains_key(*name),
            "{name} is not staged"
        );
    }
    let wait = wait_for(&settings.limits, wait);
    let layout = hub::contracts()?;
    let (js, client) = operator(host, &settings).await?;
    let services = names
        .iter()
        .map(|name| Ok((*name, crate::pair::to_start(&host.home, name)?)))
        .collect::<Result<Vec<_>>>()?;
    each(
        &js,
        &client,
        &layout,
        &settings.host,
        &services,
        wait,
        control,
    )
    .await
}

/// The connections of the administrator and of the operator to this host's hub.
pub async fn operator(
    host: &Host,
    settings: &Settings,
) -> Result<(async_nats::jetstream::Context, NatsHub)> {
    let (keys, _, _) = host.audit(settings)?;
    let (_, js) = keys.admin(&settings.endpoint).await?;
    let id = hub::contracts()?.operator;
    let operator = keys.users.iter().find(|k| k.identity == id);
    let operator = operator.context("missing operator")?;
    let client = NatsHub::connect_with(&settings.endpoint, operator, Arc::new(UtcClock)).await?;
    Ok((js, client))
}

/// Wait for a started service's own report, and name what is not ready in it.
pub async fn healthy(
    client: &dyn Hub,
    name: &str,
    at: Option<&str>,
    wait: Duration,
    log: &str,
) -> Result<()> {
    let checks = crate::doctor::service_within(client, name, at, wait)
        .await
        .with_context(|| {
            format!(
                "{name} was started but gave no health report within {}s. Its log is {log}",
                wait.as_secs()
            )
        })?;
    settled(name, &checks)
}

/// Name what is not ready. Only one failed check is an error: the release's own of its list
/// (hgl-ai#4459). The rights on the forge came from the installed list, and the service could
/// not verify that this is the one it has built in. The check's detail says why.
fn settled(name: &str, checks: &[Check]) -> Result<()> {
    let own_list = |c: &Check| {
        name == release::NAME && c.level == Level::Fail && c.name == format!("{name} list")
    };
    let mut failed = None;
    let mut others = vec![];
    for check in checks.iter().filter(|c| c.level != Level::Ok) {
        if own_list(check) {
            failed = Some(check.line());
        } else {
            others.push(format!("  not ready yet: {}", check.line()));
        }
    }
    if let Some(line) = failed {
        // A failed step passes on its error alone, so that holds the others too.
        others.insert(
            0,
            format!("{name} runs, but its check of the list failed: {line}"),
        );
        bail!("{}", others.join("\n"));
    }
    for line in others {
        report!("{line}");
    }
    Ok(())
}

async fn each_with<F, Fut>(
    first_event: F,
    client: &dyn Hub,
    layout: &Layout,
    host: &str,
    services: &[(&str, String)],
    wait: Duration,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    for (name, service) in services {
        let enabled = control(&["is-enabled", service]).is_ok_and(|s| s == "enabled");
        let runs = enabled && control(&["is-active", service]).is_ok_and(|s| s == "active");
        if *name == "lander" && !enabled {
            first_event().await?;
        }
        if !runs {
            control(&["enable", "--now", service])
                .with_context(|| format!("cannot start {name}"))?;
        }
        let unit = layout.units.iter().find(|u| u.unit == *name);
        let at = unit.is_some_and(|u| u.per_host).then_some(host);
        let log = format!(".local/state/hgl-v3/logs/{name}.log");
        healthy(client, name, at, wait, &log).await?;
        report!(
            "{name} {}",
            if runs { "already runs" } else { "is started" }
        );
    }
    Ok(())
}

async fn each(
    js: &async_nats::jetstream::Context,
    client: &dyn Hub,
    layout: &Layout,
    host: &str,
    services: &[(&str, String)],
    wait: Duration,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<()> {
    each_with(
        || first_event_is_there(js),
        client,
        layout,
        host,
        services,
        wait,
        control,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_failed_list_check_of_the_release_is_an_error_and_no_other_is() {
        // What `install` makes of a unit's report, and the lines that it prints.
        let go = |unit: &str, rows: &[(&str, &str)]| {
            let row = |(name, level): &(&str, &str)| {
                serde_json::json!({
                    "name": name, "level": level, "detail": "why", "fix": "mend"
                })
            };
            let rows: Vec<_> = rows.iter().map(row).collect();
            let report = serde_json::json!({"version": "1", "checks": rows}).to_string();
            let output = crate::sys::Output::success(report);
            let checks = crate::doctor::command_summary(unit, &output).unwrap();
            crate::MESSAGES.set(Some(vec![]));
            let ended = settled(unit, &checks).map_err(|e| e.to_string());
            (ended, crate::MESSAGES.take().unwrap())
        };
        let shown = |line: &str| vec![format!("  not ready yet: {line}: why; fix: mend")];

        let why = go("release", &[("prepare", "fail"), ("list", "fail")]).0;
        let why = why.unwrap_err();
        assert!(why.contains("FAIL release list: why; fix: mend"), "{why}");
        // The other one is not lost.
        assert!(why.contains(&shown("FAIL release prepare")[0]), "{why}");

        // Any other failed check is printed, and so is a list that is only warned of.
        for (unit, rows, line) in [
            (
                "release",
                &[("list", "ok"), ("prepare", "fail")][..],
                "FAIL release prepare",
            ),
            ("release", &[("list", "warn")], "warn release list"),
            ("rules", &[("list", "fail")], "FAIL rules list"),
        ] {
            assert_eq!(go(unit, rows), (Ok(()), shown(line)));
        }
        assert_eq!(go("release", &[("list", "ok")]), (Ok(()), vec![]));
    }

    #[test]
    fn the_hub_stops_only_while_no_service_uses_it() {
        let calls = RefCell::new(vec![]);
        let control = |busy: &'static str| {
            let calls = &calls;
            move |args: &[&str]| -> Result<String> {
                calls.borrow_mut().push(args.join(" "));
                Ok(if args.join(" ") == busy { "active" } else { "" }.into())
            }
        };
        let none = || -> Result<Vec<String>> { Ok(vec![]) };
        let why = super::hub("stop", control("is-active hgl-v3-rules.service"), none).unwrap_err();
        assert!(why.to_string().contains("rules uses the hub"));
        assert!(!calls.take().iter().any(|c| c.starts_with("stop")));
        // Nor while one with a login of its own does, or while that is not known.
        let console = || -> Result<Vec<String>> { Ok(vec!["console (the host's own)".into()]) };
        let unknown = || -> Result<Vec<String>> { bail!("no answer") };
        for verb in ["free", "stop"] {
            let why = super::hub(verb, control("none"), console).unwrap_err();
            assert!(why.to_string().contains("in use by console"), "{why}");
            assert!(super::hub(verb, control("none"), unknown).is_err());
        }
        super::hub("free", control("none"), none).unwrap();
        assert!(!calls.take().iter().any(|c| c.starts_with("stop")));
        super::hub("stop", control("none"), none).unwrap();
        assert_eq!(calls.take().last().unwrap(), "stop hgl-v3-nats.service");
        // Starting it again never depends on the services.
        let rules = control("is-active hgl-v3-rules.service");
        super::hub("start", rules, unknown).unwrap();
        assert_eq!(calls.take(), ["start hgl-v3-nats.service"]);
    }

    #[test]
    fn the_readers_of_the_policy_are_seen_to_run_or_to_be_stopped() {
        // The state of each service, and whether a stop works. The forge adaptor runs.
        let go = |verb: &str, lander: &str, coordinator: &str, enabled: bool, stops: bool| {
            let stopped = RefCell::new(vec![]);
            let found = readers(
                verb,
                |_| true,
                |name| Ok(crate::pair::single(name)),
                |args| {
                    let service = args.last().unwrap().to_string();
                    let state = match service.as_str() {
                        "hgl-v3-lander.service" => lander,
                        "hgl-v3-coordinator.service" => coordinator,
                        "hgl-v3-forge.service" => "active",
                        _ => panic!("{args:?}"),
                    };
                    Ok(match args[0] {
                        "stop" => {
                            stopped.borrow_mut().push(service);
                            ""
                        }
                        "is-enabled" if enabled => "enabled",
                        "is-enabled" => "disabled",
                        _ if stops && stopped.borrow().contains(&service) => "inactive",
                        _ => state,
                    }
                    .into())
                },
            );
            (found.map_err(|e| e.to_string()), stopped.into_inner().len())
        };
        let all = Ok(vec!["lander", "coordinator", "forge"]);
        assert_eq!(go("running", "active", "active", true, true), (all, 0));
        let one = Ok(vec!["coordinator", "forge"]);
        assert_eq!(go("running", "failed", "active", true, true), (one, 0));
        let why = go("running", "active", "active", false, true).0;
        assert!(why.unwrap_err().contains("not enabled"));
        // Between two starts it could still read the old policy.
        let why = go("running", "activating", "active", true, true).0;
        assert!(why.unwrap_err().contains("neither running nor stopped"));
        let none = Ok(vec![]);
        assert_eq!(go("stop", "active", "activating", true, true), (none, 3));
        assert!(go("stop", "active", "active", true, false).0.is_err());
        let none = readers(
            "stop",
            |_| false,
            |name| Ok(crate::pair::single(name)),
            |_| panic!("nothing is staged"),
        );
        assert_eq!(none.unwrap(), Vec::<&str>::new());
    }

    #[test]
    fn start_parses_default_flag_and_positional_wait_and_rejects_bad_args() {
        let sec = Duration::from_secs;
        assert!(parse_args(&[]).is_err());
        let got = parse_args(&["builder", "rules"]).unwrap();
        assert_eq!(got, (None, vec!["builder", "rules"]));
        let got = parse_args(&["60s", "lander", "forge"]).unwrap();
        assert_eq!(got, (Some(sec(60)), vec!["lander", "forge"]));
        let got = parse_args(&["60s"]).unwrap();
        assert_eq!(got, (Some(sec(60)), vec![]));
        let got = parse_args(&["--wait", "60s"]).unwrap();
        assert_eq!(got, (Some(sec(60)), vec![]));
        let got = parse_args(&["120", "builder"]).unwrap();
        assert_eq!(got, (Some(sec(120)), vec!["builder"]));
        let got = parse_args(&["--wait", "15s", "builder", "rules"]).unwrap();
        assert_eq!(got, (Some(sec(15)), vec!["builder", "rules"]));
        let got = parse_args(&["--wait=2m", "builder"]).unwrap();
        assert_eq!(got, (Some(sec(120)), vec!["builder"]));
        let got = parse_args(&["builder", "--wait", "30s"]).unwrap();
        assert_eq!(got, (Some(sec(30)), vec!["builder"]));
        for bad in [
            &["60x", "builder"][..],
            &["--wait"][..],
            &["--wait", "soon", "builder"][..],
            &["--wait=bad", "builder"][..],
            &["60s", "--wait", "15s", "builder"][..],
            &["--wait", "60s", "--wait", "15s", "builder"][..],
            &["--unknown", "builder"][..],
        ] {
            assert!(parse_args(bad).is_err(), "{bad:?}");
        }
        let configured = Limits {
            start_health_seconds: 120,
            ..Limits::default()
        };
        assert_eq!(wait_for(&Limits::default(), None), sec(90));
        assert_eq!(wait_for(&configured, None), sec(120));
        assert_eq!(wait_for(&configured, Some(sec(15))), sec(15));
    }

    #[tokio::test]
    async fn starting_health_report_is_alive_and_configured_wait_applies() {
        use futures::StreamExt as _;
        use hgl_ai_kit::{Clock as _, hub::memory::MemoryHub, way};

        let (hub, clock) = MemoryHub::scripted();
        hub.unit("builder", "builder", true);
        hub.unit("rules", "rules", false);
        hub.unit("operator", "operator", false);
        hub.only("req.builder.health", &["operator"]);
        hub.only("req.rules.health", &["operator"]);

        let layout = hub::contracts().unwrap();
        let operator = hub.connect("operator");
        let builder = hub.connect("builder.one");
        let rules = hub.connect("rules");
        let mut builder_reqs = builder.requests("builder").await.unwrap();
        let mut rules_reqs = rules.requests("rules").await.unwrap();

        let limits = Limits {
            start_health_seconds: 120,
            ..Limits::default()
        };
        let (given, names) = parse_args(&["builder", "rules"]).unwrap();
        let wait = wait_for(&limits, given);
        let services: Vec<_> = names
            .iter()
            .map(|name| (*name, crate::pair::single(name)))
            .collect();
        let started = RefCell::new(vec![]);
        let control = |args: &[&str]| -> Result<String> {
            if let ["enable", "--now", service] = args {
                started.borrow_mut().push((*service).to_owned());
            }
            Ok(String::new())
        };

        crate::MESSAGES.set(Some(vec![]));
        let start = each_with(
            || async { Ok(()) },
            &operator,
            &layout,
            "one",
            &services,
            wait,
            control,
        );
        let respond = async {
            let d = builder_reqs.next().await.unwrap().unwrap();
            let req = d.message.as_ref().unwrap();
            assert_eq!(req.env.kind, "req.builder.health");
            assert_eq!(req.env.host.as_deref(), Some("one"));
            let now = clock.now();
            let until = now + Duration::from_secs(120);
            assert_eq!(req.env.until, Some(until));
            // Past the 90 s default, still within the configured 120 s limit.
            clock.advance(now + Duration::from_secs(100) - now);
            let check = Check::warn(
                "startup",
                "starting: reads the working copies",
                "wait for startup to finish",
            );
            let report = way::health("builder", "0.1.0", &[check]);
            let reply = way::Reply::value(report).body(&req.env.id);
            builder.answer(req, reply).await.unwrap();
            d.ack().await.unwrap();

            let d = rules_reqs.next().await.unwrap().unwrap();
            let req = d.message.as_ref().unwrap();
            assert_eq!(req.env.kind, "req.rules.health");
            let ok = Check::ok("ready", "serving");
            let report = way::health("rules", "0.1.0", &[ok]);
            let reply = way::Reply::value(report).body(&req.env.id);
            rules.answer(req, reply).await.unwrap();
            d.ack().await.unwrap();
        };
        let (ended, ()) = tokio::join!(start, respond);
        let messages = crate::MESSAGES.take().unwrap();
        ended.unwrap();
        let expected = ["hgl-v3-builder.service", "hgl-v3-rules.service"];
        assert_eq!(started.into_inner(), expected);
        let warn = "  not ready yet: warn builder startup: starting: reads the working copies; \
                    fix: wait for startup to finish";
        let done = [warn, "builder is started", "rules is started"];
        assert_eq!(messages, done);
    }

    #[tokio::test]
    async fn start_times_out_at_configured_limit_and_honors_cli_override() {
        use futures::StreamExt as _;
        use hgl_ai_kit::{Clock as _, hub::memory::MemoryHub};

        let layout = hub::contracts().unwrap();
        let limits = Limits {
            start_health_seconds: 120,
            ..Limits::default()
        };
        for (cli, expected_secs) in [
            (&["builder", "rules"][..], 120u64),
            (&["--wait", "15s", "builder", "rules"][..], 15),
            (&["25s", "builder", "rules"][..], 25),
        ] {
            let (hub, clock) = MemoryHub::scripted();
            hub.unit("builder", "builder", true);
            hub.unit("rules", "rules", false);
            hub.unit("operator", "operator", false);
            hub.only("req.builder.health", &["operator"]);
            hub.only("req.rules.health", &["operator"]);

            let operator = hub.connect("operator");
            let builder = hub.connect("builder.one");
            let mut builder_reqs = builder.requests("builder").await.unwrap();

            let (given, names) = parse_args(cli).unwrap();
            let wait = wait_for(&limits, given);
            assert_eq!(wait, Duration::from_secs(expected_secs));
            let services: Vec<_> = names
                .iter()
                .map(|name| (*name, crate::pair::single(name)))
                .collect();
            let started = RefCell::new(vec![]);
            let control = |args: &[&str]| -> Result<String> {
                if let ["enable", "--now", service] = args {
                    started.borrow_mut().push((*service).to_owned());
                }
                Ok(String::new())
            };

            let start = each_with(
                || async { Ok(()) },
                &operator,
                &layout,
                "one",
                &services,
                wait,
                control,
            );
            let expire = async {
                let d = builder_reqs.next().await.unwrap().unwrap();
                let req = d.message.as_ref().unwrap();
                let now = clock.now();
                let until = now + Duration::from_secs(expected_secs);
                assert_eq!(req.env.until, Some(until));
                clock.advance(until + Duration::from_secs(1) - now);
            };
            let (ended, ()) = tokio::join!(start, expire);
            let why = ended.unwrap_err().to_string();
            let want = format!("gave no health report within {expected_secs}s");
            assert!(why.contains(&want), "{cli:?}: {why}");
            assert!(why.contains("logs/builder.log"), "{cli:?}: {why}");
            // Subsequent services are not started after a timeout.
            assert_eq!(started.into_inner(), ["hgl-v3-builder.service"]);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::{Service, service::Unit, testing::layout::LaidOut};
    use std::{cell::RefCell, collections::BTreeSet};

    struct Played;
    impl Unit for Played {}

    #[tokio::test]
    async fn the_lander_starts_only_while_the_first_event_is_there() {
        let layout = hub::contracts().unwrap();
        let laid = LaidOut::start(&layout, &["lander", "rules", "operator"]).await;
        let clock = || Arc::new(UtcClock);
        let client = laid.connect("operator", clock()).await.unwrap();
        let js = laid.admin();
        first_event_is_there(js).await.unwrap();

        let on = RefCell::new(BTreeSet::new());
        let calls = RefCell::new(vec![]);
        let control = |args: &[&str]| -> Result<String> {
            calls.borrow_mut().push(args.join(" "));
            let known = on.borrow().contains(*args.last().unwrap());
            Ok(match args {
                ["is-enabled", _] if known => "enabled".into(),
                ["is-active", _] if known => "active".into(),
                ["enable", "--now", service] => {
                    on.borrow_mut().insert((*service).to_owned());
                    String::new()
                }
                _ => String::new(),
            })
        };
        let names = ["lander", "rules"];
        let mut running = vec![];
        for name in names {
            let hub = Arc::new(laid.connect(name, clock()).await.unwrap());
            running.push(Service::new(name, "1", hub).start(Played).await.unwrap());
        }
        let wait = Duration::from_secs(60);
        let go = |names: &'static [&'static str], wait| {
            let services: Vec<_> = names
                .iter()
                .map(|name| (*name, crate::pair::single(name)))
                .collect();
            let (client, layout) = (&client, &layout);
            async move { each(js, client, layout, "one", &services, wait, control).await }
        };
        let starts = || {
            let calls = calls.take();
            calls.into_iter().filter(|c| c.starts_with("enable"))
        };
        go(&["lander", "rules"], wait).await.unwrap();
        assert_eq!(
            starts().collect::<Vec<_>>(),
            [
                "enable --now hgl-v3-lander.service",
                "enable --now hgl-v3-rules.service"
            ]
        );

        // The hub drops its first event later: the lander that runs stays.
        let mut events = js.get_stream("EVT").await.unwrap();
        assert!(events.info().await.unwrap().state.last_sequence >= 2);
        events.purge().sequence(2).await.unwrap();
        go(&["lander", "rules"], wait).await.unwrap();
        assert_eq!(starts().count(), 0);
        on.borrow_mut().clear();
        let why = go(&["lander"], wait).await.unwrap_err().to_string();
        assert!(why.contains("no longer holds its first event"), "{why}");
        assert_eq!(starts().count(), 0);

        // One that says nothing is named, with its log.
        for service in running {
            service.stop().await.unwrap();
        }
        let why = go(&["rules"], Duration::ZERO).await.unwrap_err();
        assert!(why.to_string().contains("logs/rules.log"), "{why}");
    }
}
