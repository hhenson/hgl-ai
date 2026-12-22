//! Each component on the hub host: staged or not, running or stopped, and
//! what must hold before its first start there (hgl-ai#2426). The operator
//! starts every service. Nothing here starts, stops or writes.
use crate::{
    client::{Host, Settings},
    hub::APPLICATIONS,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Result, ensure};
use async_nats::jetstream::{Context, stream::State as Stream};
use hgl_ai_kit::{
    Check, Time,
    clock::utc_stamp,
    hub::{EVENTS, nats},
};
use std::collections::BTreeMap;

/// A change that a component's build holds before it first starts on a live
/// hub: unit, change, what it is for. The program cannot be asked, so the
/// reviewed profile states it in `includes`.
const NEEDS: [(&str, &str, &str); 2] = [
    (
        "tester",
        "hgl-ai#3193",
        "it reads no state of an older tester",
    ),
    (
        "lander",
        "hgl-ai#3270",
        "its saved evidence records when EVT was made",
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

/// Refuse to stage a program whose profile does not state what it needs, and
/// record what it states. The service cannot start without a staged program.
pub fn admit(settings: &mut Settings, unit: &str, stated: &[String]) -> Result<()> {
    if let Some((change, why)) = lacking(unit, stated).first() {
        anyhow::bail!(
            "{unit} needs a build with {change} ({why}), then includes = [\"{change}\"] in its program table"
        );
    }
    if !stated.is_empty() {
        settings.includes.insert(unit.into(), stated.to_vec());
    }
    Ok(())
}

fn service(app: &str) -> String {
    format!("hgl-v3-{app}.service")
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Unit {
    active: bool,
    stopped: bool,
    enabled: bool,
}

// `systemctl show` prints one block for each unit, a blank line between.
fn units(text: &str) -> BTreeMap<String, Unit> {
    text.split("\n\n")
        .filter_map(|block| {
            let fields: BTreeMap<_, _> = block.lines().filter_map(|l| l.split_once('=')).collect();
            let state = fields.get("ActiveState")?;
            Some((
                fields.get("Id")?.to_string(),
                Unit {
                    active: *state == "active",
                    stopped: *state == "inactive",
                    enabled: !matches!(*fields.get("UnitFileState")?, "" | "disabled"),
                },
            ))
        })
        .collect()
}

pub fn manager(host: &Host) -> Cmd {
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    Cmd::new("/usr/bin/systemctl")
        .env("HOME", host.home.display().to_string())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .args(["--user", "--no-pager", "--no-ask-password"])
}

/// One row for each application of the hub host, with the operator's next step.
pub fn components(host: &Host, s: &Settings) -> Vec<Check> {
    let out = RealSystem.run(
        &manager(host)
            .args(["show", "--all", "-p", "Id,ActiveState,UnitFileState"])
            .args(APPLICATIONS.iter().map(|app| service(app)))
            .bounded_output(1 << 16),
    );
    let found = out
        .ok()
        .filter(|o| o.ok() && !o.stdout_invalid)
        .map(|o| units(&o.stdout))
        .unwrap_or_default();
    rows(s, &found)
}

fn rows(s: &Settings, found: &BTreeMap<String, Unit>) -> Vec<Check> {
    APPLICATIONS
        .iter()
        .map(|app| {
            let name = service(app);
            let stated = s.includes.get(*app).map_or(&[][..], Vec::as_slice);
            component(
                app,
                s.program.contains_key(*app),
                found.get(&name).copied(),
                &lacking(app, stated),
            )
        })
        .collect()
}

fn component(app: &str, staged: bool, unit: Option<Unit>, lacking: &[Need]) -> Check {
    let name = format!("{app} service");
    let service = service(app);
    let Some(unit) = unit else {
        return Check::fail(
            name,
            "state unknown, the user manager did not answer",
            "check the service user's manager",
        );
    };
    let stop = format!("systemctl --user disable --now {service}");
    if !staged {
        return if unit.stopped && !unit.enabled {
            Check::ok(name, "stopped, no program staged")
        } else {
            Check::fail(name, "started or enabled without a staged program", stop)
        };
    }
    if let Some((change, why)) = lacking.first() {
        let detail = format!("first start waits for {change}: {why}");
        return if unit.stopped && !unit.enabled {
            Check::warn(
                name,
                format!("stopped, {detail}"),
                format!("stage it again with includes = [\"{change}\"] if its build has it"),
            )
        } else {
            Check::fail(name, format!("started or enabled, but {detail}"), stop)
        };
    }
    match (unit.active, unit.enabled) {
        (true, true) => Check::ok(name, "running"),
        (true, false) => Check::warn(
            name,
            "running, but a restart of the host leaves it stopped",
            format!("systemctl --user enable {service}"),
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
    active: impl Fn(&str) -> bool,
) -> Result<Vec<Check>> {
    let mut checks = vec![];
    let bucket = js
        .get_stream(format!("KV_{}", nats::bucket("tester")))
        .await?;
    let written = bucket.cached_info().state.last_sequence;
    checks.extend(tester(written, s.program.contains_key("tester")));
    if !active("lander") {
        let stream = js.get_stream(EVENTS).await?;
        let info = stream.cached_info();
        checks.push(lander(&info.state, info.config.max_age.as_secs())?);
    }
    Ok(checks)
}

fn tester(written: u64, staged: bool) -> Option<Check> {
    let name = "tester first start";
    if written == 0 {
        Some(Check::ok(name, "no tester has stored state on this hub"))
    } else if !staged {
        Some(Check::fail(
            name,
            "this hub holds state of a tester that was never staged here",
            "do not start a tester, ask the architect (hgl-ai#3193)",
        ))
    } else {
        None
    }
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
            "EVT no longer has place 1 and no lander runs, so nothing may land",
            "ask the architect (hgl-ai#2410), set no place by hand",
        ));
    }
    if max_age == 0 {
        return Ok(Check::ok(name, "EVT has place 1 and keeps it"));
    }
    let end = events.first_timestamp.unix_timestamp() + i64::try_from(max_age)?;
    let end = Time::from_timestamp(end, 0);
    ensure!(end.is_some(), "unreadable event time");
    Ok(Check::warn(
        name,
        format!("EVT loses place 1 at {}", utc_stamp(end.unwrap())),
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
        enabled: true,
    };
    const OFF: Unit = Unit {
        active: false,
        stopped: true,
        enabled: false,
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
        let all = rows(&s, &units(&show));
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
        assert!(rows(&s, &units("")).iter().all(|c| c.level == Level::Fail));
        // A unit file that was never written has no file state.
        let absent = "Id=a.service\nActiveState=inactive\nUnitFileState=";
        assert_eq!(units(absent)["a.service"], OFF);
    }

    #[test]
    fn started_is_told_from_stopped_and_from_failed() {
        let level = |staged, unit| component("rules", staged, Some(unit), &[]).level;
        assert_eq!(level(true, ON), Level::Ok);
        assert_eq!(level(true, OFF), Level::Warn);
        let by_hand = Unit {
            enabled: false,
            ..ON
        };
        assert_eq!(level(true, by_hand), Level::Warn);
        assert_eq!(level(false, by_hand), Level::Fail);
        for state in ["failed", "activating"] {
            for file in ["enabled", "disabled"] {
                let text = format!("Id=x\nActiveState={state}\nUnitFileState={file}");
                assert_eq!(
                    level(true, units(&text)["x"]),
                    Level::Fail,
                    "{state} {file}"
                );
                assert_eq!(level(false, units(&text)["x"]), Level::Fail);
            }
        }
        let enabled = Unit {
            enabled: true,
            ..OFF
        };
        assert_eq!(level(true, enabled), Level::Fail);
        assert_eq!(level(false, enabled), Level::Fail);
    }

    #[test]
    fn tester_and_lander_wait_for_the_stated_change() {
        for (unit, change) in [("tester", "hgl-ai#3193"), ("lander", "hgl-ai#3270")] {
            let mut s = Settings::default();
            for stated in [vec![], vec!["hgl-ai#1".to_owned()]] {
                let e = admit(&mut s, unit, &stated).unwrap_err().to_string();
                assert!(e.contains(change), "{e}");
                assert!(s.includes.is_empty());
            }
            // Staged by an installer that did not ask yet.
            s.program.insert(unit.into(), "sha".into());
            let row = |s: &Settings, state| {
                let found = [(service(unit), state)].into();
                let all = rows(s, &found);
                let name = format!("{unit} service");
                all.into_iter().find(|c| c.name == name).unwrap()
            };
            let held = row(&s, OFF);
            assert!(held.level == Level::Warn && held.detail.contains(change));
            let early = row(&s, ON);
            assert!(early.level == Level::Fail && early.detail.contains(change));
            admit(&mut s, unit, &[change.to_owned()]).unwrap();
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
