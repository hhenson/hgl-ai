//! Freeze selectors at admission. Result rows are never selectors for a retry.
use crate::lane::{Lane, field};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message, clock::utc_stamp, hub::Seat};
use serde_json::{Value, json};
use std::collections::BTreeSet;

mod rehearsal;

pub fn selectors(r: &Value) -> Result<Option<Vec<String>>> {
    let ask = &r["asked"];
    let body = ask.get("event").unwrap_or(&ask["request"]["body"]);
    let Some(steps) = body.get("steps") else {
        return Ok(None);
    };
    let names: Vec<String> = serde_json::from_value(steps.clone())?;
    ensure!(
        !names.is_empty()
            && names.iter().collect::<BTreeSet<_>>().len() == names.len()
            && names.iter().all(|n| crate::recipe::name_ok(n)),
        "invalid named tests"
    );
    Ok(Some(names))
}

/// How often each test runs. The contracts take every spelling of a whole
/// number, so `2.0` is two. Only a count that is absent means one.
pub fn times(v: &Value) -> Result<u32> {
    if v.is_null() {
        return Ok(1);
    }
    let whole = |f: &f64| f.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(f);
    v.as_f64()
        .filter(whole)
        .map(|f| f as u32)
        .context("invalid test count")
}

/// The plan that a release run of `b` follows. The builder makes one only for a
/// gate or Ready build of a whole repository. Every other run has its own scope.
pub fn test_plan<'a>(r: &Value, b: &'a Value) -> Option<&'a Value> {
    let whole = r["kind"] == "release" && r["worktree_trigger"] != "nightly";
    let planned =
        b["unit"] == "repository" && matches!(b["purpose"].as_str(), Some("gate" | "ready"));
    b.get("test_plan")
        .filter(|plan| whole && planned && !plan.is_null())
}

/// Whether nothing but its `on` leaves a step out of this run, as v2's
/// `ran_full`: no omission from the build, and no path in its plan.
pub fn full(r: &Value, b: &Value) -> bool {
    let rows = test_plan(r, b).and_then(Value::as_array);
    r["kind"] == "release"
        && b["without"].is_null()
        && rows
            .into_iter()
            .flatten()
            .all(|row| row["selection"].is_null())
}

fn initial(h: &dyn Hub, host: &str, id: &str, kind: &str, asked: Value, b: &Value) -> Value {
    let mut r = json!({"v":1,"id":id,"kind":kind,"repo":b["repo"],"host":host,"arch":b["arch"],
        "platform":b["platform"],"executor":"local","started_at":utc_stamp(h.clock().now()),
        "log_dir":"","steps":[],"status":"queued","asked":asked,"build":b["id"],"builder":b["host"],
        "unit":b["unit"],"purpose":b["purpose"]});
    for k in ["head", "base_sha", "tree", "for"] {
        if !b[k].is_null() {
            r[k] = b[k].clone()
        }
    }
    r
}

pub fn event(h: &dyn Hub, host: &str, id: &str, m: &Message, b: &Value) -> Result<Value> {
    let night = m.env.kind == "evt.scheduler.tick";
    let purpose = if night {
        "nightly"
    } else {
        field(b, "purpose")?
    };
    let mut event =
        json!({"kind":m.env.kind,"id":m.env.id,"purpose":purpose,"unit":b["unit"],"build":b["id"]});
    let custom = matches!(purpose, "custom" | "iterate");
    if custom {
        event["steps"] = b["test"]["steps"].clone();
        if let Some(times) = b["test"].get("times") {
            event["times"] = times.clone()
        }
        if purpose == "custom" {
            event["for"] = b["for"].clone()
        }
    } else {
        event["worktree_trigger"] = if night { "nightly" } else { "full" }.into();
    }
    if custom || purpose == "ready" {
        for k in ["notify", "notify_parts"] {
            if let Some(v) = b.get(k) {
                event[k] = v.clone()
            }
        }
        event["ask"] = m
            .env
            .about
            .as_ref()
            .and_then(|a| a.ask.clone())
            .context("missing original ask")?
            .into();
    } else {
        ensure!(
            crate::asker::target(b)?.is_none(),
            "no seat asks for this run"
        );
    }
    let mut r = initial(
        h,
        host,
        id,
        if custom { "custom" } else { "release" },
        json!({"event":event}),
        b,
    );
    for k in [
        "purpose",
        "notify",
        "notify_parts",
        "worktree_trigger",
        "times",
    ] {
        if let Some(v) = event.get(k) {
            r[k] = v.clone()
        }
    }
    r["full"] = full(&r, b).into();
    if let Some(a) = &m.env.about {
        r["about"] = json!(a)
    }
    selectors(&r)?;
    Ok(r)
}

pub async fn request(h: &dyn Hub, lane: &Lane, m: &Message) -> Result<Value> {
    let host = &lane.cfg.host;
    let body = &m.body;
    let kind = field(body, "kind")?;
    let id = field(body, "id")?;
    let asked = json!({"request":m.to_json()});
    if kind == "rehearsal" {
        // Keep the legacy request answerable during the contract transition.
        // It is never executed and cannot contribute a verdict.
        ensure!(m.env.sender == "deploy", "unsupported test kind");
        rehearsal::check(h, lane, &body["set"]).await?;
        let about = m.env.about.as_ref().and_then(|a| a.repo.as_deref());
        let repo = body["repo"].as_str().or(about).unwrap_or(&m.env.sender);
        let mut r = json!({"v":1,"id":id,"kind":kind,"repo":repo,"set":body["set"],"asked":asked,
            "host":host,"platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"executor":"local",
            "started_at":utc_stamp(h.clock().now()),"log_dir":"","steps":[],"status":"queued"});
        for k in ["times", "build"] {
            if let Some(v) = body.get(k) {
                r[k] = v.clone()
            }
        }
        return Ok(r);
    }
    let b = lane.build(h, field(body, "build")?).await?;
    ensure!(
        body.get("repo").is_none_or(|repo| repo == &b["repo"]),
        "wrong repository"
    );
    let mut r = initial(h, host, id, kind, asked, &b);
    if let Some(a) = &m.env.about {
        ensure!(
            a.repo.as_deref().is_none_or(|repo| repo == b["repo"]),
            "wrong task repository"
        );
        r["about"] = json!(a)
    }
    if crate::asker::from_bridge(&m.env.sender) {
        match m.env.from_seat().context("missing seat")? {
            Seat::Control { name } => r["notify"] = name.into(),
            parts => r["notify_parts"] = json!(parts),
        }
        r["about"]["ask"] = m.env.id.clone().into();
    } else {
        ensure!(m.env.sender == "operator", "unexpected sender")
    }
    for k in ["times", "purpose", "worktree_trigger"] {
        if let Some(v) = body.get(k) {
            r[k] = v.clone()
        }
    }
    r["full"] = full(&r, &b).into();
    selectors(&r)?;
    crate::asker::of(&r)?;
    Ok(r)
}

pub fn repeat(h: &dyn Hub, id: &str, old: &Value) -> Value {
    let mut r = json!({"v":1,"id":id,"started_at":utc_stamp(h.clock().now()),"log_dir":"","steps":[],"status":"queued"});
    for k in [
        "repo",
        "host",
        "arch",
        "platform",
        "executor",
        "about",
        "asked",
        "build",
        "builder",
        "full",
        "unit",
        "kind",
        "head",
        "tree",
        "base_sha",
        "for",
        "times",
        "purpose",
        "worktree_trigger",
        "notify",
        "notify_parts",
        "set",
        "replaces",
    ] {
        if let Some(v) = old.get(k) {
            r[k] = v.clone()
        }
    }
    r
}

/// Whether the leader's write committed `r` as its successor. A retry of a
/// `fresh` run keeps `replaces`, but arrives as a request of its own.
pub fn is_replacement(r: &Value) -> bool {
    r["replaces"].is_string() && r["retry_of"].is_null()
}

/// Only the delivery envelope may change when a caller renews a request.
/// The first correlation ID and the original requester remain on the run.
pub fn same_ask(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let (a, b) = (&a["request"], &b["request"]);
    a.is_object()
        && b.is_object()
        && a["body"] == b["body"]
        && ["kind", "v", "sender", "role", "seat", "seat_parts", "about"]
            .iter()
            .all(|k| a["env"][k] == b["env"][k])
}

#[test]
fn a_count_is_read_in_every_spelling_and_only_an_absent_one_is_one() {
    let of = |text: &str| times(&serde_json::from_str(text).unwrap());
    for (text, n) in [
        ("null", 1),
        ("1", 1),
        ("2", 2),
        ("2.0", 2),
        ("2e0", 2),
        ("1e3", 1000),
    ] {
        assert_eq!(of(text).unwrap(), n, "{text}");
    }
    for text in ["0", "-1", "1.5", "4294967296", "\"2\"", "[]"] {
        assert!(of(text).is_err(), "{text}");
    }
}

#[test]
fn a_retry_changes_delivery_but_not_the_ask() {
    let first = json!({"request":{"env":{"sender":"bridge.host-a","seat":"seat-a","reply":"first"},"body":{"kind":"custom","steps":["test"]}}});
    let mut next = first.clone();
    for k in ["reply", "time", "until", "id"] {
        next["request"]["env"][k] = "new".into();
    }
    assert!(same_ask(&first, &next));
    for (part, key) in [
        ("env", "seat"),
        ("env", "seat_parts"),
        ("env", "role"),
        ("env", "sender"),
        ("env", "about"),
        ("body", "build"),
        ("body", "steps"),
        ("body", "times"),
    ] {
        let mut changed = next.clone();
        changed["request"][part][key] = "other".into();
        assert!(!same_ask(&first, &changed));
    }
}

#[test]
fn only_a_path_in_the_plan_of_a_whole_repository_makes_a_run_less_than_full() {
    let run = |kind: &str, trigger: &str| json!({"kind":kind,"worktree_trigger":trigger});
    let build = |unit: &str, purpose: &str, word: Value| {
        let mut row = json!({"name":"docs"});
        if let Some(word) = word.as_object() {
            row.as_object_mut().unwrap().extend(word.clone());
        }
        json!({"unit":unit,"purpose":purpose,"test_plan":[{"name":"test"}, row]})
    };
    let path = || json!({"selection":"unrelated"});
    let on = json!({"trigger_skip":"trigger-mismatch"});
    let release = run("release", "full");
    for purpose in ["gate", "ready"] {
        assert!(!full(&release, &build("repository", purpose, path())));
        assert!(full(&release, &build("repository", purpose, on.clone())));
        assert!(full(&release, &build("repository", purpose, Value::Null)));
    }
    // No plan is followed here, so none makes the run less than full.
    for (r, unit, purpose) in [
        (&release, "builder", "gate"),
        (&release, "repository", "artifact"),
        (&run("release", "nightly"), "repository", "gate"),
    ] {
        let b = build(unit, purpose, path());
        assert!(
            test_plan(r, &b).is_none() && full(r, &b),
            "{unit} {purpose}"
        );
    }
    let custom = run("custom", "full");
    let b = build("repository", "gate", path());
    assert!(test_plan(&custom, &b).is_none() && !full(&custom, &b));
    // An omission from the build still does, with a plan and without.
    for mut b in [b, json!({"unit":"builder","purpose":"artifact"})] {
        b["without"] = "integration".into();
        assert!(!full(&release, &b));
    }
}
