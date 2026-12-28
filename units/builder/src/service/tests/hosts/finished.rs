//! hgl-ai#6569: no build request waits for tree, and finished places go without an event.
use super::*;
use crate::lane::scripted::Script;
use std::sync::mpsc;
use tokio::sync::oneshot;

const PLACE: &str = "host-a=demo=12";
const ROW: &str = "doc.builder.retire.host-a.demo.12";

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// The next command of tree with `hook` says that it runs, and then waits.
fn hold(hook: &Hook) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (begun, begins) = oneshot::channel();
    let (go, going) = mpsc::channel();
    *hook.lock().unwrap() = Some(Box::new(move || {
        let _ = begun.send(());
        let _ = going.recv();
    }));
    (begins, go)
}

async fn site() -> (MemoryHub, ScriptedClock, Site, Arc<Script>) {
    let (memory, clock) = fleet();
    memory.unit("state", "state", false);
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    (memory, clock, site, script)
}

fn listed(script: &Script, rows: Value) {
    script.tree.lock().unwrap().list = Some(rows);
}

fn row(key: &str, life: Value) -> Value {
    json!({"host":LINUX,"key":key,"path":"unused","kind":"task","life":life})
}

fn removed(script: &Script) -> Vec<String> {
    script.tree.lock().unwrap().removed.clone()
}

/// The state unit's document of task 12, closed `ago` before now.
async fn task(memory: &MemoryHub, ago: chrono::Duration, folded: u64) {
    let state = memory.connect("state");
    let at = state.clock().now() - ago;
    let doc = json!({"repo":"demo","issue":12,"folded":{"place":folded,"id":"closed"},
        "closed_at":at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)});
    owner::replace(&state, "doc.state.task.demo.12", doc)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_build_is_accepted_while_tree_removes_a_place_or_lists() {
    let (memory, clock, site, script) = site().await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let service = site.serve().await;
    let asker = memory.connect("bridge.host-a");
    let accepted = async |id: &str| {
        let mut ask = ready(id).id(id);
        ask.body["id"] = id.into();
        let until = asker.clock().now() + chrono::Duration::seconds(60);
        let answer = reply(asker.request(ask, until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    };

    let (begins, go) = hold(&script.remove);
    let decision = json!({"env":{"id":"decision","kind":"evt.coordinator.decision","v":2,
        "time":"20261218T172001Z","sender":"coordinator","about":{"repo":"demo","issue":13}},
        "body":{"action":"closed","state":"applied","trigger":0,"rule":"end","to":null,
            "reason":"task ended","candidates":[]}});
    memory.inject(
        "evt.coordinator.decision",
        serde_json::to_vec(&decision).unwrap(),
    );
    begins.await.unwrap();
    accepted(FIRST).await;
    assert!(removed(&script).is_empty());
    go.send(()).unwrap();
    let row = "doc.builder.retire.host-a.demo.13";
    let done = |m: &MemoryHub| {
        let mut writes = m.writes().into_iter();
        writes.any(|w| w.name == row && w.value["done"] == true)
    };
    memory.until(done).await;
    assert_eq!(removed(&script), ["host-a=demo=13"]);

    let (begins, go) = hold(&script.list);
    clock.advance(chrono::Duration::minutes(10));
    begins.await.unwrap();
    accepted(SECOND).await;
    go.send(()).unwrap();
    service.stop().await.unwrap();
    ownership.abort();
}

#[tokio::test(start_paused = true)]
async fn the_place_of_a_task_that_is_closed_goes_without_an_event() {
    let hours = chrono::Duration::hours;
    let used = json!({"kind":"run","run":FIRST});
    let mut in_use = row(&format!("{PLACE}=test"), 70.into());
    in_use["user"] = used;
    let mine = row(PLACE, 70.into());
    for (rows, ago, folded, goes) in [
        (json!([mine]), hours(1), 70, true),
        // Its own events come first.
        (json!([mine]), chrono::Duration::minutes(59), 90, false),
        // What was closed is an earlier life than the place's.
        (json!([mine]), hours(9), 69, false),
        (json!([row(PLACE, Value::Null)]), hours(9), 90, false),
        (json!([mine, in_use]), hours(9), 90, false),
        (
            json!([row("host-b=demo=12", 70.into())]),
            hours(9),
            90,
            false,
        ),
        (
            json!([row("host-a=demo", Value::Null)]),
            hours(9),
            90,
            false,
        ),
    ] {
        let (memory, _, site, script) = site().await;
        let h = site.h.as_ref();
        listed(&script, rows.clone());
        site.worker.end_finished(h).await.unwrap();
        assert!(removed(&script).is_empty(), "no word of the task");
        task(&memory, ago, folded).await;
        site.worker.end_finished(h).await.unwrap();
        let expected: &[&str] = if goes {
            &["host-a=demo=12 --life 70"]
        } else {
            &[]
        };
        assert_eq!(removed(&script), expected, "{rows} {ago} {folded}");
        assert_eq!(h.doc_get(ROW).await.unwrap().is_some(), goes);
    }
}

/// The rules of a task's end hold: a build of the landing is waited for, and work that is
/// not on the forge stays for the operator.
#[tokio::test(start_paused = true)]
async fn a_finished_place_is_judged_by_what_is_known_of_its_landing() {
    let (memory, _, site, script) = site().await;
    let h = site.h.as_ref();
    listed(&script, json!([row(PLACE, 70.into())]));
    task(&memory, chrono::Duration::hours(2), 90).await;

    let kept =
        json!({"repo":"demo","issue":12,"ended":true,"builds":[],"waiting_for_salvage":true});
    let salvage = h.doc_create(ROW, kept.clone()).await.unwrap();
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(h.doc_get(ROW).await.unwrap().unwrap().value, kept);
    assert!(removed(&script).is_empty());

    // This host heard only that the task ended. Another one placed the artifact.
    let half = json!({"repo":"demo","issue":12,"ended":true});
    h.doc_update(ROW, half, salvage).await.unwrap();
    let asked = json!({"event":{"id":"landed","body":{"repo":"demo","id":FIRST}}});
    let claim = json!({"host":MAC,"landing":12,"asked":asked});
    let name = landing::claim_doc(FIRST);
    h.doc_create(&name, claim).await.unwrap();
    let mut artifact = json!({"id":FIRST,"repo":"demo","unit":"demo","purpose":"artifact",
        "host":MAC,"landing":12,"status":"running","asked":asked});
    let revision = h.doc_create(&key(FIRST), artifact.clone()).await.unwrap();
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(
        h.doc_get(ROW).await.unwrap().unwrap().value["builds"],
        json!([FIRST])
    );
    assert!(removed(&script).is_empty());
    artifact["status"] = "pass".into();
    h.doc_update(&key(FIRST), artifact, revision).await.unwrap();
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 70"]);
    assert_eq!(h.doc_get(ROW).await.unwrap().unwrap().value["done"], true);

    // Opened again, built and closed: the row of the first life does not keep the place.
    listed(&script, json!([row(PLACE, 95.into())]));
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(removed(&script).len(), 1);
    task(&memory, chrono::Duration::hours(2), 99).await;
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(removed(&script)[1..], ["host-a=demo=12 --life 95"]);
}

/// The task is opened again between the look and the removal.
#[tokio::test(start_paused = true)]
async fn a_build_of_a_later_life_outlasts_the_end_of_the_earlier_one() {
    let (_, _, site, _) = site().await;
    let h = site.h.as_ref();
    for (id, life) in [(FIRST, 70), (SECOND, 95)] {
        let ask = json!({"request":{"env":{"about":{"repo":"demo","issue":12}},
            "body":{"repo":"demo","id":id,"life":life}}});
        let r = json!({"id":id,"repo":"demo","unit":"demo","purpose":"ready","host":LINUX,
            "status":"pass","asked":ask});
        h.doc_create(&key(id), r).await.unwrap();
    }
    site.worker.remove(h, "demo", 12, Some(70)).await.unwrap();
    assert_eq!(get(h, FIRST).await.unwrap().value["gone"], true);
    assert!(get(h, SECOND).await.unwrap().value["gone"].is_null());
}
