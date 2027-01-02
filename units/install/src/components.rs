//! Each component on the hub host: staged or not, running or stopped, and
//! what must hold before its first start there (hgl-ai#2426). The operator
//! starts every service. Nothing here starts, stops or writes.
use crate::{
    client::{Host, Settings},
    hub::{APART, APPLICATIONS},
    sys::{Cmd, System},
};
use anyhow::{Context as _, Result, ensure};
use async_nats::jetstream::{Context, stream::State as Stream};
use hgl_ai_kit::{
    Check, Time,
    clock::utc_stamp,
    hub::{EVENTS, nats},
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

/// What a component's build holds before it first starts on a live hub: unit,
/// statement, what it is for. The program cannot be asked, so the reviewed
/// profile states it in `includes`. The lander's is no issue number: neither
/// its service (#3251) nor the kit's read (#3270) saves the time by itself.
const NEEDS: [(&str, &str, &str); 2] = [
    (
        "tester",
        "hgl-ai#3193",
        "it reads no state of an older tester",
    ),
    (
        "lander",
        "hgl-ai#2410/evt-made",
        "it saves when EVT was made and compares it at each start and judgement, #2410 comment 122886 item 1",
    ),
];

type Need = (&'static str, &'static str);

/// What `unit` still needs beyond the changes stated for it.
fn lacking(unit: &str, stated: &[String]) -> Vec<Need> {
    NEEDS
        .iter()
        .filter(|(u, change, _)| *u == unit && !stated.iter().any(|s| s == change))
        .map(|(_, change, why)| (*change, *why))
        .collect()
}

/// Whether an earlier stage admitted `unit`: it was stated to hold what it
/// needs, and the hub held no state of it then.
fn admitted(s: &Settings, unit: &str) -> bool {
    let stated = s.includes.get(unit).map_or(&[][..], Vec::as_slice);
    lacking(unit, stated).is_empty()
}

/// Refuse a program whose profile does not state what it needs.
pub fn sufficient(unit: &str, stated: &[String]) -> Result<()> {
    if let Some((change, why)) = lacking(unit, stated).first() {
        anyhow::bail!(
            "{unit} needs a build of which this holds: {why}. Then state includes = [\"{change}\"] in its program table"
        );
    }
    Ok(())
}

/// Stage no such program, and record what the others state. The service cannot
/// start without a staged program.
pub fn admit(settings: &mut Settings, unit: &str, stated: &[String]) -> Result<()> {
    sufficient(unit, stated)?;
    if !stated.is_empty() {
        settings.includes.insert(unit.into(), stated.to_vec());
    }
    Ok(())
}

/// The units that this profile would admit for the first time. The hub must
/// hold no state of them. One that lacks its statement is refused later.
pub fn first_time<'a>(
    s: &Settings,
    programs: impl Iterator<Item = (&'a str, &'a [String])>,
) -> Vec<&'static str> {
    let given: Vec<_> = programs.collect();
    NEEDS
        .iter()
        .map(|(unit, ..)| *unit)
        .filter(|unit| {
            !admitted(s, unit)
                && given.iter().any(|(role, stated)| {
                    role.split('.').next() == Some(unit) && lacking(unit, stated).is_empty()
                })
        })
        .collect()
}

pub(crate) async fn written(js: &Context, unit: &str) -> Result<bool> {
    let name = format!("KV_{}", nats::bucket(unit));
    let bucket = js.get_stream(name).await?;
    Ok(bucket.cached_info().state.last_sequence > 0)
}

pub async fn unwritten(js: &Context, units: &[&str]) -> Result<()> {
    for unit in units {
        ensure!(
            !written(js, unit).await?,
            "the hub holds state of a {unit} that was never admitted here, ask the architect (hgl-ai#2426)"
        );
    }
    Ok(())
}

fn service(app: &str) -> String {
    format!("hgl-v3-{app}.service")
}

#[derive(Clone, Debug, PartialEq)]
enum File {
    Enabled,
    Disabled,
    /// Such as `masked`, `linked` or `enabled-runtime`, which a restart of
    /// the host forgets. The operator's steps lead to none of them.
    Other(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    active: bool,
    stopped: bool,
    failed: bool,
    file: File,
    /// The slot of a pair that this is, by its own name.
    slot: Option<String>,
}

/// Whether a service of this host may be asked for its health.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Local {
    Running,
    Stopped,
    /// It ended with an error, and nothing starts it again.
    Failed,
    /// Unknown, between two states, or changed since it was first read.
    Unsure,
}

pub type Units = BTreeMap<String, Unit>;

// `systemctl show` prints one block for each unit, a blank line between.
pub fn units(text: &str) -> Units {
    text.split("\n\n")
        .filter_map(|block| {
            let fields: BTreeMap<_, _> = block.lines().filter_map(|l| l.split_once('=')).collect();
            let state = fields.get("ActiveState")?;
            Some((
                fields.get("Id")?.to_string(),
                Unit {
                    active: *state == "active",
                    stopped: *state == "inactive",
                    failed: *state == "failed",
                    file: match *fields.get("UnitFileState")? {
                        "enabled" => File::Enabled,
                        "" | "disabled" => File::Disabled,
                        other => File::Other(other.into()),
                    },
                    slot: None,
                },
            ))
        })
        .collect()
}

/// The services of this host that have a login of their own.
pub fn apart(host: &Host) -> Vec<&'static str> {
    let apart = APART.iter().copied();
    apart
        .filter(|app| !matches!(host.apart(app), Ok(None)))
        .collect()
}

/// The state of each application on this host. One is missing if its manager does
/// not answer.
pub fn read(host: &Host, apps: &[&str]) -> Units {
    let apart = apart(host);
    let (system, user): (Vec<&str>, Vec<_>) = apps.iter().partition(|app| apart.contains(*app));
    let mut all = if user.is_empty() {
        Units::new()
    } else {
        read_user(host, &user)
    };
    if !system.is_empty() {
        let services = system.iter().map(|app| service(app));
        let system = Cmd::new("/usr/bin/systemctl");
        all.extend(show(&host.system(), system, services));
    }
    all
}

fn read_user(host: &Host, apps: &[&str]) -> Units {
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    let cmd = Cmd::new("/usr/bin/systemctl")
        .env("HOME", host.home.display().to_string())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .arg("--user");
    let labels: Vec<_> = apps
        .iter()
        .map(|app| (crate::pair::label(&host.home, app), service(app)))
        .collect();
    let mut units = show(
        &host.system(),
        cmd,
        labels.iter().map(|(label, _)| label.clone()),
    );
    // Each is known by its component, whatever service it runs in.
    for (label, name) in labels.into_iter().filter(|(label, name)| label != name) {
        if let Some(unit) = units.remove(&label) {
            let slot = Some(label);
            units.insert(name, Unit { slot, ..unit });
        }
    }
    units
}

/// Those of `apps`, which have a login of their own, that run or that a boot starts. The
/// user manager of the hub's login knows nothing of them.
pub fn busy_apart(sys: &dyn System, apps: &[&str]) -> Result<Vec<String>> {
    if apps.is_empty() {
        return Ok(vec![]);
    }
    let services = apps.iter().map(|app| service(app));
    let found = show(sys, Cmd::new("/usr/bin/systemctl"), services);
    let mut busy = vec![];
    for app in apps {
        let service = service(app);
        let unit = found.get(&service);
        let unit = unit.with_context(|| format!("the host's manager does not state {service}"))?;
        if unit.file != File::Disabled || !(unit.stopped || unit.failed) {
            busy.push(format!("{app} (the host's own {service})"));
        }
    }
    Ok(busy)
}

/// [`busy_apart`] of all that have a login of their own beside the hub in `home`.
pub fn busy_beside(
    sys: &dyn System,
    root: &crate::refusal::Root,
    home: &std::path::Path,
) -> Result<Vec<String>> {
    let mut apart = vec![];
    for app in APART {
        if crate::hub::apart(root, home, app)?.is_some() {
            apart.push(*app);
        }
    }
    busy_apart(sys, &apart)
}

fn show(sys: &dyn System, cmd: Cmd, services: impl Iterator<Item = String>) -> Units {
    let cmd = cmd
        .args(["--no-pager", "--no-ask-password"])
        .args(["show", "--all", "-p", "Id,ActiveState,UnitFileState"])
        .args(services)
        .bounded_output(1 << 16);
    sys.run(&cmd)
        .ok()
        .filter(|o| o.ok() && !o.stdout_invalid)
        .map(|o| units(&o.stdout))
        .unwrap_or_default()
}

/// Whether `app` is known to be stopped. Nothing known is no.
pub fn stopped(units: &Units, app: &str) -> bool {
    units.get(&service(app)).is_some_and(|u| u.stopped)
}

/// Whether `app` is known to be stopped, and nothing starts it by itself.
pub fn off(units: &Units, app: &str) -> bool {
    stopped(units, app) && units[&service(app)].file == File::Disabled
}

/// Reads the state of an application again at each question. Once a read was
/// unsure, every later answer of this run is, for the service may have
/// restarted between two that agree.
pub fn watch<'a>(
    before: &'a Units,
    read: impl Fn(&str) -> Units + 'a,
) -> impl Fn(&str) -> Local + 'a {
    let unsure = RefCell::new(BTreeSet::new());
    move |app| {
        if unsure.borrow().contains(app) {
            return Local::Unsure;
        }
        let state = local(app, before, &read(app));
        if state == Local::Unsure {
            unsure.borrow_mut().insert(app.to_owned());
        }
        state
    }
}

// The state of `app`, where the read that made its row and one just now agree.
fn local(app: &str, before: &Units, now: &Units) -> Local {
    let name = service(app);
    match (before.get(&name), now.get(&name)) {
        (Some(a), Some(b)) if a.file != b.file || a.slot != b.slot => Local::Unsure,
        (Some(a), Some(b)) if a.active && b.active => Local::Running,
        (Some(a), Some(b)) if a.stopped && b.stopped => Local::Stopped,
        (Some(a), Some(b)) if a.failed && b.failed => Local::Failed,
        _ => Local::Unsure,
    }
}

/// The applications, and what is in `apart` without being one of them.
pub fn known<'a>(apart: &[&'a str]) -> Vec<&'a str> {
    let further = apart.iter().filter(|app| !APPLICATIONS.contains(app));
    APPLICATIONS.iter().chain(further).copied().collect()
}

/// One row for each application of the hub host, with the operator's next step.
/// Those in `apart` belong to the host's own manager.
pub fn rows(s: &Settings, found: &Units, apart: &[&str]) -> Vec<Check> {
    known(apart)
        .iter()
        .map(|app| {
            let stated = s.includes.get(*app).map_or(&[][..], Vec::as_slice);
            if apart.contains(app) {
                return own_login(app, found.get(&service(app)));
            }
            component(
                app,
                s.program.contains_key(*app),
                found.get(&service(app)),
                &lacking(app, stated),
            )
        })
        .collect()
}

fn own_login(app: &str, unit: Option<&Unit>) -> Check {
    let name = format!("{app} service");
    let service = service(app);
    match unit {
        None => Check::fail(
            name,
            "state unknown, the host's manager did not answer",
            format!("systemctl status {service}"),
        ),
        Some(unit) if unit.active && unit.file == File::Enabled => {
            Check::ok(name, "running under its own login")
        }
        Some(unit) => Check::fail(
            name,
            if unit.active {
                "running, but a restart of the host leaves it stopped"
            } else {
                "not running"
            },
            format!("as root: install {app} FILE again, or journalctl -u {service}"),
        ),
    }
}

fn component(app: &str, staged: bool, unit: Option<&Unit>, lacking: &[Need]) -> Check {
    let name = format!("{app} service");
    let service = unit.and_then(|u| u.slot.clone());
    let service = service.unwrap_or_else(|| self::service(app));
    let pair = crate::pair::shown(&service, app);
    let Some(unit) = unit else {
        return Check::fail(
            name,
            "state unknown, the user manager did not answer",
            "check the service user's manager",
        );
    };
    if let File::Other(state) = &unit.file {
        return Check::fail(
            name,
            format!("its unit file is {state}, not enabled or disabled"),
            format!("inspect it: systemctl --user status {service}"),
        );
    }
    let enabled = unit.file == File::Enabled;
    let stop = format!("systemctl --user disable --now {service}");
    if !staged {
        return if unit.stopped && !enabled {
            Check::ok(name, "stopped, no program staged")
        } else {
            Check::fail(name, "started or enabled without a staged program", stop)
        };
    }
    if let Some((change, why)) = lacking.first() {
        let detail = format!("its build is not stated to hold {change}: {why}");
        return if unit.stopped && !enabled {
            Check::warn(
                name,
                format!("stopped, {detail}"),
                format!("stage it again with includes = [\"{change}\"] if its build has it"),
            )
        } else {
            Check::fail(name, format!("started or enabled, but {detail}"), stop)
        };
    }
    match (unit.active, enabled) {
        (true, true) => Check::ok(
            name,
            pair.map_or("running".into(), |pair| format!("running, {pair}")),
        ),
        (true, false) => Check::warn(
            name,
            "running, but a restart of the host leaves it stopped",
            format!("systemctl --user enable {service}"),
        ),
        (false, false) if unit.stopped && pair.is_some() => Check::warn(
            name,
            "its pair is down",
            format!("install pair {}", crate::pair::unit_of(app)),
        ),
        (false, false) if unit.stopped => Check::warn(
            name,
            "staged and stopped",
            format!("when its turn comes: systemctl --user enable --now {service}"),
        ),
        _ => Check::fail(
            name,
            "started or enabled, but not running",
            format!("read .local/state/hgl-v3/logs/{app}.log"),
        ),
    }
}

/// What the hub's own records say about the first start of the tester and the
/// lander. A lander that runs answers for its evidence itself.
pub async fn records(
    js: &Context,
    s: &Settings,
    local: impl Fn(&str) -> Local,
) -> Result<Vec<Check>> {
    let mut checks = vec![];
    for (unit, ..) in NEEDS {
        let written = written(js, unit).await?;
        if written && !admitted(s, unit) {
            checks.push(Check::fail(
                format!("{unit} first start"),
                format!("the hub holds state of a {unit} that was never admitted here"),
                "do not start it, ask the architect (hgl-ai#2426)",
            ));
        } else if unit != "lander" {
            if !written {
                checks.push(Check::ok(
                    format!("{unit} first start"),
                    format!("no {unit} has stored state on this hub"),
                ));
            }
        } else if local(unit) != Local::Running {
            checks.push(if written {
                Check::warn(
                    "lander restart",
                    "a lander ran here before, and only it can say whether its saved evidence is complete",
                    "start it again, then lander evidence must be ok",
                )
            } else {
                let stream = js.get_stream(EVENTS).await?;
                let info = stream.cached_info();
                lander(&info.state, info.config.max_age.as_secs())?
            });
        }
    }
    Ok(checks)
}

// The lander reads EVT from place 1. The stream's own age limit says for how
// long that place stays.
fn lander(events: &Stream, max_age: u64) -> Result<Check> {
    let name = "lander first start";
    if events.last_sequence == 0 {
        return Ok(Check::ok(name, "EVT has no event yet, no date to meet"));
    }
    if events.messages == 0 || events.first_sequence != 1 {
        return Ok(Check::fail(
            name,
            "EVT no longer has place 1 and no lander has read it, so nothing may land",
            "ask the architect (hgl-ai#2410), set no place by hand",
        ));
    }
    if max_age == 0 {
        return Ok(Check::ok(name, "EVT has place 1 and keeps it"));
    }
    let end = events.first_timestamp.unix_timestamp() + i64::try_from(max_age)?;
    let end = Time::from_timestamp(end, 0).context("unreadable event time")?;
    Ok(Check::warn(
        name,
        format!("EVT loses place 1 at {}", utc_stamp(end)),
        "start the lander before then, or nothing may land",
    ))
}

/// A running lander has to report whether its evidence is complete.
pub fn evidence(unit: &str, checks: &mut Vec<Check>) {
    if unit == "lander" && !checks.iter().any(|c| c.name == "lander evidence") {
        checks.push(Check::fail(
            "lander evidence",
            "not reported, so nothing may land",
            "run a lander that reports it (hgl-ai#2410)",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Level;

    const ON: Unit = Unit {
        active: true,
        stopped: false,
        failed: false,
        file: File::Enabled,
        slot: None,
    };
    const OFF: Unit = Unit {
        active: false,
        stopped: true,
        failed: false,
        file: File::Disabled,
        slot: None,
    };

    #[test]
    fn every_application_has_an_explicit_state() {
        let mut s = Settings::default();
        s.program.insert("rules".into(), "sha".into());
        let show = APPLICATIONS
            .iter()
            .map(|app| {
                format!("Id=hgl-v3-{app}.service\nActiveState=inactive\nUnitFileState=disabled\n")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let all = rows(&s, &units(&show), &[]);
        assert_eq!(all.len(), APPLICATIONS.len());
        for (app, row) in APPLICATIONS.iter().zip(&all) {
            assert_eq!(row.name, format!("{app} service"));
            let (level, detail) = match *app {
                "rules" => (Level::Warn, "staged and stopped"),
                _ => (Level::Ok, "stopped, no program staged"),
            };
            assert_eq!((row.level, row.detail.as_str()), (level, detail), "{app}");
        }
        // A manager that does not answer says nothing about any of them.
        assert!(
            rows(&s, &units(""), &[])
                .iter()
                .all(|c| c.level == Level::Fail)
        );
        // A unit file that was never written has no file state.
        let absent = "Id=a.service\nActiveState=inactive\nUnitFileState=";
        assert_eq!(units(absent)["a.service"], OFF);
    }

    #[test]
    fn one_with_a_login_of_its_own_is_busy_by_the_hosts_manager() {
        use crate::sys::Output;
        struct Host(String);
        impl System for Host {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                let line = cmd.line();
                assert!(!line.contains("--user"), "{line}");
                assert!(line.ends_with("hgl-v3-console.service"), "{line}");
                Ok(Output::success(self.0.clone()))
            }
        }
        let ask = |active: &str, file: &str| {
            let said =
                format!("Id=hgl-v3-console.service\nActiveState={active}\nUnitFileState={file}\n");
            busy_apart(&Host(said), &["console"]).unwrap()
        };
        let named = ["console (the host's own hgl-v3-console.service)"];
        for (active, file) in [
            ("active", "enabled"),
            ("inactive", "enabled"),
            ("activating", "disabled"),
        ] {
            assert_eq!(ask(active, file), named, "{active} {file}");
        }
        for (active, file) in [
            ("inactive", "disabled"),
            ("failed", "disabled"),
            ("inactive", ""),
        ] {
            assert!(ask(active, file).is_empty(), "{active} {file}");
        }
        // No answer is not "stopped", and nobody is asked for nothing.
        assert!(busy_apart(&Host(String::new()), &["console"]).is_err());
        assert!(busy_apart(&Host(String::new()), &[]).unwrap().is_empty());
    }

    #[test]
    fn one_with_a_login_of_its_own_must_run_and_is_asked_of_the_host() {
        let row = |unit: Option<&Unit>| {
            let found = unit.map(|u| (service("console"), u.clone()));
            let all = rows(
                &Settings::default(),
                &found.into_iter().collect(),
                &["console"],
            );
            all.into_iter().find(|c| c.name == "console service")
        };
        let ok = row(Some(&ON)).unwrap();
        assert_eq!((ok.level, ok.detail.as_str()), {
            (Level::Ok, "running under its own login")
        });
        let forgotten = Unit {
            file: File::Disabled,
            ..ON
        };
        for bad in [None, Some(&OFF), Some(&forgotten)] {
            assert_eq!(row(bad).unwrap().level, Level::Fail);
        }
    }

    #[test]
    fn started_is_told_from_stopped_and_from_failed() {
        let level = |staged, unit: Unit| component("rules", staged, Some(&unit), &[]).level;
        assert_eq!(level(true, ON), Level::Ok);
        assert_eq!(level(true, OFF), Level::Warn);
        let by_hand = Unit {
            file: File::Disabled,
            ..ON
        };
        assert_eq!(level(true, by_hand.clone()), Level::Warn);
        assert_eq!(level(false, by_hand), Level::Fail);
        for state in ["failed", "activating"] {
            for file in ["enabled", "disabled"] {
                let text = format!("Id=x\nActiveState={state}\nUnitFileState={file}");
                let unit = &units(&text)["x"];
                assert_eq!(level(true, unit.clone()), Level::Fail, "{state} {file}");
                assert_eq!(level(false, unit.clone()), Level::Fail);
            }
        }
        let enabled = Unit {
            file: File::Enabled,
            ..OFF
        };
        assert_eq!(level(true, enabled.clone()), Level::Fail);
        assert_eq!(level(false, enabled), Level::Fail);
        for file in ["enabled-runtime", "masked", "linked"] {
            for state in ["active", "inactive"] {
                let text = format!("Id=x\nActiveState={state}\nUnitFileState={file}");
                for staged in [true, false] {
                    let row = component("rules", staged, units(&text).get("x"), &[]);
                    assert!(row.level == Level::Fail && row.detail.contains(file));
                }
            }
        }
    }

    // The row and the health ask must rest on one state.
    #[test]
    fn a_state_that_changed_or_is_unknown_is_neither_running_nor_stopped() {
        let at = |state: &str| {
            units(&format!(
                "Id=hgl-v3-rules.service\nActiveState={state}\nUnitFileState=enabled"
            ))
        };
        let [on, off, failed] = ["active", "inactive", "failed"].map(at);
        let local = |a, b| super::local("rules", a, b);
        assert_eq!(local(&on, &on), Local::Running);
        assert_eq!(local(&off, &off), Local::Stopped);
        assert_eq!(local(&failed, &failed), Local::Failed);
        let none = Units::new();
        // Enabled or disabled since, with the same ActiveState.
        let disabled = |units: &Units| {
            let mut units = units.clone();
            units.values_mut().for_each(|u| u.file = File::Disabled);
            units
        };
        let (on_disabled, off_disabled) = (disabled(&on), disabled(&off));
        assert_eq!(local(&off_disabled, &off_disabled), Local::Stopped);
        for (a, b) in [
            (&off_disabled, &off),
            (&off, &off_disabled),
            (&on, &on_disabled),
            (&on, &off),
            (&off, &on),
            (&on, &failed),
            (&failed, &off),
            (&on, &none),
            (&none, &none),
        ] {
            assert_eq!(local(a, b), Local::Unsure);
        }
    }

    #[test]
    fn tester_and_lander_wait_for_the_stated_change() {
        for (unit, change) in [
            ("tester", "hgl-ai#3193"),
            ("lander", "hgl-ai#2410/evt-made"),
        ] {
            let mut s = Settings::default();
            for stated in [vec![], vec!["hgl-ai#3251".into(), "hgl-ai#3270".into()]] {
                let e = admit(&mut s, unit, &stated).unwrap_err().to_string();
                assert!(e.contains(change), "{e}");
                assert!(s.includes.is_empty());
            }
            // Staged by an installer that did not ask yet.
            s.program.insert(unit.into(), "sha".into());
            let row = |s: &Settings, state| {
                let found = [(service(unit), state)].into();
                let all = rows(s, &found, &[]);
                let name = format!("{unit} service");
                all.into_iter().find(|c| c.name == name).unwrap()
            };
            let held = row(&s, OFF);
            assert!(held.level == Level::Warn && held.detail.contains(change));
            let early = row(&s, ON);
            assert!(early.level == Level::Fail && early.detail.contains(change));
            let stated = [change.to_owned()];
            let first = |s: &Settings, stated| first_time(s, [(unit, stated)].into_iter());
            assert_eq!(first(&s, &stated[..]), [unit]);
            assert!(first(&s, &[]).is_empty());
            admit(&mut s, unit, &stated).unwrap();
            assert!(first(&s, &stated[..]).is_empty());
            assert_eq!(row(&s, ON).level, Level::Ok);
            assert_eq!(row(&s, OFF).detail, "staged and stopped");
        }
        let mut s = Settings::default();
        admit(&mut s, "rules", &[]).unwrap();
        assert!(!toml::to_string(&s).unwrap().contains("includes"));
    }

    #[test]
    fn a_running_lander_reports_its_evidence() {
        let mut checks = vec![Check::ok("lander", "version 1")];
        evidence("rules", &mut checks);
        assert_eq!(checks.len(), 1);
        evidence("lander", &mut checks);
        assert_eq!(checks[1].level, Level::Fail);
        checks[1] = Check::ok("lander evidence", "read through EVT 3, the newest place");
        evidence("lander", &mut checks);
        assert_eq!(checks.len(), 2);
    }
}
