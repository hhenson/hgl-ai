//! A gate or Ready build of a whole repository says which of its tests run.
use super::stated::another;
use super::*;

const BUILT: &str = "evt.builder.built.v2";
const RECIPE: &[u8] = b"repo='demo'
unit='repository'
[[step]]
name='unit'
run='tests/check'
parser='cargo'
[[step]]
name='docs'
on=['main']
run='tests/absent'
[[step]]
name='night'
on=['nightly']
run='tests/absent'
";

/// The gate's build event with `plan`, its record and the builder that has it.
async fn repository(p: &Player, plan: &Value) -> (Value, tokio::task::JoinHandle<()>) {
    let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), RECIPE.to_vec())]);
    let (mut built, server) = pack_with(p, own).await;
    built["env"]["v"] = 2.into();
    built["body"]["unit"] = "repository".into();
    built["body"]["test_plan"] = plan.clone();
    built["body"]["compared"] = built["body"]["base_sha"].clone();
    record(p, &built, |_| {}).await;
    (built, server)
}

/// Write the builder's record of `built` again, changed by `edit`.
async fn record(p: &Player, built: &Value, edit: impl Fn(&mut Value)) {
    let h = p.connect("builder");
    let name = format!(
        "doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );
    let mut doc = build_doc(p, built);
    edit(&mut doc);
    let old = h.doc_get(&name).await.unwrap().unwrap();
    h.doc_update(&name, doc, old.revision).await.unwrap();
}

fn by_path() -> Value {
    json!([
        {"name":"unit"},
        {"name":"docs","selection":"unrelated"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
    ])
}

/// The rows of a result, as a plan has them.
fn rows(result: &Value) -> Value {
    let rows = result["steps"].as_array().unwrap().iter().map(|row| {
        let mut own = json!({"name":row["name"]});
        for k in ["selection", "trigger_skip"] {
            if !row[k].is_null() {
                assert_eq!(row["status"], "skipped");
                own[k] = row[k].clone();
            }
        }
        own
    });
    rows.collect()
}

#[tokio::test]
async fn a_verdict_has_the_rows_of_its_builds_plan() {
    let on_only = json!([
        {"name":"unit"},
        {"name":"docs","trigger_skip":"main-only"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
    ]);
    let none = json!([
        {"name":"unit","selection":"unrelated"},
        {"name":"docs","selection":"unrelated"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
    ]);
    for (plan, full, passed) in [(by_path(), false, 1), (on_only, true, 1), (none, false, 0)] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = repository(&p, &plan).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver(&mut p, &mut service, BUILT, &built).await;
        w.drained().await;
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
        let verdict = &verdicts[0].body;
        assert_eq!(verdict["word"], "pass");
        assert_eq!(rows(verdict), plan);
        assert!(verdict["test_plan"].is_null());
        assert_eq!(verdict["full"], full);
        assert_eq!(verdict["tests"]["passed"], passed);
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

#[tokio::test]
async fn a_plan_that_cannot_be_followed_gives_a_reason_and_no_verdict() {
    let twice = json!([{"name":"unit"},{"name":"docs"},{"name":"night"},{"name":"unit"}]);
    let short = json!([{"name":"unit"},{"name":"docs"}]);
    let whole = json!([{"name":"unit"},{"name":"docs"},{"name":"night"}]);
    let night = json!([
        {"name":"unit"},
        {"name":"docs"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
    ]);
    let always = json!([
        {"name":"unit","trigger_skip":"main-only"},
        {"name":"docs"},
        {"name":"night"},
    ]);
    for (plan, recorded, why) in [
        (&twice, &twice, "names step unit twice"),
        (&short, &short, "has no row for step night"),
        // The event says that a path left out a step, and the record does not.
        (&by_path(), &short, "build leaves out other steps"),
        // Nothing but the skip tells these apart: both runs would be full.
        (&whole, &night, "build leaves out other steps"),
        (&whole, &Value::Null, "build leaves out other steps"),
        (&always, &always, "tests.toml gives it no `on`"),
    ] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = repository(&p, plan).await;
        record(&p, &built, |doc| match recorded {
            Value::Null => drop(doc.as_object_mut().unwrap().remove("test_plan")),
            plan => doc["test_plan"] = plan.clone(),
        })
        .await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver(&mut p, &mut service, BUILT, &built).await;
        w.drained().await;
        assert!(events(&p, "evt.tester.verdict").is_empty());
        let ended = events(&p, "evt.tester.not_run");
        assert_eq!(ended.len(), 1);
        let reason = ended[0].body["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// The builder's contract accepts both of these.
#[tokio::test]
async fn a_plan_of_another_unit_or_without_its_comparison_is_not_run() {
    for (field, value, why) in [
        ("unit", json!("builder"), "only a gate or Ready build"),
        ("compared", Value::Null, "names no compared commit"),
    ] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut built, server) = repository(&p, &by_path()).await;
        let body = built["body"].as_object_mut().unwrap();
        match value {
            Value::Null => drop(body.remove(field)),
            value => drop(body.insert(field.into(), value)),
        }
        record(&p, &built, |_| {}).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver(&mut p, &mut service, BUILT, &built).await;
        w.drained().await;
        assert!(events(&p, "evt.tester.verdict").is_empty());
        let ended = events(&p, "evt.tester.not_run");
        assert_eq!(ended.len(), 1);
        let reason = ended[0].body["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        // The plan is judged before anything is fetched.
        assert!(events(&p, "req.builder.artifact").is_empty());
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// Each start reads the build's record again and checks it against the event's plan.
#[tokio::test]
async fn a_restart_and_a_retry_follow_the_same_plan() {
    for status in ["queued", "running"] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = repository(&p, &by_path()).await;
        // What a tester that stopped has left of this run.
        let h = p.connect("tester");
        let id = "20261219-110000-abcdef";
        let mut run =
            crate::plan::event(h.as_ref(), "test-a", id, &message(&built), &built["body"]).unwrap();
        run["status"] = status.into();
        h.doc_create(&format!("doc.tester.run.{id}"), run)
            .await
            .unwrap();
        let (w, mut service) = start(&p, &e, dir.path()).await;
        w.drained().await;
        if status == "running" {
            let ended = events(&p, "evt.tester.not_run");
            assert_eq!(ended[0].body["reason"], "tester restarted");
            let mut again = fixture(&p, "req.tester.again.v1", "deploy.json");
            again["body"]["id"] = id.into();
            let reply = ask(&mut p, &mut service, "req.tester.again.v1", &again).await;
            assert_eq!(reply.state, State::Accepted, "{reply:?}");
            w.drained().await;
        }
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
        let verdict = &verdicts[0].body;
        assert_eq!(verdict["id"] == id, status == "queued");
        assert_eq!(verdict["word"], "pass");
        assert_eq!(rows(verdict), by_path());
        assert_eq!(verdict["full"], false);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// hgl-ai#3685: the steps follow the read that comes with the artifacts, not the run's first.
#[tokio::test]
async fn a_record_that_changes_after_the_first_read_is_not_run() {
    type Change = fn(&mut Value);
    let changes: [(&str, Change); 3] = [
        ("build leaves out other steps", |doc| {
            doc["test_plan"][1] = json!({"name":"docs","trigger_skip":"main-only"});
        }),
        ("names no compared commit", |doc| {
            doc.as_object_mut().unwrap().remove("compared").unwrap();
        }),
        ("build is of another tree", |doc| {
            doc.as_object_mut().unwrap().remove("tree").unwrap();
        }),
    ];
    for (why, change) in changes {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut built, server) = repository(&p, &by_path()).await;
        built["body"]["tree"] = "d".repeat(40).into();
        record(&p, &built, |_| {}).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        let first = hold_run(&p, &built);
        deliver(&mut p, &mut service, BUILT, &built).await;
        // The held read has the record as it was.
        first.reached().await;
        record(&p, &built, change).await;
        first.open();
        w.drained().await;
        assert!(events(&p, "evt.tester.verdict").is_empty(), "{why}");
        let ended = events(&p, "evt.tester.not_run");
        assert_eq!(ended.len(), 1, "{why}");
        let reason = ended[0].body["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        // The first read was in order, so the run had started.
        assert_eq!(events(&p, "evt.tester.run")[0].body["event"], "started");
        assert!(events(&p, "req.builder.artifact").is_empty(), "{why}");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// Two gates state the same work, and the plan of the second one runs a step more.
#[tokio::test]
async fn a_result_is_reused_only_for_the_same_plan() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = repository(&p, &by_path()).await;
    let more = json!([
        {"name":"unit"},
        {"name":"docs"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
    ]);
    let mut turned = by_path();
    turned.as_array_mut().unwrap().reverse();
    let from = &built["body"]["id"];
    let mut builds = vec![built.clone()];
    for (id, plan) in [
        ("20261219-090501-ab12cd", &more),
        ("20261219-090502-ab12cd", &turned),
    ] {
        let other = another(&p, &built, id, |b| {
            b["reused"] = json!({"from":from,"host":"host-a","how":"pass"});
            b["test_plan"] = plan.clone();
        });
        builds.push(other.await);
    }
    let (w, mut service) = start(&p, &e, dir.path()).await;
    for build in &builds {
        deliver(&mut p, &mut service, BUILT, build).await;
        w.drained().await;
    }
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 3, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(verdicts[0].body["word"], "pass");
    // The step that the first one left out has no program, so it ran here and failed.
    let second = &verdicts[1].body;
    assert_eq!(second["word"], "fail", "{second}");
    assert_eq!(rows(second), more);
    assert!(second["reused"].is_null());
    assert_eq!(second["full"], true);
    // The order of the rows says nothing.
    assert_eq!(verdicts[2].body["reused"]["from"], verdicts[0].body["id"]);
    assert_eq!(verdicts[2].body["full"], false);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
