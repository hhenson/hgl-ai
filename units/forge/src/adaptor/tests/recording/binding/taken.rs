//! Which Ready is taken: by the worker's binding and the repository's row, with
//! no task in the settings (#3610).
use super::skip::fault::FailReads;
use super::*;
use hgl_ai_kit::{Level, hub::Seat};

const WORKER: &str = "doc.bridge.seat.worker.impl.demo.12";

/// A Ready of a task of `demo`, by its worker on this host.
pub(super) fn ready(ingress: &Ingress, id: &str, issue: u64, branch: &str, host: &str) -> Message {
    let (env, body) = Draft::new(ready::SUBJECT, json!({"text":"Ready","branch":branch}))
        .id(id)
        .about(About {
            repo: Some("demo".into()),
            issue: Some(issue),
            head: Some(HEAD.into()),
            ..Default::default()
        })
        .from_parts(worker("demo", issue), "implementor")
        .stamp(&format!("bridge.{host}"), ingress.hub.clock().as_ref());
    let place = Place::new("EVT", 1);
    Message { env, body, place }
}

pub(super) async fn record(bus: &MemoryHub, change: impl FnOnce(&mut Value)) {
    let bridge = bus.connect("bridge.host-a");
    let mut doc = bridge.doc_get(WORKER).await.unwrap().unwrap();
    change(&mut doc.value);
    let written = bridge.doc_update(WORKER, doc.value, doc.revision).await;
    written.unwrap();
}

fn refused(outcome: Handled) -> String {
    match outcome {
        Handled::Refused(why) => why,
        other => panic!("not refused: {other:?}"),
    }
}

fn health(ingress: &Ingress) -> hgl_ai_kit::Check {
    let checks = ready::checks(ingress, ingress.hub.as_ref());
    checks.now_or_never().unwrap().pop().unwrap()
}

/// The second task, in another unit.
fn second(f: &mut Forge) {
    f.task = Task {
        issue: 13,
        branch: "tasks/demo-13",
        pr: 41,
    };
    f.issue = json!({"number":13,"state":"open","labels":[{"name":"unit:other"}]});
    f.path = "units/other/src/lib.rs";
}

#[tokio::test(start_paused = true)]
async fn two_tasks_in_two_units_each_get_their_pull_request_by_one_row() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    bind(&bus, "demo", 13, "host-b").await;
    let hub = ingress.hub.as_ref();
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert_eq!(ready::handle(&ingress, hub, &first).await, Handled::Done);
    second(&mut state.lock().unwrap());
    let other = ready(&ingress, "second", 13, "tasks/demo-13", "host-b");
    assert_eq!(ready::handle(&ingress, hub, &other).await, Handled::Done);
    assert!(hub.doc_keys("doc.forge.retry.").await.unwrap().is_empty());
    assert_eq!(state.lock().unwrap().posts, 2);
    let bound = bus.stored().into_iter().map(|m| m.decode().unwrap());
    let bound = bound.filter(|m| m.body["whole"] == true).map(|m| {
        let about = m.env.about.unwrap();
        (about.issue, about.pr, m.body["files"][0].clone())
    });
    assert_eq!(
        bound.collect::<Vec<_>>(),
        [
            (Some(12), Some(40), json!("units/demo/src/lib.rs")),
            (Some(13), Some(41), json!("units/other/src/lib.rs"))
        ]
    );
    assert_eq!(health(&ingress).level, Level::Ok);
}

#[tokio::test(start_paused = true)]
async fn each_refusal_says_its_own_reason_and_health_shows_it() {
    for (case, cause, to, reason) in [
        (
            "no document",
            "unbound",
            "operator",
            "impl-demo#12 has no binding",
        ),
        (
            "another host",
            "unbound",
            "operator",
            "was never bound on host-c, which sent the Ready: it is bound on host-a",
        ),
        (
            "void",
            "unbound",
            "operator",
            "has only a void binding on host-a, which sent the Ready: it is bound on host-b",
        ),
        (
            "voided",
            "unbound",
            "operator",
            "has only a void binding on host-a, which sent the Ready: it is bound on no host",
        ),
        (
            "cleared",
            "unbound",
            "operator",
            "was cleared with its task",
        ),
        (
            "no label",
            "no-scope",
            "operator",
            "no label of demo#12 (ready, unit) has a scope in [[forge.ready]]",
        ),
        (
            "outside",
            "outside",
            "worker",
            "units/other/x is outside units/demo/",
        ),
        (
            "other task",
            "branch",
            "operator",
            "branch tasks/demo-13 is task #13's",
        ),
        (
            "main",
            "branch",
            "operator",
            "branch main is the main branch",
        ),
        (
            "no branch",
            "branch",
            "operator",
            "names no branch, and the task has none yet",
        ),
        (
            "no worker",
            "unbound",
            "operator",
            "seat_parts do not name impl-demo#12",
        ),
        (
            "reviewer",
            "unbound",
            "operator",
            "seat_parts do not name impl-demo#12",
        ),
        (
            "no row",
            "not-served",
            "operator",
            "elsewhere has no [[forge.ready]] row",
        ),
        ("closed", "closed", "operator", "demo#12 is not open"),
        (
            "moved",
            "moved",
            "worker",
            "is at cccccccccccccccccccccccccccccccccccccccc, not at",
        ),
        ("empty", "comparison", "worker", "nothing differs between"),
        (
            "not whole",
            "comparison",
            "operator",
            "cannot prove a whole Ready comparison",
        ),
        (
            "rejected",
            "forge",
            "operator",
            "forge rejected PR creation (HTTP 422)",
        ),
        (
            "other writer",
            "forge",
            "operator",
            "token is not of the writer 7",
        ),
        (
            "foreign",
            "branch",
            "operator",
            "which the adaptor did not make",
        ),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let hub = ingress.hub.as_ref();
        let mut posts = 0;
        if case == "other task" {
            bind(&bus, "demo", 13, "host-a").await;
            second(&mut state.lock().unwrap());
            let other = ready(&ingress, "second", 13, "tasks/demo-13", "host-a");
            assert_eq!(ready::handle(&ingress, hub, &other).await, Handled::Done);
            posts = 1;
        }
        let mut msg = ready(&ingress, "blocked", 12, BRANCH, "host-a");
        let void = json!([{"number":1,"host":"host-a","void":true},{"number":2,"host":"host-b"}]);
        match case {
            "no document" => {
                let bridge = bus.connect("bridge.host-a");
                let doc = bridge.doc_get(WORKER).await.unwrap().unwrap();
                bridge.doc_delete(WORKER, doc.revision).await.unwrap();
            }
            "another host" => msg.env.sender = "bridge.host-c".into(),
            "void" => record(&bus, |doc| doc["bindings"] = void).await,
            "voided" => record(&bus, |doc| doc["voided"] = json!([1])).await,
            "cleared" => record(&bus, |doc| doc["cleared"] = json!(true)).await,
            "no label" => {
                let labels = json!([{"name":"ready"},{"name":"unit"}]);
                state.lock().unwrap().issue["labels"] = labels;
            }
            "outside" => state.lock().unwrap().path = "units/other/x",
            "other task" => msg.body["branch"] = json!("tasks/demo-13"),
            "main" => msg.body["branch"] = json!("main"),
            "no branch" => msg.body = json!({"text":"Ready"}),
            "no worker" => {
                msg.env.seat_parts = None;
                msg.env.seat = Some("seat-a".into());
            }
            "reviewer" => {
                let review = Seat::Worker {
                    role: "review".into(),
                    repo: "demo".into(),
                    issue: 12,
                };
                msg.env.seat_parts = Some(review.into());
            }
            "no row" => msg.env.about.as_mut().unwrap().repo = Some("elsewhere".into()),
            "closed" => state.lock().unwrap().issue["state"] = json!("closed"),
            "empty" => state.lock().unwrap().path = "",
            "not whole" => state.lock().unwrap().criss_cross = true,
            "rejected" => {
                state.lock().unwrap().rejected = Some(Ok(Reply::new(422, "")));
                posts = 1;
            }
            "other writer" => state.lock().unwrap().actor = 8,
            "foreign" => state.lock().unwrap().pulls.push(pull(40, BRANCH)),
            _ => state.lock().unwrap().head = NEXT,
        }
        let why = refused(ready::handle(&ingress, hub, &msg).await);
        assert!(why.contains(reason), "{case}: {why}");
        let shown = health(&ingress);
        assert_eq!((shown.name.as_str(), shown.level), ("ready", Level::Warn));
        assert!(shown.detail.contains(reason), "{case}: {}", shown.detail);
        assert_eq!(state.lock().unwrap().posts, posts, "{case}");
        assert!(hub.doc_keys("doc.forge.retry.").await.unwrap().is_empty());
        let events = refused::events(&bus);
        assert_eq!(events.len(), 1, "{case}");
        let mut body = json!({"ready":"blocked","cause":cause,"to":to,"line":why});
        if case == "outside" {
            body["paths"] = json!(["units/other/x"]);
        }
        assert_eq!(events[0].body, body, "{case}");
        assert_eq!(events[0].env.about, msg.env.about, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_earlier_binding_of_a_moved_task_counts_as_the_present_one_does() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    record(&bus, |doc| {
        doc["bindings"] = json!([{"number":1,"host":"host-a"},{"number":2,"host":"host-b"}]);
    })
    .await;
    for host in ["host-a", "host-b"] {
        let msg = ready(&ingress, host, 12, BRANCH, host);
        assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    }
}

#[tokio::test(start_paused = true)]
async fn of_two_tasks_that_name_one_branch_at_one_time_only_one_claims_it() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    bind(&bus, "demo", 13, "host-a").await;
    let key = |issue: u64| {
        format!(
            "doc.forge.binding.{}",
            crate::fact::digest(&("demo", issue))
        )
    };
    let claimed = bus.gate(&format!("wrote:{}", key(12)));
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    let second = ready(&ingress, "second", 13, BRANCH, "host-a");
    let meanwhile = async {
        // The first task has no answer from the hub yet.
        claimed.reached().await;
        let why = refused(apply(&ingress, &second).await);
        claimed.open();
        why
    };
    let (outcome, why) = tokio::join!(apply(&ingress, &first), meanwhile);
    assert_eq!(outcome, Handled::Done);
    assert!(why.contains("branch tasks/demo-12 is task #12's"), "{why}");
    let saved = ingress.hub.doc_get(&key(13)).await.unwrap();
    assert!(saved.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_hub_that_cannot_be_read_refuses_nothing() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let away = FailReads::new(ingress.hub.clone());
    away.reads.lock().unwrap().push_back(WORKER.into());
    let msg = ready(&ingress, "waits", 12, BRANCH, "host-a");
    assert_eq!(ready::handle(&ingress, &away, &msg).await, Handled::Done);
    let queued = away.doc_keys("doc.forge.retry.").await.unwrap();
    assert_eq!((queued.len(), state.lock().unwrap().posts), (1, 0));
    // Nor does a record that is not readable.
    record(&bus, |doc| doc["bindings"] = json!("host-a")).await;
    let outcome = apply(&ingress, &msg).await;
    assert!(
        matches!(&outcome, Handled::Stuck(why) if why.contains("impl-demo#12 is not readable"))
    );
    assert_eq!(health(&ingress).level, Level::Ok);
    record(&bus, |doc| {
        doc["bindings"] = json!([{"number":1,"host":"host-a"}])
    })
    .await;
    assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_repeat_of_a_published_ready_is_done_also_after_its_task_ended() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let msg = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    let events = bus.stored().len();
    record(&bus, |doc| doc["cleared"] = json!(true)).await;
    assert_eq!(apply(&start(&bus, &state), &msg).await, Handled::Done);
    let new = ready(&ingress, "new", 12, BRANCH, "host-a");
    assert!(refused(apply(&ingress, &new).await).contains("cleared"));
    assert_eq!(bus.stored().len(), events);
}

// The adaptor stops between the publication and the settlement, and the settings
// change before the Ready comes again (#3652).
#[tokio::test(start_paused = true)]
async fn a_published_ready_is_not_refused_after_the_settings_changed() {
    for case in ["no row", "no repository", "writer", "main"] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let msg = ready(&ingress, "first", 12, BRANCH, "host-a");
        assert_eq!(apply(&ingress, &msg).await, Handled::Done);
        let events = bus.stored().len();
        let mut ingress = start(&bus, &state);
        let changed = Arc::get_mut(&mut ingress).unwrap();
        match case {
            "no row" => changed.rows = rows(&[]),
            "no repository" => changed.repos.clear(),
            "writer" => changed.rows = table(vec![json!({"repo":"demo","writer_id":8})]),
            _ => changed.main_branch = "trunk".into(),
        }
        let hub = ingress.hub.as_ref();
        assert_eq!(
            ready::handle(&ingress, hub, &msg).await,
            Handled::Done,
            "{case}"
        );
        assert_eq!(bus.stored().len(), events, "{case}");
        assert!(hub.doc_keys("doc.forge.refused.").await.unwrap().is_empty());
        assert_eq!(health(&ingress).level, Level::Ok, "{case}");
        // One that is not published has no such right.
        let new = ready(&ingress, "new", 12, BRANCH, "host-a");
        refused(ready::handle(&ingress, hub, &new).await);
        assert_eq!(refused::events(&bus)[0].body["cause"], "not-served");
    }
}

#[tokio::test(start_paused = true)]
async fn a_scope_added_to_the_file_is_used_with_no_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let write = |rows: &str| {
        let text = format!(
            "[forge]\nurl='http://127.0.0.1:1/x'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
             api_base='https://forge.example'\nowner='o'\nrepositories=['demo']\nmain_branch='main'\n\
             review_bot=''\n[forge.hub]\nurl='nats://h'\ncredential='c'\n{rows}"
        );
        std::fs::write(&file, text).unwrap();
    };
    let kit = "[[forge.ready]]\nrepo='demo'\nwriter_id=7\n\
        [[forge.ready.scope]]\nlabel='unit:kit'\npaths=['kit/']\n";
    let demo = "[[forge.ready.scope]]\nlabel='unit:demo'\npaths=['units/demo/']\n";
    write(kit);
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let mut ingress = start(&bus, &state);
    let service = Arc::get_mut(&mut ingress).unwrap();
    service.rows = ready::Rows::new(Default::default(), Some(file.clone()));
    let figures = RefusedFigures::default();
    service.refusals = ready::Refusals::new(figures, Some(file.clone()));
    let hub = ingress.hub.as_ref();
    let msg = ready(&ingress, "first", 12, BRANCH, "host-a");
    let why = refused(ready::handle(&ingress, hub, &msg).await);
    assert!(why.contains("(unit:demo) has a scope"), "{why}");

    // A file that is not valid leaves the last good rows in force, and health
    // says so.
    for (id, bad) in [
        ("second", "[[forge.ready]]\nrepo='demo'\nissue=12\n"),
        ("third", "[[forge.ready]]\nrepo='demo'\nwriter_id=0\n"),
    ] {
        write(bad);
        let msg = ready(&ingress, id, 12, BRANCH, "host-a");
        let why = refused(ready::handle(&ingress, hub, &msg).await);
        assert!(why.contains("(unit:demo) has a scope"), "{why}");
        let shown = health(&ingress);
        let good = "1 repositories, shown 5, quoted 300, as last read: ";
        assert!(shown.detail.starts_with(good), "{}", shown.detail);
    }

    write(&format!("{kit}[forge.refused]\nquoted=4\n"));
    let msg = ready(&ingress, "cut", 12, BRANCH, "host-a");
    let why = refused(ready::handle(&ingress, hub, &msg).await);
    assert!(why.contains("(unit…) has a scope"), "{why}");

    write(&format!("{kit}{demo}[forge.refused]\nshown=1\n"));
    let msg = ready(&ingress, "fourth", 12, BRANCH, "host-a");
    assert_eq!(ready::handle(&ingress, hub, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
    // The refusal went with the Ready that was taken.
    let shown = health(&ingress);
    assert_eq!(shown.level, Level::Ok);
    assert_eq!(shown.detail, "1 repositories, shown 1, quoted 300");
    for issue in [21, 22] {
        let other = ready(&ingress, &format!("other-{issue}"), issue, BRANCH, "host-a");
        refused(ready::handle(&ingress, hub, &other).await);
    }
    let detail = health(&ingress).detail;
    assert!(
        detail.contains("demo#22") && !detail.contains("demo#21"),
        "{detail}"
    );
}

/// As [`ready`], from this role at this worker seat of task 12.
pub(super) fn sent_by(ingress: &Ingress, id: &str, role: &str, seat: &str) -> Message {
    let mut msg = ready(ingress, id, 12, BRANCH, "host-a");
    msg.env.role = Some(role.into());
    msg.env.seat_parts = Some(seat_of(seat).into());
    msg
}

fn seat_of(role: &str) -> Seat {
    Seat::Worker {
        role: role.into(),
        repo: "demo".into(),
        issue: 12,
    }
}

/// The bridge binds the task's pin updater, which has no login.
pub(super) async fn bind_pin(bus: &MemoryHub) {
    let seat = seat_of("pin");
    let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
    let doc = json!({"seat":seat,"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":"host-a"}]});
    let bridge = bus.connect("bridge.host-a");
    bridge.doc_create(&key, doc).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_pin_updaters_ready_is_taken_by_its_own_binding() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();
    // The implementor's binding on this host does not speak for it.
    let early = sent_by(&ingress, "early", "pin-updater", "pin");
    let why = refused(ready::handle(&ingress, hub, &early).await);
    assert!(why.contains("pin-demo#12 has no binding"), "{why}");
    bind_pin(&bus).await;
    // Nor does that one's end stop it.
    record(&bus, |doc| doc["cleared"] = json!(true)).await;
    let msg = sent_by(&ingress, "pin", "pin-updater", "pin");
    assert_eq!(ready::handle(&ingress, hub, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
    let implementor = ready(&ingress, "impl", 12, BRANCH, "host-a");
    let why = refused(ready::handle(&ingress, hub, &implementor).await);
    assert!(why.contains("impl-demo#12 was cleared"), "{why}");
}

#[tokio::test(start_paused = true)]
async fn a_role_and_a_seat_that_do_not_belong_together_are_refused() {
    for (role, seat, reason) in [
        ("pin-updater", "impl", "do not name pin-demo#12"),
        ("implementor", "pin", "do not name impl-demo#12"),
        (
            "reviewer",
            "pin",
            "not from an implementor or a pin updater",
        ),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        bind_pin(&bus).await;
        let msg = sent_by(&ingress, "mixed", role, seat);
        let why = refused(ready::handle(&ingress, ingress.hub.as_ref(), &msg).await);
        assert!(why.contains(reason), "{role} at {seat}: {why}");
        assert_eq!(state.lock().unwrap().posts, 0);
        assert_eq!(refused::events(&bus)[0].body["cause"], "unbound");
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_ready_keeps_the_worker_that_sent_it() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    bind_pin(&bus).await;
    for (id, role, seat) in [
        ("pin", "pin-updater", "pin"),
        ("impl", "implementor", "impl"),
    ] {
        let away = FailReads::new(ingress.hub.clone());
        let key = format!("doc.bridge.seat.worker.{seat}.demo.12");
        away.reads.lock().unwrap().push_back(key);
        let msg = sent_by(&ingress, id, role, seat);
        assert_eq!(ready::handle(&ingress, &away, &msg).await, Handled::Done);
    }
    let mut slots = ingress.hub.doc_keys("doc.forge.retry.").await.unwrap();
    slots.sort();
    let mut kept = Vec::new();
    for slot in &slots {
        let work = ingress.hub.doc_get(slot).await.unwrap().unwrap().value;
        kept.push(json!([work["id"], work["worker"], work["mendable"]]));
    }
    assert_eq!(
        kept,
        // The bridge mends the implementor's only.
        [json!(["pin", "pin", null]), json!(["impl", "impl", true])]
    );
}

#[tokio::test(start_paused = true)]
async fn a_worker_seat_record_in_v3_format_is_read() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let dir = contracts();
    let file = "bridge/doc.bridge.seat.v3.examples/ok/end-refused.json";
    let raw = std::fs::read(dir.path().join(file)).unwrap();
    let mut v3: Value = serde_json::from_slice(&raw).unwrap();
    v3["seat"]["role"] = json!("impl");
    record(&bus, |doc| *doc = v3).await;
    let msg = ready(&ingress, "v3-seat", 12, BRANCH, "host-b");
    let outcome = ready::handle(&ingress, ingress.hub.as_ref(), &msg).await;
    assert_eq!(outcome, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}
