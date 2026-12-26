//! What the builder and the tester have written before they answer: the record
//! of the work, with the request that the seat's ask made.
use super::*;

pub(super) const HEAD: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";

/// The build of an ask whose row names none.
pub(super) fn build_of(ask: &str) -> String {
    let n = ask
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b.into()));
    format!("20261217-000000-{:06x}", n & 0x00ff_ffff)
}

async fn write(p: &Player, unit: &str, name: &str, value: Value) {
    let hub = p.connect(unit);
    let at = hub.doc_get(name).await.unwrap().map(|d| d.revision);
    match at {
        Some(at) => hub.doc_update(name, value, at).await.unwrap(),
        None => hub.doc_create(name, value).await.unwrap(),
    };
}

/// The address of the seat `to`, as a record and an envelope name it.
fn address(into: &mut Value, to: &Value, control: &str, parts: &str) {
    if to["kind"] == "control" {
        into[control] = to["name"].clone();
    } else {
        into[parts] = to.clone();
    }
}

/// The role in which the seat `to` asks.
fn role(to: &Value) -> &'static str {
    match to["role"].as_str() {
        None => "designer",
        Some("impl") => "implementor",
        Some("debug") => "debugger",
        Some("test") => "test-writer",
        Some("pin") => "pin-updater",
        Some(_) => "reviewer",
    }
}

/// The builder's record of the build that answers `ask` of the seat `to`, as
/// the seat's `row` requested it. Returns the body of its `note.build`.
pub(super) async fn builder_wrote(
    p: &Player,
    to: &Value,
    ask: &str,
    row: &Value,
    status: &str,
) -> Value {
    let build = row["ref"]
        .as_str()
        .map_or_else(|| build_of(ask), str::to_owned);
    let or = |key: &str, other: &str| row[key].as_str().unwrap_or(other).to_owned();
    let (head, purpose) = (or("head", HEAD), or("purpose", "iterate"));
    let task = match row.get("task") {
        Some(task) => task.clone(),
        None => json!({"repo":"demo","issue":12}),
    };
    let mut body = json!({"id":build,"repo":task["repo"],"issue":task["issue"],"head":head,
        "purpose":purpose,"unit":"demo"});
    for key in ["platform", "arch", "for"] {
        if let Some(value) = row.get(key) {
            body[key] = value.clone();
        }
    }
    if row["expected"] == "release" {
        body["test"] = json!({"release":true});
    }
    let summary = json!({"v":1,"id":build,"repo":task["repo"],"head":head,"host":"build-a",
        "platform":or("platform", "linux"),"arch":or("arch", "x86_64"),"executor":"local",
        "status":status,"steps":[{"name":"compile","status":status}],
        "started_at":"20261217T000000Z","log_dir":""});
    let mut env = json!({"id":ask,"kind":"req.builder.run","v":2,"time":"20261217T000000Z",
        "sender":p.identity("bridge"),"about":task,"role":role(to),
        "reply":"_INBOX.bridge.host-a.ask","until":"20261217T000500Z"});
    address(&mut env, to, "seat", "seat_parts");
    let mut record = summary.clone();
    record["purpose"] = json!(purpose);
    record["unit"] = json!("demo");
    // The builder's record carries the plan of the tests that follow.
    if let Some(test) = body.get("test") {
        record["test"] = test.clone();
    }
    address(&mut record, to, "notify", "notify_parts");
    record["asked"] = json!({"request":{"env":env,"body":body}});
    write(p, "builder", &format!("doc.builder.build.{build}"), record).await;
    summary
}

/// The builder's and the tester's records of the release tests whose `note`
/// answers the build `ask` of the seat `to`.
pub(super) async fn tester_wrote(p: &Player, to: &Value, ask: &str, note: &Value) {
    let build = note["build"].as_str().unwrap();
    let row = json!({"ref":build,"head":note["head"],"purpose":"ready","expected":"release",
        "platform":note["platform"]});
    builder_wrote(p, to, ask, &row, "pass").await;
    let mut run = note.clone();
    run["builder"] = json!("build-a");
    run["unit"] = json!("demo");
    address(&mut run, to, "notify", "notify_parts");
    let mut event = json!({"kind":"evt.builder.built","id":"built-1","build":build,
        "purpose":"ready","unit":"demo","ask":ask,"worktree_trigger":"full"});
    address(&mut event, to, "notify", "notify_parts");
    run["asked"] = json!({"event":event});
    let id = run["id"].as_str().unwrap().to_owned();
    write(p, "tester", &format!("doc.tester.run.{id}"), run).await;
}

/// The builder's and the tester's records of the custom run that the `row` of
/// the seat `to` asked for. Returns the body of its `note.test`.
pub(super) async fn direct_wrote(p: &Player, to: &Value, row: &Value) -> Value {
    let (ask, request) = (row["id"].as_str().unwrap(), &row["request"]);
    let body = &request["body"];
    let build = body["build"].as_str().unwrap();
    let earlier = json!({"ref":build,"head":HEAD});
    builder_wrote(p, to, "built-before", &earlier, "pass").await;
    let id = body["id"].as_str().unwrap();
    let note = json!({"v":1,"id":id,"repo":body["repo"],"head":HEAD,"host":"tester-a",
        "platform":"linux","arch":"x86_64","executor":"local","status":"pass",
        "steps":[{"name":"unit","status":"pass","exit":0}],
        "tests":{"passed":1,"failed":0,"skipped":0},"started_at":"20261217T000000Z",
        "log_dir":"","build":build,"kind":"custom","purpose":"custom"});
    // A run's purpose is its request's, or where that names none its build's.
    let mut note = note;
    note["purpose"] = json!(body["purpose"].as_str().unwrap_or("iterate"));
    let mut env = json!({"id":ask,"kind":"req.tester.run","v":1,"time":"20261217T000000Z",
        "sender":p.identity("bridge"),"about":request["about"],"role":role(to),
        "reply":"_INBOX.bridge.host-a.ask","until":"20261217T000500Z"});
    address(&mut env, to, "seat", "seat_parts");
    let mut run = note.clone();
    run["builder"] = json!("build-a");
    run["unit"] = json!("demo");
    address(&mut run, to, "notify", "notify_parts");
    run["asked"] = json!({"request":{"env":env,"body":body}});
    write(p, "tester", &format!("doc.tester.run.{id}"), run).await;
    note
}

/// The contract's passing release tests.
pub(super) fn ready_pass(h: &H) -> Value {
    let (examples, _) = h.p.contracts.examples("note.test.v1").unwrap();
    let mut examples = examples.into_iter();
    let found = examples.find(|e| e.file.ends_with("ready-pass.json"));
    found.unwrap().value
}

const BUILDS: [&str; 3] = [
    "20261217-000000-aaaaaa",
    "20261217-000000-bbbbbb",
    "20261217-000000-cccccc",
];

fn task() -> Value {
    json!({"repo":"demo","issue":12})
}

fn desk() -> Value {
    json!({"kind":"control","name":"desk"})
}

/// A build wait as a send keeps it: an envelope id unlike the work's.
fn build_row(ask: &str, work: &str, expected: &str) -> Value {
    json!({"kind":"build","id":ask,"task":task(),"ref":work,"head":HEAD,"purpose":"iterate",
        "platform":"linux","expected":expected})
}

/// An owner question keeps the seat waiting, so a refused reply stays queued.
fn question() -> Value {
    json!({"kind":"question","id":"q-0123abcd","task":task()})
}

/// A build wait that no test answers. It holds every other note of its task in
/// the queue, so what was refused stays there to be seen.
fn held() -> Value {
    build_row("ask-held", "20261217-000000-dddddd", "build")
}

/// What a unit does to a record that it wrote.
pub(super) async fn amend(h: &H, unit: &str, name: &str, change: impl FnOnce(&mut Value)) {
    let hub = h.p.connect(&h.p.identity(unit));
    let doc = hub.doc_get(name).await.unwrap().unwrap();
    let mut next = doc.value;
    change(&mut next);
    hub.doc_update(name, next, doc.revision).await.unwrap();
}

/// `from`'s record again as `id`, changed by `change`.
pub(super) async fn copy(h: &H, unit: &str, from: &str, id: &str, change: impl FnOnce(&mut Value)) {
    let hub = h.p.connect(&h.p.identity(unit));
    let kind = if unit == "tester" {
        "doc.tester.run."
    } else {
        "doc.builder.build."
    };
    let doc = hub.doc_get(&format!("{kind}{from}")).await.unwrap();
    let mut next = doc.unwrap().value;
    next["id"] = json!(id);
    change(&mut next);
    hub.doc_create(&format!("{kind}{id}"), next).await.unwrap();
}

fn build_doc(id: &str) -> String {
    format!("doc.builder.build.{id}")
}

async fn waiting(h: &H, asks: Value) {
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(SEAT, json!({"seat":desk(),"asks":asks}))
        .await
        .unwrap();
}

/// Sends `body` to the seat desk as the `kind` note of `from` that answers `ask`.
async fn reply(h: &H, from: &str, id: &str, kind: &str, ask: &str, body: &Value) -> Place {
    reply_to(h, &desk(), from, id, kind, ask, body).await
}

/// [`reply`], to the seat `to`.
async fn reply_to(
    h: &H,
    to: &Value,
    from: &str,
    id: &str,
    kind: &str,
    ask: &str,
    body: &Value,
) -> Place {
    let about = json!({"repo":"demo","issue":12,"ask":ask,"head":body["head"]});
    let about = serde_json::from_value(about).unwrap();
    let note = Draft::new(kind, body.clone()).id(id).about(about);
    let hub = h.p.connect(&h.p.identity(from));
    let to = serde_json::from_value(to.clone()).unwrap();
    hub.send_note_to(&to, note).await.unwrap().place
}

fn ids(seat: &Value) -> Value {
    let asks = seat["asks"].as_array().unwrap();
    asks.iter().map(|ask| ask["id"].clone()).collect()
}

fn taken(h: &H, place: &Place) -> bool {
    h.p.hub.events(place).contains(&Ev::Ack)
}

/// The ask that the newest admission of `note` states.
fn stated(h: &H, note: &str) -> Value {
    let events = h.events("evt.bridge.note");
    let found = events.iter().rev().find(|e| e.body["note"] == note);
    let about = found.and_then(|e| e.env.about.clone());
    json!(about.and_then(|about| about.ask))
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn only_the_proven_reply_of_a_wait_ends_it_once() {
    let mut h = H::new(json!([])).await;
    let a = build_row("ask-a", BUILDS[0], "build");
    let b = build_row("ask-b", BUILDS[1], "build");
    waiting(&h, json!([a, b, held()])).await;
    let first = builder_wrote(&h.p, &desk(), "ask-a", &a, "pass").await;
    let second = builder_wrote(&h.p, &desk(), "ask-b", &b, "pass").await;
    let c = build_row("ask-c", BUILDS[2], "build");
    let unrelated = builder_wrote(&h.p, &desk(), "ask-c", &c, "pass").await;
    let running = h.start().await;
    h.state("waiting", None).await;

    // A Mac summary of the Linux build asked for.
    let mut mac = first.clone();
    mac["platform"] = json!("macos");
    let refused = [
        reply(
            &h,
            "builder",
            "unrelated",
            "note.build",
            "ask-a",
            &unrelated,
        )
        .await,
        reply(&h, "builder", "crossed", "note.build", "ask-a", &second).await,
        reply(&h, "tester", "foreign", "note.build", "ask-a", &first).await,
        reply(&h, "builder", "mac", "note.build", "ask-a", &mac).await,
        reply(&h, "builder", "nobody", "note.build", "ask-z", &first).await,
        reply(
            &h,
            "tester",
            "untested",
            "note.test",
            "ask-a",
            &ready_pass(&h)["body"],
        )
        .await,
    ];
    let b_note = reply(&h, "builder", "of-b", "note.build", "ask-b", &second).await;
    h.ack(&b_note).await;
    assert_eq!(ids(&h.record().await), json!(["ask-a", "ask-held"]));
    let a_note = reply(&h, "builder", "of-a", "note.build", "ask-a", &first).await;
    h.ack(&a_note).await;
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    let again = reply(&h, "builder", "of-a-again", "note.build", "ask-a", &first).await;
    h.p.hub.redeliver(&a_note);
    h.ack(&a_note).await;

    let runs = h.roles.runs();
    assert_eq!(runs.len(), 2, "{runs:#?}");
    for (run, note, ask, work) in [
        (&runs[0], "of-b", "ask-b", BUILDS[1]),
        (&runs[1], "of-a", "ask-a", BUILDS[0]),
    ] {
        let note_of = &run["request"]["notes"][0];
        assert_eq!(note_of["note"]["env"]["id"], note);
        assert_eq!(note_of["matched"]["id"], ask);
        assert_eq!(note_of["matched"]["ref"], work);
        assert!(note_of["matched"].get("expected").is_none());
        assert_eq!(stated(&h, note), ask);
    }
    for place in refused.iter().chain([&again]) {
        assert!(!taken(&h, place), "{place:?}");
    }
    running.stop().await.unwrap();
    h.check();
}

/// Two units are built at one commit, so the summaries differ in the ID alone. A build
/// whose record is of another unit, or is not there yet, ends no wait, and its note is
/// kept: once the record proves it, the same note ends the wait. One is a Ready that
/// failed, which no test record follows.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_build_ends_its_wait_once_its_record_is_of_the_unit_asked_for() {
    let mut h = H::new(json!([])).await;
    let a = build_row("ask-a", BUILDS[0], "build");
    let mut b = build_row("ask-b", BUILDS[1], "release");
    b["purpose"] = json!("ready");
    waiting(&h, json!([a, b, held()])).await;
    let first = builder_wrote(&h.p, &desk(), "ask-a", &a, "pass").await;
    amend(&h, "builder", &build_doc(BUILDS[0]), |build| {
        build["unit"] = json!("other")
    })
    .await;
    let mut second = first.clone();
    second["id"] = json!(BUILDS[1]);
    second["status"] = json!("fail");
    second["steps"][0]["status"] = json!("fail");
    let running = h.start().await;
    h.state("waiting", None).await;
    let of_a = reply(&h, "builder", "of-a", "note.build", "ask-a", &first).await;
    let of_b = reply(&h, "builder", "of-b", "note.build", "ask-b", &second).await;
    // Both are here, and a beat has looked at them again.
    h.p.hub
        .until(|hub| {
            let events = messages(hub, "evt.bridge.note");
            ["of-a", "of-b"]
                .iter()
                .all(|id| events.iter().any(|e| e.body["note"] == *id))
        })
        .await;
    let seen = h.p.hub.writes().len();
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| hub.writes().len() > seen).await;
    assert!(!taken(&h, &of_a) && !taken(&h, &of_b));
    assert_eq!(
        ids(&h.record().await),
        json!(["ask-a", "ask-b", "ask-held"])
    );
    assert!(h.roles.runs().is_empty());

    let wrote = builder_wrote(&h.p, &desk(), "ask-b", &b, "fail").await;
    assert_eq!(wrote, second);
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&of_b).await;
    assert!(!taken(&h, &of_a));
    amend(&h, "builder", &build_doc(BUILDS[0]), |build| {
        build["unit"] = json!("demo")
    })
    .await;
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&of_a).await;
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    assert_eq!(h.roles.runs().len(), 2);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_delayed_note_of_a_replaced_build_leaves_the_wait_for_its_successor() {
    let mut h = H::new(json!([])).await;
    let row = build_row("ask-a", BUILDS[0], "build");
    waiting(&h, json!([row, held()])).await;
    let old = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    // `fresh` replaced build A by build B of the same request.
    let builder = h.p.connect(&h.p.identity("builder"));
    let name = |build: &str| format!("doc.builder.build.{build}");
    let a = builder.doc_get(&name(BUILDS[0])).await.unwrap().unwrap();
    let mut b = a.value.clone();
    b["id"] = json!(BUILDS[1]);
    builder.doc_create(&name(BUILDS[1]), b).await.unwrap();
    let mut replaced = a.value.clone();
    replaced["replaced"] = json!({"by":BUILDS[1]});
    builder
        .doc_update(&name(BUILDS[0]), replaced, a.revision)
        .await
        .unwrap();
    let running = h.start().await;
    h.state("waiting", None).await;

    let late = reply(&h, "builder", "of-a", "note.build", "ask-a", &old).await;
    let mut new = old.clone();
    new["id"] = json!(BUILDS[1]);
    let place = reply(&h, "builder", "of-b", "note.build", "ask-a", &new).await;
    h.ack(&place).await;
    assert!(!taken(&h, &late));
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["request"]["notes"][0]["matched"]["ref"], BUILDS[1]);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_build_that_awaits_its_tests_keeps_the_wait_over_a_restart() {
    let mut h = H::new(json!([])).await;
    let mut row = build_row("ask-a", BUILDS[0], "release");
    row["purpose"] = json!("ready");
    row["head"] = json!("0e9d8c7b6a5f4e3d2c1b0a99887766554433221f");
    waiting(&h, json!([row, held()])).await;
    let passed = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let built = reply(&h, "builder", "built", "note.build", "ask-a", &passed).await;
    running.stop().await.unwrap();
    let running = h.start().await;

    let mut pass = ready_pass(&h)["body"].clone();
    pass["build"] = json!(BUILDS[0]);
    tester_wrote(&h.p, &desk(), "ask-a", &pass).await;
    let tested = reply(&h, "tester", "tested", "note.test", "ask-a", &pass).await;
    h.ack(&tested).await;
    assert!(!taken(&h, &built));
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

/// An iterate build that names tests waits for its custom run: after the
/// restart its pass still ends nothing, and after the run's note a further
/// restart brings no second turn.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_iterate_build_with_named_tests_ends_at_its_custom_run_over_restarts() {
    let mut h = H::new(json!([])).await;
    let row = build_row("ask-a", BUILDS[0], "custom");
    waiting(&h, json!([row, held()])).await;
    let passed = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    let plan = json!({"steps":["unit"]});
    amend(&h, "builder", &build_doc(BUILDS[0]), |build| {
        build["test"] = plan.clone();
        build["asked"]["request"]["body"]["test"] = plan.clone();
    })
    .await;

    let mut note = ready_pass(&h)["body"].clone();
    for (key, value) in [
        ("build", BUILDS[0]),
        ("head", HEAD),
        ("kind", "custom"),
        ("purpose", "iterate"),
    ] {
        note[key] = json!(value);
    }
    let mut run = note.clone();
    run["builder"] = json!("build-a");
    run["unit"] = json!("demo");
    run["notify"] = json!("desk");
    run["asked"] = json!({"event":{"kind":"evt.builder.built","id":"built-1",
        "build":BUILDS[0],"purpose":"iterate","unit":"demo","ask":"ask-a",
        "steps":["unit"],"notify":"desk"}});
    let name = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
    write(&h.p, "tester", &name, run).await;

    let running = h.start().await;
    h.state("waiting", None).await;
    let built = reply(&h, "builder", "built", "note.build", "ask-a", &passed).await;
    running.stop().await.unwrap();
    let running = h.start().await;
    let tested = reply(&h, "tester", "tested", "note.test", "ask-a", &note).await;
    h.ack(&tested).await;
    running.stop().await.unwrap();
    let running = h.start().await;

    assert!(!taken(&h, &built));
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    assert_eq!(stated(&h, "tested"), "ask-a");
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

/// The bad examples of doc.tester.run.v2 that v1 takes: each names a target
/// too many, so it proves nothing.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_tester_record_with_a_target_too_many_proves_nothing() {
    let mut h = H::new(json!([])).await;
    let mut row = build_row("ask-a", BUILDS[0], "release");
    row.as_object_mut().unwrap().remove("purpose");
    row.as_object_mut().unwrap().remove("head");
    waiting(&h, json!([row, held()])).await;
    let runs = [1, 2, 3, 4].map(|n| format!("20261217-010000-00000{n}"));
    let mut notes = Vec::new();
    for (n, id) in runs.iter().enumerate() {
        let mut pass = ready_pass(&h)["body"].clone();
        pass["build"] = json!(BUILDS[0]);
        pass["id"] = json!(id);
        tester_wrote(&h.p, &desk(), "ask-a", &pass).await;
        let tester = h.p.connect(&h.p.identity("tester"));
        let name = format!("doc.tester.run.{id}");
        let doc = tester.doc_get(&name).await.unwrap().unwrap();
        let mut bad = doc.value.clone();
        let parts = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
        match n {
            0 => bad["asked"]["event"]["notify_parts"] = parts,
            1 => bad["asked"]["event"]["purpose"] = json!("gate"),
            2 => bad["purpose"] = json!("gate"),
            _ => {}
        }
        if n == 2 {
            pass["purpose"] = json!("gate");
            // Of another event, so that the good run is the one of its own.
            bad["asked"]["event"]["id"] = json!("built-other");
        }
        if n < 3 {
            tester.doc_update(&name, bad, doc.revision).await.unwrap();
        }
        notes.push(pass);
    }
    let running = h.start().await;
    h.state("waiting", None).await;
    let mut refused = Vec::new();
    for (id, note) in ["event-two", "gate-event", "gate-summary"]
        .iter()
        .zip(&notes)
    {
        refused.push(reply(&h, "tester", id, "note.test", "ask-a", note).await);
    }
    let good = reply(&h, "tester", "good", "note.test", "ask-a", &notes[3]).await;
    h.ack(&good).await;
    for place in &refused {
        assert!(!taken(&h, place), "{place:?}");
    }
    assert_eq!(h.roles.runs().len(), 1);
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_run_of_another_plan_or_scope_leaves_the_wait() {
    let mut h = H::new(json!([])).await;
    let mut row = build_row("ask-a", BUILDS[0], "release");
    row["purpose"] = json!("ready");
    row.as_object_mut().unwrap().remove("head");
    waiting(&h, json!([row, held()])).await;
    type Change = fn(&mut Value, &mut Value);
    let wrong: [(&str, Change); 8] = [
        ("plan-purpose", |run, _| {
            run["asked"]["event"]["purpose"] = json!("iterate")
        }),
        ("plan-times", |run, _| {
            run["asked"]["event"]["times"] = json!(3)
        }),
        ("run-times", |run, _| run["times"] = json!(3)),
        ("run-purpose", |run, note| {
            run["purpose"] = json!("release");
            note["purpose"] = json!("release");
        }),
        ("run-unit", |run, _| run["unit"] = json!("other")),
        ("run-arch", |run, _| run["arch"] = json!("aarch64")),
        ("note-steps", |_, note| {
            note["steps"][0]["name"] = json!("lint")
        }),
        ("note-tests", |_, note| note["tests"]["passed"] = json!(1)),
    ];
    let mut notes = Vec::new();
    for n in 0..=wrong.len() {
        let id = format!("20261217-010000-0000{n:02}");
        let mut note = ready_pass(&h)["body"].clone();
        note["build"] = json!(BUILDS[0]);
        note["id"] = json!(id);
        tester_wrote(&h.p, &desk(), "ask-a", &note).await;
        if let Some((name, change)) = wrong.get(n) {
            let mut said = note.clone();
            let doc = format!("doc.tester.run.{id}");
            // Of another event, so that the good run is the one of its own.
            amend(&h, "tester", &doc, |run| {
                run["asked"]["event"]["id"] = json!(format!("event-{n}"));
                change(run, &mut said);
            })
            .await;
            notes.push((*name, said));
        } else {
            notes.push(("good", note));
        }
    }
    let running = h.start().await;
    h.state("waiting", None).await;
    let mut places = Vec::new();
    for (name, note) in &notes {
        places.push(reply(&h, "tester", name, "note.test", "ask-a", note).await);
    }
    h.ack(places.last().unwrap()).await;
    for ((name, _), place) in notes.iter().zip(&places).take(wrong.len()) {
        assert!(!taken(&h, place), "{name}");
    }
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

/// The bridge has looked at the note `id`, and once more at a beat.
#[cfg(feature = "integration")]
async fn looked_at(h: &H, id: &str) {
    h.p.hub
        .until(|hub| {
            let events = messages(hub, "evt.bridge.note");
            events.iter().any(|e| e.body["note"] == id)
        })
        .await;
    let seen = h.p.hub.writes().len();
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| hub.writes().len() > seen).await;
}

/// A record behind the reply contradicts the request, though the reply itself does not:
/// the wait stays and the note is kept, and ends it once the record is right.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_reply_waits_while_a_record_behind_it_contradicts_the_request() {
    let _tree = scope::shared(&contracts(), false);
    type Change = fn(&mut Value);
    let build_failed: Change = |build| {
        build["status"] = json!("fail");
        build["steps"][0]["status"] = json!("fail");
    };
    let cases: [(&str, bool, &str, Change); 8] = [
        ("build-failed", true, "builder", build_failed),
        ("build-not-run", true, "builder", |build| {
            build["status"] = json!("not-run")
        }),
        ("run-builder", true, "tester", |run| {
            run["builder"] = json!("build-b")
        }),
        ("run-no-builder", true, "tester", |run| {
            run.as_object_mut().unwrap().remove("builder");
        }),
        ("build-host", false, "builder", |build| {
            build["asked"]["request"]["body"]["host"] = json!("build-b")
        }),
        ("request-issue", false, "builder", |build| {
            build["asked"]["request"]["body"]["issue"] = json!(13)
        }),
        // Both fields of the builder's record say the same other thing.
        ("both-units", false, "builder", |build| {
            build["unit"] = json!("other");
            build["asked"]["request"]["body"]["unit"] = json!("other");
        }),
        ("both-purposes", false, "builder", |build| {
            build["purpose"] = json!("iterate");
            build["asked"]["request"]["body"]["purpose"] = json!("iterate");
        }),
    ];
    for (case, tested, unit, spoil) in cases {
        let mut h = H::new(json!([])).await;
        let mut row = build_row("ask-a", BUILDS[0], "release");
        row["purpose"] = json!("ready");
        row["unit"] = json!("demo");
        let mut pass = ready_pass(&h)["body"].clone();
        pass["build"] = json!(BUILDS[0]);
        let run = format!("doc.tester.run.{}", pass["id"].as_str().unwrap());
        let (from, kind, body) = if tested {
            row["head"] = pass["head"].clone();
            tester_wrote(&h.p, &desk(), "ask-a", &pass).await;
            ("tester", "note.test", pass)
        } else {
            let failed = builder_wrote(&h.p, &desk(), "ask-a", &row, "fail").await;
            ("builder", "note.build", failed)
        };
        amend(&h, "builder", &build_doc(BUILDS[0]), |build| {
            build["asked"]["request"]["body"]["host"] = json!("build-a")
        })
        .await;
        let doc = if unit == "tester" {
            run
        } else {
            build_doc(BUILDS[0])
        };
        let mut good = Value::Null;
        amend(&h, unit, &doc, |record| {
            good = record.clone();
            spoil(record);
        })
        .await;
        waiting(&h, json!([row, held()])).await;
        let running = h.start().await;
        h.state("waiting", None).await;
        let place = reply(&h, from, "answer", kind, "ask-a", &body).await;
        looked_at(&h, "answer").await;
        assert!(!taken(&h, &place), "{case}");
        assert_eq!(
            ids(&h.record().await),
            json!(["ask-a", "ask-held"]),
            "{case}"
        );
        assert!(h.roles.runs().is_empty(), "{case}");
        amend(&h, unit, &doc, |record| *record = good).await;
        h.p.clock.advance(chrono::Duration::seconds(31));
        h.ack(&place).await;
        assert_eq!(ids(&h.record().await), json!(["ask-held"]), "{case}");
        running.stop().await.unwrap();
        h.check();
    }
}

/// An automatic run that was asked for again names the one that it took over from. The
/// wait stays while that one is not there, or does not bear it out.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_later_run_ends_the_wait_once_the_one_before_it_is_proven() {
    let _tree = scope::shared(&contracts(), false);
    const FIRST: &str = "20261217-005800-000004";
    const OLD: &str = "20261217-005900-000001";
    const NEW: &str = "20261217-010000-000002";
    type Change = fn(&mut Value);
    /// As `fresh` writes the run that it replaces: with the whole of its successor `by`.
    fn commit(old: &mut Value, by: &str) {
        old["replaced"] = json!({"by":by,"override":"override-1"});
        old["replacement"] = json!({"id":by,"build":old["build"],"asked":old["asked"]});
    }
    let cases: [(&str, &str, Change, Change); 6] = [
        (
            "of another ask",
            "retry_of",
            |old| {
                old["status"] = json!("stopped");
                old["asked"]["event"]["ask"] = json!("ask-other");
            },
            |old| old["asked"]["event"]["ask"] = json!("ask-a"),
        ),
        (
            "still under way",
            "retry_of",
            |old| old["status"] = json!("running"),
            |old| old["status"] = json!("stopped"),
        ),
        (
            "replaced by another",
            "replaces",
            |old| {
                commit(old, NEW);
                old["replaced"]["by"] = json!("20261217-010000-000003");
            },
            |old| old["replaced"]["by"] = json!(NEW),
        ),
        (
            "replaced for another build",
            "replaces",
            |old| {
                commit(old, NEW);
                old["replacement"]["build"] = json!(BUILDS[1]);
            },
            |old| old["replacement"]["build"] = json!(BUILDS[0]),
        ),
        // The run whose result was reused is of another ask all along.
        (
            "replaced for another ask",
            "replaces",
            |old| {
                old["asked"]["event"]["ask"] = json!("ask-other");
                commit(old, NEW);
            },
            |old| old["replacement"]["asked"]["event"]["ask"] = json!("ask-a"),
        ),
        // The one before is itself a `fresh` run, of FIRST and not of NEW.
        (
            "a retry of a fresh run",
            "retry_of",
            |old| {
                old["status"] = json!("stopped");
                old["replaces"] = json!(NEW);
            },
            |old| old["replaces"] = json!(FIRST),
        ),
    ];
    for (case, key, wrong, right) in cases {
        let mut h = H::new(json!([])).await;
        let mut pass = ready_pass(&h)["body"].clone();
        pass["build"] = json!(BUILDS[0]);
        pass["id"] = json!(NEW);
        let mut row = build_row("ask-a", BUILDS[0], "release");
        row["purpose"] = json!("ready");
        row["head"] = pass["head"].clone();
        waiting(&h, json!([row, held()])).await;
        tester_wrote(&h.p, &desk(), "ask-a", &pass).await;
        copy(&h, "tester", NEW, FIRST, |first| commit(first, OLD)).await;
        let of = |id: &str| format!("doc.tester.run.{id}");
        amend(&h, "tester", &of(NEW), |run| run[key] = json!(OLD)).await;
        let running = h.start().await;
        h.state("waiting", None).await;
        let place = reply(&h, "tester", "answer", "note.test", "ask-a", &pass).await;
        looked_at(&h, "answer").await;
        assert!(!taken(&h, &place), "{case}: no record");
        copy(&h, "tester", NEW, OLD, |old| {
            old.as_object_mut().unwrap().remove(key);
            wrong(old);
        })
        .await;
        looked_at(&h, "answer").await;
        assert!(!taken(&h, &place), "{case}");
        assert_eq!(
            ids(&h.record().await),
            json!(["ask-a", "ask-held"]),
            "{case}"
        );
        assert!(h.roles.runs().is_empty(), "{case}");
        amend(&h, "tester", &of(OLD), right).await;
        h.p.clock.advance(chrono::Duration::seconds(31));
        h.ack(&place).await;
        assert_eq!(ids(&h.record().await), json!(["ask-held"]), "{case}");
        running.stop().await.unwrap();
        h.check();
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_direct_test_of_another_seats_build_ends_its_wait() {
    let mut h = H::new(json!([])).await;
    let (run, build) = ("20261217-020000-000001", BUILDS[0]);
    let row = json!({"kind":"test","id":"ask-t","task":task(),"ref":run,"of_build":build,
        "expected":"custom",
        "request":{"about":{"repo":"demo","issue":12,"ask":"ask-t"},
            "body":{"repo":"demo","id":run,"kind":"custom","build":build,"steps":["unit"]}}});
    let note = direct_wrote(&h.p, &desk(), &row).await;
    // Another seat asked for the build.
    amend(&h, "builder", &build_doc(build), |record| {
        record["notify"] = json!("other");
        record["asked"]["request"]["env"]["seat"] = json!("other");
    })
    .await;
    let mut row = row;
    row.as_object_mut().unwrap().remove("request");
    waiting(&h, json!([row, held()])).await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let place = reply(&h, "tester", "tested", "note.test", "ask-t", &note).await;
    h.ack(&place).await;
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    running.stop().await.unwrap();
    h.check();
}

/// The builder's record of `build`, as of a gate build: the lander asked for
/// it, so no seat is its target.
pub(super) async fn made_a_gate_build(h: &H, build: &str) {
    amend(h, "builder", &build_doc(build), |record| {
        record["purpose"] = json!("gate");
        record.as_object_mut().unwrap().remove("notify");
        record.as_object_mut().unwrap().remove("notify_parts");
        record["asked"]["request"]["env"] = json!({"id":"gate-1","kind":"req.builder.run",
            "v":2,"time":"20261217T000000Z","sender":"lander","about":task()});
        let body = &mut record["asked"]["request"]["body"];
        body["purpose"] = json!("gate");
        body["base"] = json!(HEAD);
        body["platform"] = json!("linux");
        body["arch"] = json!("x86_64");
    })
    .await;
}

/// A run that a request asked for is of its build's purpose where the request
/// names none: a seat's own test of a gate build is a gate run with a target,
/// by name or by parts, and it ends the seat's wait, passed or failed (#3346).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_seats_own_test_of_a_gate_build_ends_its_wait() {
    let _tree = scope::shared(&contracts(), false);
    let parts = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    for (to, named, status) in [desk(), parts].iter().flat_map(|to| {
        [None, Some("gate")]
            .into_iter()
            .flat_map(move |named| ["pass", "fail"].map(|status| (to.clone(), named, status)))
    }) {
        let case = format!("{} {named:?} {status}", to["kind"]);
        let mut h = H::new(json!([])).await;
        let (run, build) = ("20261217-020000-000001", BUILDS[0]);
        let mut row = json!({"kind":"test","id":"ask-t","task":task(),"ref":run,
            "of_build":build,"expected":"custom",
            "request":{"about":{"repo":"demo","issue":12,"ask":"ask-t"},
                "body":{"repo":"demo","id":run,"kind":"custom","build":build,"steps":["unit"]}}});
        if let Some(purpose) = named {
            row["purpose"] = json!(purpose);
            row["request"]["body"]["purpose"] = json!(purpose);
        }
        let mut note = direct_wrote(&h.p, &to, &row).await;
        row.as_object_mut().unwrap().remove("request");
        made_a_gate_build(&h, build).await;
        note["purpose"] = json!("gate");
        note["status"] = json!(status);
        if status == "fail" {
            note["steps"] = json!([{"name":"unit","status":"fail","exit":1}]);
            note["tests"] = json!({"passed":0,"failed":1,"skipped":0});
        }
        amend(&h, "tester", &format!("doc.tester.run.{run}"), |record| {
            for key in ["purpose", "status", "steps", "tests"] {
                record[key] = note[key].clone();
            }
        })
        .await;
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let (seat, doc) = if to["kind"] == "control" {
            waiting(&h, json!([row, held()])).await;
            (to.clone(), SEAT)
        } else {
            let own = json!({"seat":desk(),"asks":[],"topics":[to]});
            bridge.doc_create(SEAT, own).await.unwrap();
            let topic = json!({"seat":to,"repo":"demo","issue":12,"bindings":[],"turns":[],
                "asks":[row, held()]});
            bridge.doc_create(TOPIC, topic).await.unwrap();
            (to.clone(), TOPIC)
        };
        let running = h.start().await;
        h.state("waiting", None).await;
        // The wait outlives the bridge that was there when it was asked.
        running.stop().await.unwrap();
        let running = h.start().await;
        let place = reply_to(&h, &seat, "tester", "tested", "note.test", "ask-t", &note).await;
        h.ack(&place).await;
        assert_eq!(ids(&h.doc(doc).await), json!(["ask-held"]), "{case}");
        assert_eq!(stated(&h, "tested"), "ask-t", "{case}");
        running.stop().await.unwrap();
        h.check();
    }
}

/// The builder copies the asker's parts whole. A field of a later kit is no part of a
/// seat's identity, so the record still names the seat that asked.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_new_field_in_the_target_of_a_record_leaves_no_wait_pending() {
    let mut h = H::new(json!([])).await;
    let to = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let row = build_row("ask-a", BUILDS[0], "build");
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let own = json!({"seat":desk(),"asks":[],"topics":[to]});
    bridge.doc_create(SEAT, own).await.unwrap();
    let topic = json!({"seat":to,"repo":"demo","issue":12,"bindings":[],"turns":[],"asks":[row]});
    bridge.doc_create(TOPIC, topic).await.unwrap();
    let note = builder_wrote(&h.p, &to, "ask-a", &row, "pass").await;
    amend(&h, "builder", &build_doc(BUILDS[0]), |record| {
        record["notify_parts"]["later"] = json!("field");
    })
    .await;
    let running = h.start().await;
    let place = reply_to(&h, &to, "builder", "built", "note.build", "ask-a", &note).await;
    h.ack(&place).await;
    assert_eq!(ids(&h.doc(TOPIC).await), json!([]));
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

/// The notes of the turns that started, in their order.
fn started(h: &H) -> Vec<String> {
    let events = h.events("evt.bridge.turn").into_iter();
    events
        .filter(|e| e.body["phase"] == "started")
        .map(|e| e.body["notes"][0]["id"].as_str().unwrap().to_owned())
        .collect()
}

/// A note about demo#12 to the seat `to`, from the coordinator.
async fn about_the_task(h: &H, to: &Value, id: &str) -> Place {
    let about = serde_json::from_value(task()).unwrap();
    let note = Draft::new("note.assign", json!({"text":id}))
        .id(id)
        .about(about);
    let to = serde_json::from_value(to.clone()).unwrap();
    let hub = h.p.connect("coordinator");
    hub.send_note_to(&to, note).await.unwrap().place
}

/// A control seat's inbox reads past the notes that wait, so the reply to the
/// seat's own wait, and to its topic's, is not held behind them (#2538). Each
/// then has its turn, in order.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_reply_reaches_a_control_seat_past_the_notes_that_wait() {
    let _tree = scope::shared(&contracts(), false);
    let parts = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    for to in [desk(), parts] {
        let case = to["kind"].clone();
        let mut h = H::new(json!([])).await;
        let row = build_row("ask-a", BUILDS[0], "build");
        let bridge = h.p.connect(&h.p.identity("bridge"));
        if to["kind"] == "control" {
            waiting(&h, json!([row])).await;
        } else {
            let own = json!({"seat":desk(),"asks":[],"topics":[to]});
            bridge.doc_create(SEAT, own).await.unwrap();
            let topic = json!({"seat":to,"repo":"demo","issue":12,"bindings":[],"turns":[],
                "asks":[row]});
            bridge.doc_create(TOPIC, topic).await.unwrap();
        }
        let running = h.start().await;
        h.state("waiting", None).await;
        let ids = ["held-1", "held-2", "held-3"];
        let mut held = Vec::new();
        for id in ids {
            held.push(about_the_task(&h, &to, id).await);
        }
        let note = builder_wrote(&h.p, &to, "ask-a", &row, "pass").await;
        let place = reply_to(&h, &to, "builder", "built", "note.build", "ask-a", &note).await;
        h.ack(&place).await;
        for place in &held {
            h.ack(place).await;
        }
        assert_eq!(
            started(&h),
            ["built", "held-1", "held-2", "held-3"],
            "{case}"
        );
        let runs: Vec<_> = h.roles.runs().iter().map(|r| format!("{r:?}")).collect();
        for (run, id) in runs.iter().skip(1).zip(ids) {
            assert!(run.contains(id), "{case}: {run}");
        }
        running.stop().await.unwrap();
        h.check();
    }
}

/// The closure of a topic's task passes the notes that wait behind the topic's
/// build. The topic ends with no turn of theirs: each is one drop.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_closure_passes_a_topics_notes_that_wait_and_they_drop() {
    let to = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let mut h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let own = json!({"seat":desk(),"asks":[],"topics":[to]});
    bridge.doc_create(SEAT, own).await.unwrap();
    let topic = json!({"seat":to,"repo":"demo","issue":12,"bindings":[],"turns":[],
        "asks":[build_row("ask-a", BUILDS[0], "build")]});
    bridge.doc_create(TOPIC, topic).await.unwrap();
    let running = h.start().await;
    h.state("waiting", None).await;
    let ids = ["held-1", "held-2", "held-3"];
    let mut held = Vec::new();
    for id in ids {
        held.push(about_the_task(&h, &to, id).await);
    }
    let about = serde_json::from_value(task()).unwrap();
    let note = Draft::new("note.closed", json!({})).id("over").about(about);
    let coordinator = h.p.connect("coordinator");
    let over = coordinator.send_note("desk", note).await.unwrap().place;
    h.ack(&over).await;
    for place in &held {
        h.ack(place).await;
    }
    assert!(h.roles.runs().is_empty());
    let notes = h.events("evt.bridge.note");
    for id in ids {
        let ends: Vec<_> = notes
            .iter()
            .filter(|m| m.body["note"] == id && m.body["state"] == "ended")
            .map(|m| m.body["end"].clone())
            .collect();
        assert_eq!(ends, ["drop"], "{id}");
    }
    running.stop().await.unwrap();
    h.check();
}

/// After a bridge that left notes of a control seat unsettled, the hub gives
/// them again only later. Until then a reply passes and no other note does, so
/// that they keep their order.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_control_seats_notes_given_before_a_restart_keep_their_order() {
    use futures::StreamExt;
    let mut h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let old = h.send("old").await;
    let mut inbox = bridge.control_inbox("control-desk", "desk").await.unwrap();
    let given = inbox.deliveries.next().await.unwrap().unwrap();
    given.nak(std::time::Duration::from_secs(60)).await.unwrap();
    drop(inbox);
    let new = h.send("new").await;
    let running = h.start().await;
    let closed = h.p.connect("coordinator");
    let note = Draft::new("note.closed", json!({"reason":"done"})).id("closed");
    let closed = closed.send_note("desk", note).await.unwrap().place;
    h.ack(&closed).await;
    assert_eq!(started(&h), ["closed"]);
    h.p.clock.advance(chrono::Duration::seconds(60));
    h.ack(&old).await;
    h.ack(&new).await;
    assert_eq!(started(&h), ["closed", "old", "new"]);
    running.stop().await.unwrap();
    h.check();
}

/// A custom build that does not compile ends its wait, also where the build
/// under test was replaced meanwhile: no test ran it, and no other reply comes.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_custom_compile_failure_ends_its_wait_after_its_artifact_was_replaced() {
    let mut h = H::new(json!([])).await;
    let (build, artifact) = (BUILDS[0], BUILDS[1]);
    let mut row = build_row("ask-a", build, "custom");
    row["purpose"] = json!("custom");
    row["for"] = json!(artifact);
    let older = build_row("ask-other", artifact, "build");
    builder_wrote(&h.p, &desk(), "ask-other", &older, "pass").await;
    let failed = builder_wrote(&h.p, &desk(), "ask-a", &row, "fail").await;
    amend(&h, "builder", &build_doc(build), |record| {
        record["for"] = json!(artifact);
        record["asked"]["request"]["body"]["test"] = json!({"steps":["unit"]});
    })
    .await;
    amend(&h, "builder", &build_doc(artifact), |record| {
        record["replaced"] = json!({"by":BUILDS[2],"override":"override-1"})
    })
    .await;
    waiting(&h, json!([row, held()])).await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let place = reply(&h, "builder", "of-a", "note.build", "ask-a", &failed).await;
    h.ack(&place).await;
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_fresh_build_of_a_reused_result_ends_the_wait_of_the_alias() {
    let mut h = H::new(json!([])).await;
    let (alias, source, fresh) = (BUILDS[0], BUILDS[1], BUILDS[2]);
    let row = build_row("ask-a", alias, "build");
    waiting(&h, json!([row, held()])).await;
    let old = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    let other = build_row("ask-other", source, "build");
    builder_wrote(&h.p, &desk(), "ask-other", &other, "pass").await;
    let reused = json!({"from":source,"host":"build-a","how":"pass"});
    amend(&h, "builder", &build_doc(alias), |a| a["reused"] = reused).await;
    // `fresh` on the alias: its request again, replacing the work it states.
    copy(&h, "builder", alias, fresh, |n| {
        n.as_object_mut().unwrap().remove("reused");
        n["replaces"] = json!(source);
    })
    .await;
    amend(&h, "builder", &build_doc(source), |s| {
        s["replaced"] = json!({"by":fresh,"override":"override-1"})
    })
    .await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let late = reply(&h, "builder", "of-alias", "note.build", "ask-a", &old).await;
    let mut new = old.clone();
    new["id"] = json!(fresh);
    let place = reply(&h, "builder", "of-fresh", "note.build", "ask-a", &new).await;
    h.ack(&place).await;
    assert!(!taken(&h, &late));
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    let runs = h.roles.runs();
    assert_eq!(runs[0]["request"]["notes"][0]["matched"]["ref"], fresh);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn two_finished_retries_of_a_stopped_build_leave_neither_current() {
    let mut h = H::new(json!([])).await;
    let (stopped, one, two) = (BUILDS[0], BUILDS[1], BUILDS[2]);
    let row = build_row("ask-a", stopped, "build");
    let probe = build_row("ask-p", "20261217-000000-eeeeee", "build");
    waiting(&h, json!([row, probe, held()])).await;
    let passed = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    for id in [one, two] {
        copy(&h, "builder", stopped, id, |_| {}).await;
    }
    amend(&h, "builder", &build_doc(stopped), |a| {
        a["status"] = json!("stopped")
    })
    .await;
    let probed = builder_wrote(&h.p, &desk(), "ask-p", &probe, "pass").await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let mut notes = Vec::new();
    for (note, id) in [("of-one", one), ("of-two", two)] {
        let mut body = passed.clone();
        body["id"] = json!(id);
        notes.push((
            reply(&h, "builder", note, "note.build", "ask-a", &body).await,
            body,
        ));
    }
    let after = reply(&h, "builder", "probe", "note.build", "ask-p", &probed).await;
    h.ack(&after).await;
    assert!(!taken(&h, &notes[0].0) && !taken(&h, &notes[1].0));
    assert_eq!(ids(&h.record().await), json!(["ask-a", "ask-held"]));
    // One of the two is replaced by the other, which is the current attempt.
    amend(&h, "builder", &build_doc(two), |b| {
        b["replaced"] = json!({"by":one,"override":"override-1"})
    })
    .await;
    let again = reply(&h, "builder", "wake", "note.build", "ask-a", &notes[0].1).await;
    h.ack(&notes[0].0).await;
    assert_eq!(ids(&h.record().await), json!(["ask-held"]));
    assert!(!taken(&h, &notes[1].0) && !taken(&h, &again));
    running.stop().await.unwrap();
    h.check();
}

/// Replaces the build after the reply is proven and the turn reserved in
/// `seat`, before the note is claimed. `task` is the reply's, which a note of
/// the seat's own turn names none of.
async fn replaced_under_a_proven_reply(seat: &str, task: Value) {
    let mut h = H::new(json!([])).await;
    let mut row = build_row("ask-a", BUILDS[0], "build");
    let mut about = json!({"ask":"ask-a","repo":"demo","issue":12});
    if task.is_null() {
        row.as_object_mut().unwrap().remove("task");
        about = json!({"ask":"ask-a"});
    }
    waiting(&h, json!([row])).await;
    let built = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let point = format!("wrote:{seat}");
    let mut gate = h.p.hub.gate(&point);
    let note = Draft::new("note.build", built)
        .id("of-a")
        .about(serde_json::from_value(about).unwrap());
    let builder = h.p.connect(&h.p.identity("builder"));
    let to = serde_json::from_value(desk()).unwrap();
    let place = builder.send_note_to(&to, note).await.unwrap().place;
    let claimed = |h: &H| {
        let writes = h.p.hub.writes();
        let last = writes.iter().rev().find(|w| w.name == seat);
        last.is_some_and(|w| w.value["turn"].get("claim").is_some())
    };
    loop {
        gate.reached().await;
        if claimed(&h) {
            break;
        }
        let next = h.p.hub.gate(&point);
        gate.open();
        gate = next;
    }
    amend(&h, "builder", &build_doc(BUILDS[0]), |b| {
        b["replaced"] = json!({"by":BUILDS[1],"override":"override-1"})
    })
    .await;
    gate.open();
    h.p.hub
        .until(|hub| {
            let writes = hub.writes();
            let last = writes.iter().rev().find(|w| w.name == seat);
            last.is_some_and(|w| w.value.get("turn").is_none())
        })
        .await;
    h.state("waiting", None).await;
    assert!(!taken(&h, &place));
    assert_eq!(ids(&h.record().await), json!(["ask-a"]));
    assert!(h.roles.runs().is_empty());
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_build_replaced_after_the_proof_is_not_claimed() {
    replaced_under_a_proven_reply(TOPIC, task()).await;
    replaced_under_a_proven_reply(SEAT, Value::Null).await;
}

/// The seat's older build wait and its topic's own, for one task: each reply
/// passes to its wait, whichever comes first.
async fn both_waits_of_one_task(typed_first: bool) {
    let mut h = H::new(json!([])).await;
    let parts = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let older = build_row("ask-old", BUILDS[0], "build");
    let typed = build_row("ask-new", BUILDS[1], "build");
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge
        .doc_create(SEAT, json!({"seat":desk(),"asks":[older],"topics":[parts]}))
        .await
        .unwrap();
    bridge
        .doc_create(
            TOPIC,
            json!({"seat":parts,"repo":"demo","issue":12,"bindings":[],"turns":[],
                "asks":[typed]}),
        )
        .await
        .unwrap();
    let first = builder_wrote(&h.p, &desk(), "ask-old", &older, "pass").await;
    let second = builder_wrote(&h.p, &parts, "ask-new", &typed, "pass").await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let mut replies = [
        (desk(), "of-old", "ask-old", first),
        (parts.clone(), "of-new", "ask-new", second),
    ];
    if typed_first {
        replies.reverse();
    }
    let builder = h.p.connect(&h.p.identity("builder"));
    for (to, id, ask, body) in replies {
        let about = json!({"repo":"demo","issue":12,"ask":ask});
        let note = Draft::new("note.build", body)
            .id(id)
            .about(serde_json::from_value(about).unwrap());
        let to = serde_json::from_value(to).unwrap();
        let place = builder.send_note_to(&to, note).await.unwrap().place;
        h.ack(&place).await;
    }
    assert_eq!(ids(&h.record().await), json!([]), "{typed_first}");
    assert_eq!(h.doc(TOPIC).await["asks"], json!([]), "{typed_first}");
    assert_eq!(h.roles.runs().len(), 2, "{typed_first}");
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_older_wait_and_a_topics_wait_of_one_task_hold_neither_reply() {
    both_waits_of_one_task(false).await;
    both_waits_of_one_task(true).await;
}

/// `h`, with the contracts as they are once the builder and the tester run on each host.
fn cut_over(h: &mut H) {
    let tree = scope::shared(&contracts(), true);
    h.opts.tree = Some(tree.path());
    h.trees.push(tree);
}

#[tokio::test(start_paused = true)]
async fn a_reply_admitted_from_a_bare_sender_ends_its_wait_after_the_cutover() {
    let _trees = [false, true].map(|per_host| scope::shared(&contracts(), per_host));
    for case in ["build", "release", "direct"] {
        let mut h = H::new(json!([])).await;
        let run = "20261217-020000-000001";
        let (from, kind, row, body) = match case {
            "build" => {
                let row = build_row("ask-a", BUILDS[0], "build");
                let body = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
                ("builder", "note.build", row, body)
            }
            "release" => {
                let mut row = build_row("ask-a", BUILDS[0], "release");
                row["purpose"] = json!("ready");
                row.as_object_mut().unwrap().remove("head");
                let mut body = ready_pass(&h)["body"].clone();
                body["build"] = json!(BUILDS[0]);
                tester_wrote(&h.p, &desk(), "ask-a", &body).await;
                ("tester", "note.test", row, body)
            }
            _ => {
                let mut row = json!({"kind":"test","id":"ask-a","task":task(),"ref":run,
                    "of_build":BUILDS[0],"expected":"custom",
                    "request":{"about":{"repo":"demo","issue":12,"ask":"ask-a"},
                        "body":{"repo":"demo","id":run,"kind":"custom","build":BUILDS[0],
                            "steps":["unit"]}}});
                let body = direct_wrote(&h.p, &desk(), &row).await;
                row.as_object_mut().unwrap().remove("request");
                ("tester", "note.test", row, body)
            }
        };
        waiting(&h, json!([row, held()])).await;
        let running = h.start().await;
        h.state("waiting", None).await;
        // The bridge stops with the note claimed and the wait not yet retired:
        // at the topic's first write after the claim.
        let point = format!("put:{TOPIC}");
        let mut gate = h.p.hub.gate(&point);
        let place = reply(&h, from, "of-a", kind, "ask-a", &body).await;
        loop {
            gate.reached().await;
            if h.p.hub.writes().iter().any(|w| w.name == NOTE) {
                break;
            }
            let next = h.p.hub.gate(&point);
            gate.open();
            gate = next;
        }
        running.stop().await.unwrap();
        gate.open();
        assert_eq!(ids(&h.record().await), json!(["ask-a", "ask-held"]));
        cut_over(&mut h);
        let running = h.start().await;
        h.ack(&place).await;
        h.p.hub
            .until(|hub| {
                let writes = hub.writes();
                let last = writes.iter().rev().find(|w| w.name == SEAT);
                last.is_some_and(|w| ids(&w.value) == json!(["ask-held"]))
            })
            .await;
        assert_eq!(stated(&h, "of-a"), "ask-a", "{case}");
        assert!(h.roles.runs().len() <= 1, "{case}");
        running.stop().await.unwrap();
        h.check();
    }
}

/// Per host, a reply is from the host of the work that it states.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_per_host_reply_is_taken_from_the_host_of_its_work() {
    let _trees = [false, true].map(|per_host| scope::shared(&contracts(), per_host));
    for case in ["build", "release", "direct"] {
        let mut h = H::new(json!([])).await;
        cut_over(&mut h);
        for unit in ["builder", "tester"] {
            h.p.hub.unit(unit, unit, true);
        }
        let run = "20261217-020000-000001";
        let (unit, host, kind, row, body) = match case {
            "build" => {
                let row = build_row("ask-a", BUILDS[0], "build");
                let body = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
                ("builder", "build-a", "note.build", row, body)
            }
            "release" => {
                let mut row = build_row("ask-a", BUILDS[0], "release");
                row["purpose"] = json!("ready");
                row.as_object_mut().unwrap().remove("head");
                let mut body = ready_pass(&h)["body"].clone();
                body["build"] = json!(BUILDS[0]);
                tester_wrote(&h.p, &desk(), "ask-a", &body).await;
                ("tester", "tester-a", "note.test", row, body)
            }
            _ => {
                let mut row = json!({"kind":"test","id":"ask-a","task":task(),"ref":run,
                    "of_build":BUILDS[0],"expected":"custom",
                    "request":{"about":{"repo":"demo","issue":12,"ask":"ask-a"},
                        "body":{"repo":"demo","id":run,"kind":"custom","build":BUILDS[0],
                            "steps":["unit"]}}});
                let body = direct_wrote(&h.p, &desk(), &row).await;
                row.as_object_mut().unwrap().remove("request");
                ("tester", "tester-a", "note.test", row, body)
            }
        };
        waiting(&h, json!([row, held()])).await;
        let running = h.start().await;
        h.state("waiting", None).await;
        let about = json!({"repo":"demo","issue":12,"ask":"ask-a","head":body["head"]});
        let mut places = Vec::new();
        for (id, sender) in [("other-host", "other"), ("of-a", host)] {
            let note = Draft::new(kind, body.clone())
                .id(id)
                .about(serde_json::from_value(about.clone()).unwrap());
            let hub = h.p.connect(&format!("{unit}.{sender}"));
            let to = serde_json::from_value(desk()).unwrap();
            places.push(hub.send_note_to(&to, note).await.unwrap().place);
        }
        h.ack(&places[1]).await;
        assert!(!taken(&h, &places[0]), "{case}");
        assert_eq!(ids(&h.record().await), json!(["ask-held"]), "{case}");
        // The turn's events call an identity with a host by its unit.
        let turns = h.events("evt.bridge.turn");
        assert_eq!(turns[0].body["notes"][0]["from"], unit, "{case}");
        running.stop().await.unwrap();
        h.check();
    }
}

const NOTE: &str = "doc.bridge.note.of-a";

/// Admits one reply to a seat's own ask, which its task's topic takes. The
/// bridge stops at the `n`th `point` of `name` from the send on. Returns how
/// many updates the seat's and the topic's documents took.
async fn admitted_with_a_stop(stop: Option<(&str, &str, usize)>) -> [usize; 2] {
    let mut h = H::new(json!([])).await;
    let row = build_row("ask-a", BUILDS[0], "build");
    waiting(&h, json!([row, question()])).await;
    let built = builder_wrote(&h.p, &desk(), "ask-a", &row, "pass").await;
    let running = h.start().await;
    h.state("waiting", None).await;
    let count = |h: &H, name: &str| {
        let writes = h.p.hub.writes();
        writes.iter().filter(|w| w.name == name).count()
    };
    let before = count(&h, SEAT);
    let point = stop.map(|(point, name, _)| format!("{point}:{name}"));
    let mut gate = point.as_ref().map(|point| h.p.hub.gate(point));
    let place = reply(&h, "builder", "of-a", "note.build", "ask-a", &built).await;
    let running = match stop {
        None => running,
        Some((_, _, n)) => {
            let mut at = gate.take().unwrap();
            for _ in 0..n {
                at.reached().await;
                let next = h.p.hub.gate(point.as_ref().unwrap());
                at.open();
                at = next;
            }
            at.reached().await;
            running.stop().await.unwrap();
            at.open();
            h.start().await
        }
    };
    h.ack(&place).await;
    h.p.hub
        .until(|hub| {
            let writes = hub.writes();
            let last = |name| writes.iter().rev().find(|w| w.name == name);
            let idle = |name| last(name).is_some_and(|w| w.value.get("turn").is_none());
            idle(TOPIC) && last(SEAT).is_some_and(|w| ids(&w.value) == json!(["q-0123abcd"]))
        })
        .await;
    assert_eq!(h.doc(NOTE).await["end"]["kind"], "turn", "{stop:?}");
    let runs = h.roles.runs();
    assert!(runs.len() <= 1, "{stop:?} {runs:#?}");
    if let Some(run) = runs.first() {
        let note = &run["request"]["notes"][0];
        assert_eq!(note["matched"]["id"], "ask-a", "{stop:?}");
    }
    assert_eq!(stated(&h, "of-a"), "ask-a", "{stop:?}");
    // The topic's first write creates it.
    let updates = [count(&h, SEAT) - before, count(&h, TOPIC) - 1];
    running.stop().await.unwrap();
    h.check();
    updates
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_reply_ends_its_wait_once_wherever_the_bridge_stops() {
    let _tree = scope::shared(&contracts(), false);
    let [seat, topic] = admitted_with_a_stop(None).await;
    assert!(seat > 1 && topic > 1, "{seat} {topic}");
    for (name, updates) in [(SEAT, seat), (TOPIC, topic)] {
        for n in 0..updates {
            for point in ["put", "wrote"] {
                admitted_with_a_stop(Some((point, name, n))).await;
            }
        }
    }
}

/// A `note.answer` with `closed: true` and no `by` ends a waiting `question` ask
/// and starts a turn (#4731, #5359).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_closed_without_an_answer_note_ends_a_question_wait_and_starts_a_turn() {
    let _tree = scope::shared(&contracts(), false);
    let parts = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    for to in [desk(), parts] {
        let case = to["kind"].clone();
        let mut h = H::new(json!([])).await;
        let other = json!({"kind":"question","id":"q-fedcba98","task":task()});
        let ask = json!({"kind":"question","id":"q-feedf00d","task":task()});
        let (seat, doc) = if to["kind"] == "control" {
            waiting(&h, json!([other, ask])).await;
            ("desk", SEAT)
        } else {
            let bridge = h.p.connect(&h.p.identity("bridge"));
            let own = json!({"seat":desk(),"asks":[],"topics":[to]});
            bridge.doc_create(SEAT, own).await.unwrap();
            let topic = json!({"seat":to,"repo":"demo","issue":12,"bindings":[],"turns":[],
                "asks":[other, ask]});
            bridge.doc_create(TOPIC, topic).await.unwrap();
            ("topic.desk.demo.12", TOPIC)
        };
        let running = h.start().await;
        h.state("idle", None).await;
        let (examples, _) = h.p.contracts.examples("note.answer.v1").unwrap();
        let answer = examples
            .into_iter()
            .find(|e| e.file.ends_with("closed-without-an-answer.json"))
            .unwrap()
            .value;
        assert_eq!(answer["env"]["about"]["ask"], "q-feedf00d", "{case}");
        assert_eq!(answer["body"]["closed"], true, "{case}");
        assert!(answer["body"].get("by").is_none(), "{case}");
        h.p.seat = seat.into();
        let (id, place) = h.p.give(&answer, false).unwrap();
        h.ack(&place).await;
        assert_eq!(h.doc(doc).await["asks"], json!([other]), "{case}");
        let runs = h.roles.runs();
        assert_eq!(runs.len(), 1, "{case}");
        let delivered = &runs[0]["request"]["notes"][0]["note"];
        assert_eq!(delivered["env"]["id"], id, "{case}");
        assert_eq!(delivered["env"]["kind"], "note.answer", "{case}");
        assert_eq!(delivered["env"]["sender"], "owner", "{case}");
        assert_eq!(delivered["env"]["about"], answer["env"]["about"], "{case}");
        assert_eq!(delivered["body"], answer["body"], "{case}");
        running.stop().await.unwrap();
        h.check();
    }
}
