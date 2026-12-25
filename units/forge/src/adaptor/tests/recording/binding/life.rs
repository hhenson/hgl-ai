//! A task that was opened again: its record keeps the bindings of the life before, and
//! its claim the pull requests (#5275).
use super::taken::{ready, record};
use super::*;

const LIFE: u64 = 500;
const LATER: &str = "tasks/demo-12-again";

/// A Ready of the later life, by its place in EVT.
fn later(ingress: &Ingress, id: &str, branch: &str, host: &str) -> Message {
    let mut msg = ready(ingress, id, 12, branch, host);
    msg.place = Place::new("EVT", LIFE + 100);
    msg
}

/// The bridge binds the worker again, here on this host.
async fn reopen(bus: &MemoryHub, host: &str) {
    record(bus, |doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings.push(json!({"number":2,"host":host,"again":true,"life":LIFE}));
    })
    .await;
}

/// The forge answers for the pull request of the later life from here on.
fn next_pull(state: &StdMutex<Forge>, branch: &'static str) {
    state.lock().unwrap().task = Task {
        issue: 12,
        branch,
        pr: 41,
    };
}

fn close(state: &StdMutex<Forge>) {
    let mut f = state.lock().unwrap();
    f.pulls[1]["state"] = json!("closed");
    f.pulls[1]["merged"] = json!(true);
}

async fn claim(ingress: &Ingress) -> Value {
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    ingress.hub.doc_get(&key).await.unwrap().unwrap().value
}

fn refusal(outcome: Handled) -> String {
    match outcome {
        Handled::Refused(why) => why,
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_hosts_of_the_present_life_send_a_ready() {
    let (bus, state, ingress) = super::transitions::opened().await;
    reopen(&bus, "host-b").await;
    let old = later(&ingress, "old", BRANCH, "host-a");
    let why = refusal(apply(&ingress, &old).await);
    assert!(
        why.contains("ended life of the task on host-a") && why.contains("bound on host-b"),
        "{why}"
    );
    // A bind that names no life begins one too.
    record(&bus, |doc| {
        doc["bindings"][1].as_object_mut().unwrap().remove("life");
    })
    .await;
    let why = refusal(apply(&ingress, &old).await);
    assert!(why.contains("ended life of the task on host-a"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_ready_from_before_the_opening_is_refused_also_on_the_same_host() {
    let (bus, state, ingress) = super::transitions::opened().await;
    close(&state);
    reopen(&bus, "host-a").await;
    let late = ready(&ingress, "late", 12, BRANCH, "host-a");
    let why = refusal(apply(&ingress, &late).await);
    assert!(why.contains("before demo#12 was opened again"), "{why}");
    assert_eq!(claim(&ingress).await["pr"], 40);
}

#[tokio::test(start_paused = true)]
async fn a_later_life_gets_its_own_pull_request_on_a_new_or_the_same_branch() {
    for branch in [LATER, BRANCH] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let first = ready(&ingress, "first", 12, BRANCH, "host-a");
        assert_eq!(apply(&ingress, &first).await, Handled::Done);
        let marker = claim(&ingress).await["marker"].clone();
        close(&state);
        reopen(&bus, "host-b").await;
        next_pull(&state, branch);
        let ingress = start(&bus, &state);
        let msg = later(&ingress, "second", branch, "host-b");
        assert_eq!(apply(&ingress, &msg).await, Handled::Done, "{branch}");
        assert_eq!(state.lock().unwrap().posts, 2, "{branch}");
        let saved = claim(&ingress).await;
        assert_eq!(
            (&saved["pr"], &saved["branch"], &saved["past"]),
            (&json!(41), &json!(branch), &json!([40]))
        );
        assert_eq!(saved["life"], LIFE);
        assert_ne!(saved["marker"], marker);
        // Both are the task's, and the Ready of the first life stays published.
        let bound = ready::bindings(ingress.hub.as_ref()).await.unwrap();
        let rows = [40, 41].map(|pr| (REPO.to_owned(), pr, 12));
        assert_eq!(bound, rows);
        assert_eq!(apply(&ingress, &first).await, Handled::Done);
        assert_eq!(apply(&ingress, &msg).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 2, "{branch}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_that_is_still_open_goes_on_in_the_later_life() {
    let (bus, state, ingress) = super::transitions::opened().await;
    reopen(&bus, "host-b").await;
    let other = later(&ingress, "other", LATER, "host-b");
    let why = refusal(apply(&ingress, &other).await);
    assert!(
        why.contains("#40 of branch tasks/demo-12 is still open"),
        "{why}"
    );
    let same = later(&ingress, "same", BRANCH, "host-b");
    assert_eq!(apply(&ingress, &same).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!((&saved["pr"], &saved["life"]), (&json!(40), &json!(LIFE)));
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_record_that_misses_what_the_contract_requires_refuses_nothing() {
    for (field, other) in [
        ("bindings", None),
        ("repo", None),
        ("issue", None),
        ("repo", Some(json!("other"))),
        ("issue", Some(json!(13))),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let mut whole = Value::Null;
        record(&bus, |doc| {
            whole = doc.clone();
            let fields = doc.as_object_mut().unwrap();
            fields.remove(field);
            fields.extend(other.map(|value| (field.to_owned(), value)));
        })
        .await;
        let msg = ready(&ingress, "waits", 12, BRANCH, "host-a");
        let outcome = apply(&ingress, &msg).await;
        assert!(
            matches!(&outcome, Handled::Stuck(why) if why.contains("is not readable")),
            "{field}: {outcome:?}"
        );
        record(&bus, |doc| *doc = whole).await;
        assert_eq!(apply(&ingress, &msg).await, Handled::Done, "{field}");
        assert!(super::refused::events(&bus).is_empty());
    }
}
