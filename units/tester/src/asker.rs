//! Who asked for a run: one seat and the envelope id of its ask. The plan
//! frozen in `asked` decides. A summary's target can only repeat it.
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{Envelope, hub::Seat};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Asker {
    pub seat: Seat,
    pub ask: String,
}

pub fn from_bridge(sender: &str) -> bool {
    sender == "bridge" || sender.starts_with("bridge.")
}

/// `notify` names a control seat. `notify_parts` holds a worker or topic.
pub fn target(v: &Value) -> Result<Option<Seat>> {
    let given = |k: &str| v.get(k).filter(|v| !v.is_null());
    let seat = match (given("notify"), given("notify_parts")) {
        (None, None) => return Ok(None),
        (Some(Value::String(name)), None) => Seat::Control { name: name.clone() },
        (None, Some(parts)) => {
            let seat = serde_json::from_value(parts.clone()).context("invalid asking seat")?;
            ensure!(
                !matches!(seat, Seat::Control { .. }),
                "a control seat is asked by name"
            );
            seat
        }
        _ => bail!("ambiguous asking seat"),
    };
    seat.check().map_err(anyhow::Error::msg)?;
    Ok(Some(seat))
}

/// The seat that the bridge stamped on a request, by the whole envelope as it
/// was taken. A request of an operator or another unit has none.
fn stamped(request: &Value, kind: &str) -> Result<Option<Asker>> {
    let env: Envelope =
        serde_json::from_value(request["env"].clone()).context("invalid original request")?;
    env.check().map_err(anyhow::Error::msg)?;
    ensure!(env.kind == kind, "original request is no {kind}");
    let stated = target(&request["body"])?;
    if !from_bridge(&env.sender) {
        ensure!(
            stated.is_none() && env.from_seat().is_none(),
            "unexpected destination"
        );
        return Ok(None);
    }
    let about = env.about.as_ref();
    ensure!(
        env.role.is_some() && about.is_some_and(|a| a.issue.is_some() && a.repo.is_some()),
        "incomplete asker"
    );
    let seat = env.from_seat().context("missing seat")?;
    // Only a control seat may repeat its stamped name.
    ensure!(
        stated.is_none_or(|s| s == seat && matches!(s, Seat::Control { .. })),
        "destination is not the asking seat"
    );
    Ok(Some(Asker { seat, ask: env.id }))
}

fn requested(request: &Value) -> Result<Option<Asker>> {
    let asker = stamped(request, "req.tester.run")?;
    ensure!(
        asker.is_none() || request["body"]["kind"] == "custom",
        "no seat asks for this run"
    );
    Ok(asker)
}

/// A record restates its scope. What was asked decides it, so a record that
/// says something else names no run that its asker knows.
fn check_scope(r: &Value) -> Result<()> {
    if crate::plan::fixed::is(r) {
        return crate::plan::fixed::check_run(r);
    }
    let asked = &r["asked"];
    let (request, event) = (asked.get("request"), asked.get("event"));
    let (plan, kind) = match (request, event) {
        (Some(_), Some(_)) => bail!("run has both a request and an event"),
        (None, None) => return Ok(()),
        (Some(request), None) => (&request["body"], request["body"]["kind"].clone()),
        (None, Some(event)) => {
            let purpose = event["purpose"].as_str().context("missing purpose")?;
            let source = match purpose {
                "nightly" => "evt.scheduler.tick",
                _ => "evt.builder.built",
            };
            ensure!(event["kind"] == source, "no {source} started this run");
            let named = crate::plan::named_tests(purpose);
            (event, if named { "custom" } else { "release" }.into())
        }
    };
    ensure!(r["kind"] == kind, "run is of another kind than asked");
    let same = |k: &str, absent: Value| {
        let or = |v: &Value| {
            if v.is_null() {
                absent.clone()
            } else {
                v.clone()
            }
        };
        ensure!(or(&r[k]) == or(&plan[k]), "{k} is not the one asked for");
        Ok(())
    };
    same("set", Value::Null)?;
    same("worktree_trigger", "full".into())?;
    // An older tester kept neither the count, the build nor the repository
    // that a rehearsal's request stated. None is run, and no seat asks for one.
    if kind == "rehearsal" {
        return Ok(());
    }
    same("build", Value::Null)?;
    ensure!(
        crate::plan::times(&r["times"])? == crate::plan::times(&plan["times"])?,
        "times is not the one asked for"
    );
    // A request can leave these to its build. A record can leave out `for`.
    for k in ["purpose", "unit", "repo"] {
        if !plan[k].is_null() {
            same(k, Value::Null)?;
        }
    }
    if !r["for"].is_null() && event.is_some() {
        same("for", Value::Null)?;
    }
    Ok(())
}

fn planned(event: &Value) -> Result<Option<Asker>> {
    let seat = target(event)?;
    let ask = event["ask"].as_str();
    if event["purpose"]
        .as_str()
        .is_some_and(crate::plan::needs_asker)
    {
        return Ok(Some(Asker {
            seat: seat.context("missing asking seat")?,
            ask: ask.context("missing original ask")?.into(),
        }));
    }
    ensure!(seat.is_none() && ask.is_none(), "no seat asks for this run");
    Ok(None)
}

#[cfg(test)]
thread_local! {
    pub(crate) static DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The asker of a run record, in either version's form. An error is a record
/// that contradicts itself: nothing is sent, repeated or reused from it.
pub fn of(r: &Value) -> Result<Option<Asker>> {
    #[cfg(test)]
    DERIVATIONS.with(|count| count.set(count.get() + 1));
    check_scope(r)?;
    let asked = &r["asked"];
    let asker = match asked.get("request") {
        Some(request) => {
            let asker = requested(request)?;
            if asker.is_some() {
                let task = &request["env"]["about"];
                let about = &r["about"];
                ensure!(
                    r["repo"] == task["repo"]
                        && (about.is_null()
                            || (about["repo"] == task["repo"] && about["issue"] == task["issue"])),
                    "run is for another task"
                );
            }
            asker
        }
        None => planned(&asked["event"])?,
    };
    let stated = target(r)?;
    ensure!(
        stated.is_none() || stated.as_ref() == asker.as_ref().map(|a| &a.seat),
        "destination is not the asking seat"
    );
    if let (Some(a), Some(ask)) = (&asker, r["about"]["ask"].as_str()) {
        ensure!(a.ask == ask, "correlation is not the original ask");
    }
    Ok(asker)
}

/// A build event restates its request. Check it against the builder's record:
/// a run for a role needs that role's own request, with the bridge's stamp,
/// for the same task and tests, as often and on the same artifact.
pub fn check_build(r: &Value, b: &Value) -> Result<()> {
    if crate::plan::fixed::is(r) {
        of(r)?;
        return crate::plan::fixed::check_build(r, b);
    }
    if r["asked"]["event"]["kind"] != "evt.builder.built" {
        return Ok(());
    }
    check_build_with_asker(r, b, of(r)?.as_ref())
}

pub fn check_build_with_asker(r: &Value, b: &Value, asker: Option<&Asker>) -> Result<()> {
    let event = &r["asked"]["event"];
    if event["kind"] != "evt.builder.built" {
        return Ok(());
    }
    ensure!(
        b["purpose"] == event["purpose"],
        "build has another purpose"
    );
    // The result names the event's commits, and the pack is of the record's.
    ensure!(b["base_sha"] == r["base_sha"], "build is on another base");
    // The event is a copy of the record, so both name the tree or neither does.
    ensure!(b["tree"] == r["tree"], "build is of another tree");
    crate::plan::same_plan(r, b)?;
    let Some(asker) = asker else {
        return Ok(());
    };
    let request = b["asked"]
        .get("request")
        .context("no role asked for this build")?;
    let asked = stamped(request, "req.builder.run")?.context("no role asked for this build")?;
    ensure!(
        request["body"]["purpose"] == event["purpose"],
        "build was asked for another purpose"
    );
    ensure!(
        request["body"]["unit"] == r["unit"],
        "build was asked for another unit"
    );
    ensure!(
        &asked == asker && target(b)?.is_none_or(|seat| seat == asker.seat),
        "build answers another ask"
    );
    // The run's output goes with its task, and a closed task ends the run. An
    // event for a role always names one. A saved record can leave out `about`.
    let task = &request["env"]["about"];
    let about = &r["about"];
    let body = &request["body"];
    ensure!(
        r["repo"] == task["repo"]
            && [about, body]
                .iter()
                .all(|v| v.is_null() || ["repo", "issue"].iter().all(|k| v[k] == task[k])),
        "build is for another task"
    );
    // Only a custom build can be of a probe on top of the task's head.
    let head = &body["head"];
    ensure!(
        head.is_string()
            && [&b["head"], &r["head"]].iter().all(|h| *h == head)
            && (body["purpose"] == "custom" || task["head"].is_null() || task["head"] == *head),
        "build is of another commit"
    );
    // The event carries the task as its request named it, with the task's head.
    let stamped = [&task["head"], head].into_iter().find(|h| !h.is_null());
    ensure!(
        about["head"].is_null() || Some(&about["head"]) == stamped,
        "build is for another commit of its task"
    );
    // A run of anything else would answer an ask that it did not carry out.
    let times = crate::plan::times(&event["times"])?;
    for own in [b, body] {
        ensure!(
            event["steps"] == own["test"]["steps"]
                && times == crate::plan::times(&own["test"]["times"])?
                && r["for"] == own["for"],
            "build was asked for other tests"
        );
    }
    Ok(())
}

/// The `bad` examples of `doc.tester.run.v2` that are wrong in who asked. Others
/// there can be wrong in something that `of` does not check.
#[cfg(test)]
pub(crate) const WRONG_ASKER: [&str; 10] = [
    "custom-without-target.json",
    "event-control-in-parts.json",
    "event-incomplete-worker.json",
    "event-two-targets.json",
    "gate-event-with-target.json",
    "gate-summary-with-target.json",
    "iterate-without-target.json",
    "ready-without-ask.json",
    "ready-without-target.json",
    "summary-two-targets.json",
];

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::testing::player::{Example, Player};
    use serde_json::json;

    #[test]
    fn each_record_names_the_seat_that_its_contract_does() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        for v in ["doc.tester.run.v1", "doc.tester.run.v2"] {
            let (good, bad) = p.contracts.examples(v).unwrap();
            assert!(!good.is_empty());
            for e in good {
                let asker = of(&e.value).unwrap_or_else(|err| panic!("{:?}: {err}", e.file));
                let asked = &e.value["asked"];
                let ask = asked["event"]["ask"].as_str();
                match asker {
                    Some(a) => assert_eq!(
                        Some(a.ask.as_str()),
                        ask.or_else(|| asked["request"]["env"]["id"].as_str())
                    ),
                    None => assert!(ask.is_none(), "{:?}", e.file),
                }
            }
            // v1 accepts three of these.
            if v == "doc.tester.run.v2" {
                for file in WRONG_ASKER {
                    let e = bad.iter().find(|e| e.file.ends_with(file));
                    let e = e.unwrap_or_else(|| panic!("no bad example {file}"));
                    assert!(of(&e.value).is_err(), "{file}");
                }
            }
        }
    }

    #[test]
    fn a_summary_only_repeats_the_original_seat_and_ask() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let (good, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
        for (file, other) in [
            ("ready-worker.json", json!({"notify":"demo-7-impl"})),
            ("ready-control.json", json!({"notify":"seat-b"})),
            // These two seats have the same rendered name.
            (
                "custom-final-review-x.json",
                json!({"notify_parts":{"kind":"worker","role":"review","repo":"final-x","issue":7}}),
            ),
            (
                "direct-topic.json",
                json!({"notify_parts":{"kind":"topic","name":"designer","repo":"demo","issue":8}}),
            ),
        ] {
            let good = example(&good, file);
            let asker = of(&good).unwrap();
            let mut r = good.clone();
            for k in ["notify", "notify_parts"] {
                r.as_object_mut().unwrap().remove(k);
            }
            assert_eq!(of(&r).unwrap(), asker, "{file}");
            for (k, v) in other.as_object().unwrap() {
                r[k] = v.clone();
            }
            assert!(of(&r).is_err(), "{file}");
            let mut r = good;
            r["about"] = json!({"ask":"another-ask"});
            assert!(of(&r).is_err(), "{file}");
        }
    }

    fn example(good: &[Example], file: &str) -> Value {
        good.iter()
            .find(|e| e.file.ends_with(file))
            .unwrap()
            .value
            .clone()
    }

    #[test]
    fn a_record_that_contradicts_what_was_asked_has_no_asker() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let other = json!("20261220-020100-ab0001");
        let (runs, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
        let mut direct = example(&runs, "direct-topic.json");
        let asker = of(&direct).unwrap().unwrap();
        let request = direct["asked"]["request"].clone();
        direct["about"] = request["env"]["about"].clone();
        direct["about"]["ask"] = asker.ask.clone().into();
        assert_eq!(of(&direct).unwrap(), Some(asker));
        for (key, other) in [("issue", json!(8)), ("repo", json!("other"))] {
            let mut moved = direct.clone();
            moved["about"][key] = other;
            assert!(of(&moved).is_err(), "{key}");
        }
        for (file, changes) in [
            (
                "ready-worker.json",
                vec![
                    ("/build", other.clone()),
                    ("/purpose", json!("gate")),
                    ("/kind", json!("custom")),
                    ("/unit", json!("another")),
                    ("/worktree_trigger", json!("nightly")),
                    ("/times", json!(2)),
                    ("/asked/event/kind", json!("evt.scheduler.tick")),
                    ("/asked/request", request.clone()),
                ],
            ),
            (
                "direct-topic.json",
                vec![
                    ("/build", other),
                    ("/kind", json!("release")),
                    ("/asked/request/env/seat", json!("seat-a")),
                    ("/asked/request/env/role", Value::Null),
                    ("/asked/request/env/about/issue", Value::Null),
                    ("/asked/request/env/kind", json!("req.tester.again")),
                ],
            ),
        ] {
            let good = example(&runs, file);
            assert!(of(&good).unwrap().is_some());
            for (at, v) in changes {
                let mut r = good.clone();
                let (parent, key) = at.rsplit_once('/').unwrap();
                r.pointer_mut(parent).unwrap()[key] = v;
                assert!(of(&r).is_err(), "{file} {at}");
            }
        }
    }

    #[test]
    fn an_event_purpose_sets_the_test_kind_and_asker_independently() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let (built, _) = p.contracts.examples("evt.builder.built.v2").unwrap();
        let (ticks, _) = p.contracts.examples("evt.scheduler.tick.v1").unwrap();
        let gate = example(&built, "gate.json");
        for (file, purpose, kind, has_asker) in [
            ("ready-worker.json", "ready", "release", true),
            ("gate.json", "gate", "release", false),
            ("iterate-pass-named-tests.json", "iterate", "custom", true),
            ("custom-final-review-x.json", "custom", "custom", true),
            ("slot.json", "nightly", "release", false),
        ] {
            let value = if purpose == "nightly" {
                let mut tick = example(&ticks, file);
                tick["body"]["schedule"] = "nightly".into();
                tick
            } else {
                example(&built, file)
            };
            let m = crate::examples::message(&value);
            let build = if purpose == "nightly" {
                &gate["body"]
            } else {
                &m.body
            };
            let r = crate::plan::event(h.as_ref(), "test-a", "run", &m, build).unwrap();
            assert_eq!(r["purpose"], purpose);
            assert_eq!(r["kind"], kind);
            assert_eq!(
                crate::plan::selectors(&r).unwrap().is_some(),
                kind == "custom"
            );
            let asker = of(&r).unwrap();
            assert_eq!(
                asker.as_ref().map(|a| &a.seat),
                target(build).unwrap().as_ref()
            );
            assert_eq!(asker.is_some(), has_asker);
        }
    }

    #[test]
    fn a_build_answers_only_the_role_that_asked_for_it() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let (runs, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
        let (builds, _) = p.contracts.examples("doc.builder.build.v2").unwrap();
        let mut run = example(&runs, "ready-worker.json");
        let mut good = example(&builds, "ready-worker.json");
        run["about"] = good["asked"]["request"]["env"]["about"].clone();
        check_build(&run, &good).unwrap();
        let landed = example(&builds, "queued-artifact-from-landed.json");
        let seat = json!({"kind":"worker","role":"review","repo":"demo","issue":7});
        for (at, v) in [
            ("/asked", landed["asked"].clone()),
            ("/purpose", json!("iterate")),
            ("/notify_parts", seat.clone()),
            ("/notify", json!("seat-a")),
            ("/asked/request/env/sender", json!("operator")),
            ("/asked/request/env/role", Value::Null),
            ("/asked/request/env/seat_parts", Value::Null),
            ("/asked/request/env/seat_parts", seat),
            ("/asked/request/env/about/issue", json!(8)),
            ("/asked/request/env/about/repo", json!("other")),
            ("/asked/request/env/about/head", json!("c".repeat(40))),
            ("/asked/request/body/issue", json!(8)),
            ("/asked/request/body/issue", Value::Null),
            ("/asked/request/body/repo", json!("other")),
            ("/asked/request/body/head", json!("other")),
            ("/asked/request/body/head", Value::Null),
            ("/head", json!("other")),
            ("/asked/request/env/id", json!("ask-other")),
            ("/asked/request/env/kind", json!("req.tester.run")),
            ("/asked/request/body/purpose", json!("iterate")),
            ("/asked/request/body/unit", json!("another")),
            ("/asked/request/body/unit", Value::Null),
            ("/asked/request/body/notify", json!("demo-7-impl")),
        ] {
            let mut b = good.clone();
            let (parent, key) = at.rsplit_once('/').unwrap();
            b.pointer_mut(parent).unwrap()[key] = v;
            assert!(check_build(&run, &b).is_err(), "{at}");
        }
        // The event can state another scope than the record has.
        for v in [&mut run, &mut good] {
            v["tree"] = json!("d".repeat(40));
        }
        let plan = json!([{"name":"unit"}]);
        for (k, v, why) in [
            (
                "base_sha",
                json!("c".repeat(40)),
                "build is on another base",
            ),
            ("tree", json!("c".repeat(40)), "build is of another tree"),
            ("tree", Value::Null, "build is of another tree"),
            (
                "test_plan",
                plan,
                "build leaves out other steps than its event says",
            ),
        ] {
            let mut b = good.clone();
            b[k] = v;
            assert_eq!(check_build(&run, &b).unwrap_err().to_string(), why);
        }
        check_build(&run, &good).unwrap();
        let mut unnamed = run.clone();
        unnamed.as_object_mut().unwrap().remove("tree");
        let e = check_build(&unnamed, &good).unwrap_err().to_string();
        assert_eq!(e, "build is of another tree");
        // The envelope of the event names the commit that the task was at.
        let mut moved = run.clone();
        moved["about"]["head"] = "other".into();
        let e = check_build(&moved, &good).unwrap_err().to_string();
        assert_eq!(e, "build is for another commit of its task");
        // The task can leave out its head. The run is of the one asked for.
        let mut b = good.clone();
        let task = b.pointer_mut("/asked/request/env/about").unwrap();
        task.as_object_mut().unwrap().remove("head");
        check_build(&run, &b).unwrap();
        // The build and its event agree on a commit that nobody asked for.
        let mut moved = run.clone();
        for v in [&mut moved, &mut b] {
            v["head"] = "other".into();
        }
        let e = check_build(&moved, &b).unwrap_err().to_string();
        assert_eq!(e, "build is of another commit");
        // The body is no substitute for a stamp that is not there.
        let mut b = good;
        b["asked"]["request"]["env"]["seat_parts"] = Value::Null;
        b["asked"]["request"]["body"]["notify_parts"] = run["notify_parts"].clone();
        assert!(check_build(&run, &b).is_err());
    }

    #[test]
    fn a_build_answers_only_the_tests_that_were_asked() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let (runs, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
        let (builds, _) = p.contracts.examples("doc.builder.build.v2").unwrap();
        let mut run = example(&runs, "custom-final-review-x.json");
        let event = run["asked"]["event"].clone();
        let mut good = example(&builds, "ready-worker.json");
        let test = json!({"steps":event["steps"],"times":event["times"]});
        let request = &mut good["asked"]["request"];
        request["env"]["id"] = event["ask"].clone();
        request["env"]["seat_parts"] = event["notify_parts"].clone();
        for at in ["", "/asked/request/body"] {
            let own = good.pointer_mut(at).unwrap();
            own.as_object_mut().unwrap().remove("notify_parts");
            own["purpose"] = "custom".into();
            own["test"] = test.clone();
            own["for"] = event["for"].clone();
        }
        run["about"] = json!({"repo":"x","issue":7});
        good["asked"]["request"]["body"]["repo"] = "x".into();
        // A probe is a commit on top of the task's head.
        good["asked"]["request"]["env"]["about"] =
            json!({"repo":"x","issue":7,"head":"c".repeat(40)});
        // The record can leave out the build under test. No run starts so.
        assert!(check_build(&run, &good).is_err());
        run["for"] = event["for"].clone();
        check_build(&run, &good).unwrap();
        // The envelope has the task's head and the body has the probe's.
        run["about"]["head"] = json!("c".repeat(40));
        check_build(&run, &good).unwrap();
        for own in ["", "/asked/request/body"] {
            for (at, v) in [
                ("/test/steps", json!(["probe", "another"])),
                ("/test/steps", Value::Null),
                ("/test/times", json!(3)),
                ("/test/times", Value::Null),
                ("/for", json!("20261220-010000-abcde0")),
                ("/for", Value::Null),
            ] {
                let mut b = good.clone();
                *b.pointer_mut(&format!("{own}{at}")).unwrap() = v;
                let e = check_build(&run, &b).unwrap_err().to_string();
                assert_eq!(e, "build was asked for other tests", "{own}{at}");
            }
        }
        // A count is a number, however it is spelled.
        for (text, same) in [("2.0", true), ("2e0", true), ("1.0", false), ("1e0", false)] {
            let mut b = good.clone();
            for own in ["", "/asked/request/body"] {
                let test = b.pointer_mut(&format!("{own}/test")).unwrap();
                test["times"] = serde_json::from_str(text).unwrap();
            }
            assert_eq!(check_build(&run, &b).is_ok(), same, "{text}");
        }
        // No count asks for one run of each.
        let mut once = run.clone();
        let mut b = good;
        for r in [&mut once, &mut b["asked"]["request"]["body"]["test"]] {
            r["times"] = 1.into();
        }
        once["asked"]["event"]["times"] = 1.into();
        b["test"].as_object_mut().unwrap().remove("times");
        check_build(&once, &b).unwrap();
    }
}
