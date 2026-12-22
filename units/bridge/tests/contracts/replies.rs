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
        "sender":p.identity("bridge"),"about":task,"role":"implementor",
        "reply":"_INBOX.bridge.host-a.ask","until":"20261217T000500Z"});
    address(&mut env, to, "seat", "seat_parts");
    let mut record = summary.clone();
    record["purpose"] = json!(purpose);
    record["unit"] = json!("demo");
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
    let mut env = json!({"id":ask,"kind":"req.tester.run","v":1,"time":"20261217T000000Z",
        "sender":p.identity("bridge"),"about":request["about"],"role":"designer",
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

async fn waiting(h: &H, asks: Value) {
    h.p.connect(&h.p.identity("bridge"))
        .doc_create(SEAT, json!({"seat":desk(),"asks":asks}))
        .await
        .unwrap();
}

/// Sends `body` to the seat desk as the `kind` note of `from` that answers `ask`.
async fn reply(h: &H, from: &str, id: &str, kind: &str, ask: &str, body: &Value) -> Place {
    let about = serde_json::from_value(json!({"repo":"demo","issue":12,"ask":ask})).unwrap();
    let note = Draft::new(kind, body.clone()).id(id).about(about);
    let hub = h.p.connect(&h.p.identity(from));
    let to = serde_json::from_value(desk()).unwrap();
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

#[tokio::test(start_paused = true)]
async fn only_the_proven_reply_of_a_wait_ends_it_once() {
    let mut h = H::new(json!([])).await;
    let a = build_row("ask-a", BUILDS[0], "build");
    let b = build_row("ask-b", BUILDS[1], "build");
    waiting(&h, json!([a, b, question()])).await;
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
    assert_eq!(ids(&h.record().await), json!(["ask-a", "q-0123abcd"]));
    let a_note = reply(&h, "builder", "of-a", "note.build", "ask-a", &first).await;
    h.ack(&a_note).await;
    assert_eq!(ids(&h.record().await), json!(["q-0123abcd"]));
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

#[tokio::test(start_paused = true)]
async fn a_delayed_note_of_a_replaced_build_leaves_the_wait_for_its_successor() {
    let mut h = H::new(json!([])).await;
    let row = build_row("ask-a", BUILDS[0], "build");
    waiting(&h, json!([row, question()])).await;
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
    assert_eq!(ids(&h.record().await), json!(["q-0123abcd"]));
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["request"]["notes"][0]["matched"]["ref"], BUILDS[1]);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_build_that_awaits_its_tests_keeps_the_wait_over_a_restart() {
    let mut h = H::new(json!([])).await;
    let mut row = build_row("ask-a", BUILDS[0], "release");
    row["purpose"] = json!("ready");
    row["head"] = json!("0e9d8c7b6a5f4e3d2c1b0a99887766554433221f");
    waiting(&h, json!([row, question()])).await;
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
    assert_eq!(ids(&h.record().await), json!(["q-0123abcd"]));
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

/// The bad examples of doc.tester.run.v2 that v1 takes: each names a target
/// too many, so it proves nothing.
#[tokio::test(start_paused = true)]
async fn a_tester_record_with_a_target_too_many_proves_nothing() {
    let mut h = H::new(json!([])).await;
    let mut row = build_row("ask-a", BUILDS[0], "release");
    row.as_object_mut().unwrap().remove("purpose");
    row.as_object_mut().unwrap().remove("head");
    waiting(&h, json!([row, question()])).await;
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
    assert_eq!(ids(&h.record().await), json!(["q-0123abcd"]));
    running.stop().await.unwrap();
    h.check();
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

#[tokio::test(start_paused = true)]
async fn a_reply_ends_its_wait_once_wherever_the_bridge_stops() {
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
