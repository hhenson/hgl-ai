//! Freeze selectors at admission. Result rows are never selectors for a retry.
use crate::lane::{Lane, field};
use crate::selection::PlanRow;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message, clock::utc_stamp, hub::Seat};
use serde_json::{Value, json};
use std::collections::BTreeSet;

mod kept;
pub(crate) use kept::{check_pack, check_result, gate_stamp};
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

/// The most that the names of a new request take as JSON. If they are wrong, the run's record
/// holds them, the reason that repeats them and the names of all steps of a recipe of
/// `recipe::MAX_BYTES`. Whoever wants more tests than this can ask for the whole recipe.
const NAMES_BYTES: usize = 32 << 10;

fn admit_names(r: &Value) -> Result<()> {
    let names = selectors(r)?;
    ensure!(
        serde_json::to_vec(&names)?.len() <= NAMES_BYTES,
        "the named tests take more than {NAMES_BYTES} bytes"
    );
    Ok(())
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

/// The plan that a release run of `b` follows, once `check_plan` has taken it.
/// A night and named tests have their own scope.
pub fn test_plan<'a>(r: &Value, b: &'a Value) -> Option<&'a Value> {
    let whole = r["kind"] == "release" && r["worktree_trigger"] != "nightly";
    if whole && r["purpose"] == "gate" && b["unit"] == "repository" && b["gate"].is_object() {
        return b["gate"]["request"]["body"].get("plan");
    }
    b.get("test_plan").filter(|plan| whole && !plan.is_null())
}

fn by_path(plan: &Value) -> bool {
    let mut rows = plan.as_array().into_iter().flatten();
    rows.any(|row| !row["selection"].is_null())
}

/// What the builder's contract says of a plan in words alone: which builds
/// have one, and that no path leaves out a step without a comparison.
pub fn check_plan(r: &Value, b: &Value) -> Result<()> {
    let Some(plan) = test_plan(r, b) else {
        return Ok(());
    };
    ensure!(
        b["unit"] == "repository" && matches!(b["purpose"].as_str(), Some("gate" | "ready")),
        "only a gate or Ready build of the unit repository can have a test plan"
    );
    ensure!(
        !by_path(plan) || b["compared"].is_string(),
        "the build's test plan leaves out a step by path, but the build names no compared commit"
    );
    ensure!(
        plan.as_array().into_iter().flatten().all(|row| {
            row["left_for"].is_null()
                || (b["purpose"] == "ready"
                    && r["purpose"] == "ready"
                    && row["left_for"] == "train"
                    && row["trigger_skip"] == "trigger-mismatch"
                    && row["selection"].is_null())
        }),
        "invalid left_for in the build's test plan"
    );
    Ok(())
}

/// The event and the record must leave out the same steps for the same reasons,
/// or both have no plan. The run follows the record and holds the event's plan.
pub fn same_plan(r: &Value, b: &Value) -> Result<()> {
    if r["kept_gate"].is_string() || (crate::lane::landing(r) && b["compile_only"].is_object()) {
        return kept::same(r, b);
    }
    let rows = |v| -> Result<Option<Vec<PlanRow>>> {
        let Some(plan) = test_plan(r, v) else {
            return Ok(None);
        };
        let mut rows: Vec<PlanRow> =
            serde_json::from_value(plan.clone()).context("invalid test plan")?;
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Some(rows))
    };
    ensure!(
        rows(r)? == rows(b)?,
        "build leaves out other steps than its event says"
    );
    Ok(())
}

/// What a run takes from the plan of `b`, the build as its event states it.
fn freeze_plan(r: &mut Value, b: &Value) {
    r["full"] = full(r, b).into();
    if let Some(plan) = test_plan(r, b) {
        r["test_plan"] = plan.clone();
    }
}

/// Whether nothing but its `on` leaves a step out of this run, as v2's
/// `ran_full`: no omission from the build, and no path in its plan.
pub fn full(r: &Value, b: &Value) -> bool {
    r["kind"] == "release" && b["without"].is_null() && !test_plan(r, b).is_some_and(by_path)
}

/// The run of a build, which names its unit: the contract of a build does not require one.
fn initial(
    h: &dyn Hub,
    host: &str,
    id: &str,
    kind: &str,
    asked: Value,
    b: &Value,
) -> Result<Value> {
    field(b, "unit")?;
    let mut r = json!({"v":1,"id":id,"kind":kind,"repo":b["repo"],"host":host,"arch":b["arch"],
        "platform":b["platform"],"executor":"local","started_at":utc_stamp(h.clock().now()),
        "log_dir":"","steps":[],"status":"queued","asked":asked,"build":b["id"],"builder":b["host"],
        "unit":b["unit"],"purpose":b["purpose"]});
    for k in ["head", "base_sha", "tree", "for", "version"] {
        if !b[k].is_null() {
            r[k] = b[k].clone()
        }
    }
    Ok(r)
}

pub fn named_tests(purpose: &str) -> bool {
    matches!(purpose, "custom" | "iterate")
}

pub fn needs_asker(purpose: &str) -> bool {
    purpose == "ready" || named_tests(purpose)
}

pub(crate) fn ready_release(r: &Value) -> bool {
    r["purpose"] == "ready"
        && r["kind"] == "release"
        && r["asked"]["event"]["kind"] == "evt.builder.built"
}

pub(crate) fn placed_ready(r: &Value, build: &Value) -> bool {
    ready_release(r) && build["ready_placement"].is_string()
}

pub fn event(h: &dyn Hub, host: &str, id: &str, m: &Message, b: &Value) -> Result<Value> {
    from_event(h, host, id, &m.env.kind, &m.env.id, m.env.about.as_ref(), b)
}

/// The event link also survives in a kept handoff after event retention ends.
pub(crate) fn from_event(
    h: &dyn Hub,
    host: &str,
    id: &str,
    kind: &str,
    event_id: &str,
    about: Option<&hgl_ai_kit::About>,
    b: &Value,
) -> Result<Value> {
    let night = kind == "evt.scheduler.tick";
    let purpose = if night {
        "nightly"
    } else {
        field(b, "purpose")?
    };
    let mut event =
        json!({"kind":kind,"id":event_id,"purpose":purpose,"unit":b["unit"],"build":b["id"]});
    let custom = named_tests(purpose);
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
    if needs_asker(purpose) {
        for k in ["notify", "notify_parts"] {
            if let Some(v) = b.get(k) {
                event[k] = v.clone()
            }
        }
        event["ask"] = about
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
    )?;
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
    freeze_plan(&mut r, b);
    if let Some(a) = about {
        r["about"] = json!(a)
    }
    admit_names(&r)?;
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
            "host":host,"platform":lane.here.platform,"arch":lane.here.arch,"executor":"local",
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
    let mut r = initial(h, host, id, kind, asked, &b)?;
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
    freeze_plan(&mut r, &b);
    admit_names(&r)?;
    Ok(r)
}

/// `old` again, on the tester of `host`.
pub fn repeat(h: &dyn Hub, host: &str, id: &str, old: &Value) -> Value {
    let mut r = json!({"v":1,"id":id,"host":host,"started_at":utc_stamp(h.clock().now()),"log_dir":"","steps":[],"status":"queued"});
    for k in [
        "repo",
        "arch",
        "platform",
        "executor",
        "about",
        "asked",
        "build",
        "builder",
        "full",
        "test_plan",
        "unit",
        "kind",
        "head",
        "tree",
        "base_sha",
        "version",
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
    // A record can name the build under test in its event alone.
    let under_test = &old["asked"]["event"]["for"];
    if r["for"].is_null() && !under_test.is_null() {
        r["for"] = under_test.clone();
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

/// hgl-ai#7431
#[test]
fn a_request_names_no_more_tests_than_a_refusal_can_repeat() {
    let asked = |n: usize| {
        let names: Vec<_> = (0..n).map(|n| format!("{n:0>40}")).collect();
        json!({"asked":{"event":{"steps":names}}})
    };
    // Each takes 43 bytes, and the list one more.
    admit_names(&asked(762)).unwrap();
    let e = admit_names(&asked(763)).unwrap_err().to_string();
    assert_eq!(e, "the named tests take more than 32768 bytes");
    // A run that an earlier version took is still read.
    assert_eq!(selectors(&asked(763)).unwrap().unwrap().len(), 763);
    admit_names(&json!({"asked":{"event":{}}})).unwrap();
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
    // A night follows no plan, so none makes it less than full.
    let night = run("release", "nightly");
    let b = build("repository", "gate", path());
    assert!(test_plan(&night, &b).is_none() && full(&night, &b));
    let custom = run("custom", "full");
    let b = build("repository", "gate", path());
    assert!(test_plan(&custom, &b).is_none() && !full(&custom, &b));
    // An omission from the build still does, with a plan and without.
    for mut b in [b, json!({"unit":"builder","purpose":"artifact"})] {
        b["without"] = "integration".into();
        assert!(!full(&release, &b));
    }
}

#[test]
fn a_plan_is_only_for_a_whole_repository_and_a_path_needs_a_comparison() {
    let release = json!({"kind":"release","worktree_trigger":"full"});
    let build = |unit: &str, purpose: &str, row: Value, compared: Value| json!({"unit":unit,"purpose":purpose,"test_plan":[row],"compared":compared});
    let ran = || json!({"name":"test"});
    let path = || json!({"name":"test","selection":"unrelated"});
    let on = || json!({"name":"test","trigger_skip":"main-only"});
    let sha = || json!("5a7c9e1f3b5d7f90a2c4e6f8b0d2f4a6c8e0f1b3");
    for purpose in ["gate", "ready"] {
        for (row, compared) in [(path(), sha()), (ran(), Value::Null), (on(), Value::Null)] {
            check_plan(&release, &build("repository", purpose, row, compared)).unwrap();
        }
        let e = check_plan(&release, &build("repository", purpose, path(), Value::Null));
        let e = e.unwrap_err().to_string();
        assert!(e.contains("no compared commit"), "{e}");
    }
    for (unit, purpose) in [
        ("builder", "gate"),
        ("builder", "ready"),
        ("repository", "artifact"),
        ("repository", "release"),
    ] {
        let mut b = build(unit, purpose, ran(), sha());
        let e = check_plan(&release, &b).unwrap_err().to_string();
        assert!(e.contains("only a gate or Ready build"), "{e}");
        // Named tests and a night of the same build follow no plan.
        for (kind, trigger) in [("custom", "full"), ("release", "nightly")] {
            check_plan(&json!({"kind":kind,"worktree_trigger":trigger}), &b).unwrap();
        }
        b.as_object_mut().unwrap().remove("test_plan");
        check_plan(&release, &b).unwrap();
    }
}

#[test]
fn a_retry_finds_the_build_under_test_in_the_event_alone() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let h = hub.connect("tester");
    let again = |old: &Value| repeat(&h, "test-a", "20261224-160000-abcdef", old);
    let mut old = json!({"build":"carrier","asked":{"event":{"build":"carrier","for":"tested"}}});
    let r = again(&old);
    assert_eq!(
        (&r["build"], &r["for"]),
        (&json!("carrier"), &json!("tested"))
    );
    old["asked"]["event"]["for"] = Value::Null;
    assert!(again(&old).get("for").is_none());
}
