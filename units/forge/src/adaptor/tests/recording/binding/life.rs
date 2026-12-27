//! A task that was opened again: its record keeps the bindings of the life before, and
//! its claim the pull requests (#5275).
use super::taken::{bind_pin, ready, record, sent_by};
use super::*;

const LIFE: u64 = 500;
pub(super) const LATER: &str = "tasks/demo-12-again";

/// A Ready of the later life, by its place in EVT.
pub(super) fn later(ingress: &Ingress, id: &str, branch: &str, host: &str) -> Message {
    let mut msg = ready(ingress, id, 12, branch, host);
    msg.place = Place::new("EVT", LIFE + 100);
    msg
}

/// The bridge binds the worker again, here on this host.
pub(super) async fn reopen(bus: &MemoryHub, host: &str) {
    let step = decide(bus, 2).await;
    record(bus, |doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings.push(json!({"number":2,"host":host,"again":true,"life":LIFE,"step":step}));
    })
    .await;
}

/// The forge answers for the pull request of the later life from here on.
pub(super) fn next_pull(state: &StdMutex<Forge>, branch: &'static str) {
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

pub(super) async fn claim(ingress: &Ingress) -> Value {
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
            (&json!(41), &json!(branch), &json!([{"pr":40}]))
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

/// The coordinator's decision for this binding, by its id.
async fn decide(bus: &MemoryHub, number: u64) -> String {
    let step = format!("step-{number}");
    let body = json!({"trigger":0,"rule":"assign","action":"assign","to":null,
        "reason":"opened again","candidates":[],"state":"applied"});
    let decision = Draft::new(tiers::SUBJECT, body).id(&step);
    bus.connect("coordinator").publish(decision).await.unwrap();
    step
}

/// The bind names no life, so only the place of its decision tells the Readies apart.
#[tokio::test(start_paused = true)]
async fn a_ready_from_before_a_bind_that_names_no_life_begins_nothing() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    close(&state);
    next_pull(&state, BRANCH);
    record(&bus, |doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings.push(json!({"number":2,"host":"host-a","again":true,"step":"step-2"}));
    })
    .await;
    // It is of the same head as the one that waited.
    let late = ready(&ingress, "late", 12, BRANCH, "host-a");
    let new = later(&ingress, "new", BRANCH, "host-a");
    for msg in [&late, &new] {
        let outcome = apply(&ingress, msg).await;
        assert!(
            matches!(&outcome, Handled::Stuck(why) if why.contains("coordinator's decision")),
            "{outcome:?}"
        );
    }
    decide(&bus, 2).await;
    let why = refusal(apply(&ingress, &late).await);
    assert!(why.contains("before demo#12 was opened again"), "{why}");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(apply(&ingress, &new).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
    // The claim has the place from here on.
    let place = claim(&ingress).await["begun"]["impl"]["place"].clone();
    assert!(place.as_u64().unwrap() > first.place.seq);
    let why = refusal(apply(&ingress, &late).await);
    assert!(why.contains("before demo#12 was opened again"), "{why}");
}

#[tokio::test(start_paused = true)]
async fn an_open_pull_request_that_the_list_lacks_is_found_by_its_number() {
    let (bus, clock) = MemoryHub::scripted();
    let answer = json!({"number":40}).to_string();
    let state = Arc::new(StdMutex::new(Forge {
        after_create: Some(Reply::new(201, answer)),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    let saved = claim(&ingress).await;
    assert_eq!(
        (&saved["created"], &saved["pr"]),
        (&json!(40), &json!(null))
    );
    state.lock().unwrap().unlisted = Some(40);
    clock.advance(super::claim::settle());
    reopen(&bus, "host-b").await;
    next_pull(&state, LATER);
    let msg = later(&ingress, "second", LATER, "host-b");
    let why = refusal(apply(&ingress, &msg).await);
    assert!(
        why.contains("#40 of branch tasks/demo-12 is still open"),
        "{why}"
    );
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(claim(&ingress).await["marker"], saved["marker"]);
}

async fn reopened_after_lost_reply(bus: &MemoryHub) -> (Arc<StdMutex<Forge>>, Arc<Ingress>, Value) {
    let state = Arc::new(StdMutex::new(Forge {
        lose_reply: true,
        ..Default::default()
    }));
    let ingress = start(bus, &state);
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    let saved = claim(&ingress).await;
    assert_eq!(saved["unsent"], false);
    assert!(saved["created"].is_null() && saved["pr"].is_null());
    state.lock().unwrap().lose_reply = false;
    reopen(bus, "host-b").await;
    next_pull(&state, LATER);
    (state, ingress, saved)
}

#[tokio::test(start_paused = true)]
async fn a_lost_creation_reply_and_a_lagging_list_preserve_the_original_claim() {
    use BranchRead::*;
    #[derive(Clone, Copy)]
    enum BranchRead {
        Open,
        Unrelated,
        Closed,
    }

    for read in [Open, Unrelated, Closed] {
        let (bus, clock) = MemoryHub::scripted();
        let (state, ingress, saved) = reopened_after_lost_reply(&bus).await;
        drop(ingress);
        let body = {
            let mut f = state.lock().unwrap();
            f.unlisted = Some(40);
            match read {
                Open => (),
                Unrelated => {
                    f.pulls[0] = pull(39, BRANCH);
                    f.pulls[0]["state"] = json!("closed");
                }
                Closed => f.pulls[1]["state"] = json!("closed"),
            }
            f.change = Some(("pulls?state=all", 2, |f| {
                f.unlisted = None;
                if f.pulls[1]["state"] == "closed" {
                    // The same number reappears open without its marker.
                    f.pulls[1]["state"] = json!("open");
                    f.pulls[1]["body"] = Value::Null;
                }
            }));
            f.pulls[1]["body"].clone()
        };
        let mut ingress = start(&bus, &state);
        clock.advance(super::claim::settle() + chrono::Duration::seconds(1));
        let msg = later(&ingress, "second", LATER, "host-b");
        if !matches!(read, Open) {
            assert!(matches!(apply(&ingress, &msg).await, Handled::Stuck(_)));
            let recovered = claim(&ingress).await;
            assert_eq!(recovered["marker"], saved["marker"]);
            assert_eq!(recovered["recovered"], 40);
            assert!(recovered["pr"].is_null());
            {
                let mut f = state.lock().unwrap();
                assert_eq!(f.unlisted, None);
                assert_eq!(f.posts, 1);
                assert_eq!(f.pulls[1]["state"], "open");
                if matches!(read, Closed) {
                    assert!(f.pulls[1]["body"].is_null());
                } else {
                    // Only preflight saw the marker. Now it disappears too.
                    f.pulls[1]["body"] = Value::Null;
                }
            }
            // A retry and a restart must both retain the proof of #40.
            for restart in [false, true] {
                if restart {
                    drop(ingress);
                    ingress = start(&bus, &state);
                }
                assert!(matches!(apply(&ingress, &msg).await, Handled::Stuck(_)));
                assert_eq!(state.lock().unwrap().posts, 1);
                assert_eq!(claim(&ingress).await, recovered);
            }
            state.lock().unwrap().pulls[1]["body"] = body;
        }
        let why = refusal(apply(&ingress, &msg).await);
        assert!(
            why.contains("#40 of branch tasks/demo-12 is still open"),
            "{why}"
        );
        assert_eq!(state.lock().unwrap().posts, 1);
        assert_eq!(claim(&ingress).await["marker"], saved["marker"]);
    }
}

#[tokio::test(start_paused = true)]
async fn conflicting_reads_of_a_lost_creation_wait_until_closure_is_confirmed() {
    let (bus, clock) = MemoryHub::scripted();
    let (state, ingress, saved) = reopened_after_lost_reply(&bus).await;
    clock.advance(super::claim::settle());
    // The branch still showed #40 open when the list saw it close.
    state.lock().unwrap().change = Some(("pulls?state=all", 1, |f| {
        f.pulls[1]["state"] = json!("closed");
    }));
    let msg = later(&ingress, "second", LATER, "host-b");
    assert!(matches!(apply(&ingress, &msg).await, Handled::Stuck(_)));
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(claim(&ingress).await["marker"], saved["marker"]);
    assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
    assert_eq!(claim(&ingress).await["past"], json!([{"pr":40}]));
}

/// It got as far as the binding, and was not published.
#[tokio::test(start_paused = true)]
async fn an_unpublished_ready_does_not_take_the_open_pull_request_into_the_later_life() {
    let (bus, state, ingress) = super::transitions::opened().await;
    reopen(&bus, "host-b").await;
    state.lock().unwrap().timeline_unavailable = true;
    let waits = later(&ingress, "waits", BRANCH, "host-b");
    assert!(matches!(apply(&ingress, &waits).await, Handled::Stuck(_)));
    let saved = claim(&ingress).await;
    assert_eq!(saved["passing"]["ready"], "waits");
    assert!(saved["life"].is_null());
    // The operator skips it.
    state.lock().unwrap().timeline_unavailable = false;
    close(&state);
    next_pull(&state, LATER);
    let msg = later(&ingress, "right", LATER, "host-b");
    assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!((&saved["pr"], &saved["life"]), (&json!(41), &json!(LIFE)));
}

#[tokio::test(start_paused = true)]
async fn a_published_ready_takes_it_into_the_later_life_also_if_the_claim_is_not_saved() {
    let (bus, state, ingress) = super::transitions::opened().await;
    reopen(&bus, "host-b").await;
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    // The one before the publication is saved, and the one after it is not.
    bus.cut(&key, 1);
    let same = later(&ingress, "same", BRANCH, "host-b");
    assert_eq!(apply(&ingress, &same).await, Handled::Done);
    assert!(claim(&ingress).await["life"].is_null());
    close(&state);
    next_pull(&state, LATER);
    let ingress = start(&bus, &state);
    let other = later(&ingress, "other", LATER, "host-b");
    let why = refusal(apply(&ingress, &other).await);
    assert!(why.contains("branch"), "{why}");
    let saved = claim(&ingress).await;
    assert_eq!((&saved["pr"], &saved["life"]), (&json!(40), &json!(LIFE)));
    assert!(saved["passing"].is_null());
    assert_eq!(state.lock().unwrap().posts, 1);
}

/// The third life goes on with the second one's pull request, #41. The receipt of the
/// Ready is for that one, and not for #40, which the claim names first.
#[tokio::test(start_paused = true)]
async fn a_lost_save_is_made_up_for_also_with_a_pull_request_of_an_ended_life() {
    const THIRD: u64 = LIFE + 50;
    let (bus, state, ingress) = super::transitions::opened().await;
    close(&state);
    reopen(&bus, "host-b").await;
    next_pull(&state, LATER);
    let second = later(&ingress, "second", LATER, "host-b");
    assert_eq!(apply(&ingress, &second).await, Handled::Done);
    let step = decide(&bus, 3).await;
    record(&bus, |doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings.push(json!({"number":3,"host":"host-b","again":true,"life":THIRD,"step":step}));
    })
    .await;
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    bus.cut(&key, 1);
    let third = later(&ingress, "third", LATER, "host-b");
    assert_eq!(apply(&ingress, &third).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!(saved["past"], json!([{"pr":40}]));
    assert_eq!((&saved["pr"], &saved["life"]), (&json!(41), &json!(LIFE)));

    // An unskip of it finds the same receipt.
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();
    let taken = json!({"request":"unskip","attempt":"one","until":"20261218T170000Z"});
    let aside = json!({"message":third.to_json(),"place":third.place,"unskip":taken});
    let aside_key = format!("doc.forge.aside.{}", third.env.id);
    hub.doc_create(&aside_key, aside).await.unwrap();
    assert_eq!(ready::handle(&ingress, hub, &third).await, Handled::Done);

    let other = later(&ingress, "other", BRANCH, "host-b");
    let why = refusal(apply(&ingress, &other).await);
    assert!(why.contains("branch"), "{why}");
    let saved = claim(&ingress).await;
    assert_eq!((&saved["pr"], &saved["life"]), (&json!(41), &json!(THIRD)));
    // Nor does a repeat wait once its worker is cleared.
    record(&bus, |doc| doc["cleared"] = json!(true)).await;
    assert_eq!(apply(&ingress, &third).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
}

/// The hub drops the decision before the claim says that the Ready was published.
#[tokio::test(start_paused = true)]
async fn a_lost_save_is_made_up_for_also_without_the_decision() {
    let (bus, state, ingress) = super::transitions::opened().await;
    let step = decide(&bus, 2).await;
    let decision = ingress.hub.fetch(&step).await.unwrap().unwrap();
    record(&bus, |doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings.push(json!({"number":2,"host":"host-b","again":true,"step":step}));
    })
    .await;
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    bus.cut(&key, 1);
    let same = later(&ingress, "same", BRANCH, "host-b");
    assert_eq!(apply(&ingress, &same).await, Handled::Done);
    assert!(claim(&ingress).await["begun"].is_null());

    bus.remove(&decision.place);
    let ingress = start(&bus, &state);
    let other = later(&ingress, "other", LATER, "host-b");
    let why = refusal(apply(&ingress, &other).await);
    assert!(why.contains("branch"), "{why}");
    let begun = json!({"binding":2,"place":decision.place.seq});
    let saved = claim(&ingress).await;
    assert_eq!(saved["begun"]["impl"], begun);
    assert!(saved["passing"].is_null());
    assert_eq!(state.lock().unwrap().posts, 1);
}

/// The first life's pull request is #40. Each later one has the binding that began it.
#[tokio::test(start_paused = true)]
async fn a_life_that_no_bind_names_gets_its_own_pull_request_too() {
    const THIRD: &str = "tasks/demo-12-third";
    // Whether the bind of the second life names it. That of the third one never does.
    for named in [false, true] {
        let (bus, state, _) = super::transitions::opened().await;
        for (number, branch) in [(2, LATER), (3, THIRD)] {
            {
                let mut f = state.lock().unwrap();
                let last = f.pulls.last_mut().unwrap();
                last["state"] = json!("closed");
                f.task = Task {
                    issue: 12,
                    branch,
                    pr: 39 + number,
                };
            }
            let step = decide(&bus, number).await;
            record(&bus, |doc| {
                let mut binding = json!({"number":number,"host":"host-b","again":true,"step":step});
                if named && number == 2 {
                    binding["life"] = json!(LIFE);
                }
                doc["bindings"].as_array_mut().unwrap().push(binding);
            })
            .await;
            let ingress = start(&bus, &state);
            let msg = later(&ingress, &format!("first-{number}"), branch, "host-b");
            let outcome = apply(&ingress, &msg).await;
            assert_eq!(outcome, Handled::Done, "{named} {number}");
            // The life has it now, and goes on with it.
            let more = later(&ingress, &format!("more-{number}"), branch, "host-b");
            assert_eq!(apply(&ingress, &more).await, Handled::Done);
            let saved = claim(&ingress).await;
            assert_eq!(saved["pr"], 39 + number, "{named} {number}");
            assert_eq!(state.lock().unwrap().posts as u64, number);
        }
    }
}

/// It must not bind the pull request of the life before to this one.
#[tokio::test(start_paused = true)]
async fn a_refused_ready_does_not_take_the_open_pull_request_into_the_later_life() {
    let (bus, state, ingress) = super::transitions::opened().await;
    reopen(&bus, "host-b").await;
    let mut wrong = later(&ingress, "wrong", BRANCH, "host-b");
    wrong.env.about.as_mut().unwrap().pr = Some(39);
    let why = refusal(apply(&ingress, &wrong).await);
    assert!(why.contains("is #40, not #39"), "{why}");
    close(&state);
    next_pull(&state, LATER);
    let msg = later(&ingress, "right", LATER, "host-b");
    assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!((&saved["pr"], &saved["life"]), (&json!(41), &json!(LIFE)));
}

/// The branch of the later life has an open one to another base, with a lower number
/// than the last pull request of the life before.
#[tokio::test(start_paused = true)]
async fn an_older_foreign_pull_request_of_the_new_branch_is_seen() {
    let (bus, state, ingress) = super::transitions::opened().await;
    close(&state);
    reopen(&bus, "host-b").await;
    next_pull(&state, LATER);
    let mut foreign = pull(35, LATER);
    foreign["base"]["ref"] = json!("other");
    state.lock().unwrap().pulls.push(foreign);
    let msg = later(&ingress, "second", LATER, "host-b");
    let why = refusal(apply(&ingress, &msg).await);
    assert!(why.contains("has pull request #35"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 1);
}

/// The answer to the create names #39, which is another's.
#[tokio::test(start_paused = true)]
async fn only_a_verified_pull_request_of_an_ended_life_is_the_tasks() {
    // Whether the forge has the one that the create made.
    for made in [true, false] {
        let (bus, clock) = MemoryHub::scripted();
        let answer = json!({"number":39}).to_string();
        let state = Arc::new(StdMutex::new(Forge {
            after_create: Some(Reply::new(201, answer)),
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        let first = ready(&ingress, "first", 12, BRANCH, "host-a");
        assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
        assert_eq!(claim(&ingress).await["created"], 39);
        {
            let mut f = state.lock().unwrap();
            f.pulls[0]["state"] = json!("closed");
            f.pulls[1]["state"] = json!("closed");
            if !made {
                f.pulls.pop();
            }
        }
        reopen(&bus, "host-b").await;
        next_pull(&state, LATER);
        let msg = later(&ingress, "second", LATER, "host-b");
        if !made {
            // It can still appear.
            assert!(matches!(apply(&ingress, &msg).await, Handled::Stuck(_)));
            clock.advance(super::claim::settle());
        }
        assert_eq!(apply(&ingress, &msg).await, Handled::Done, "{made}");
        let past = if made { vec![40, 41] } else { vec![41] };
        let past = past.into_iter().map(|pr| (REPO.to_owned(), pr, 12));
        let bound = ready::bindings(ingress.hub.as_ref()).await.unwrap();
        assert_eq!(bound, past.collect::<Vec<_>>());
    }
}

/// A claim from before dispatch time (or any time) was saved waits from recovery after opening.
#[tokio::test(start_paused = true)]
async fn a_lost_create_without_its_time_can_still_arrive_after_the_opening() {
    for remove_sent in [true, false] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        let first = ready(&ingress, "first", 12, BRANCH, "host-a");
        assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
        let hub = ingress.hub.clone();
        let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
        let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
        let obj = doc.value.as_object_mut().unwrap();
        assert!(obj.remove("dispatched_at").is_some());
        if remove_sent {
            assert!(obj.remove("sent").is_some());
        } else {
            assert!(obj.contains_key("sent"));
        }
        let marker = doc.value["marker"].clone();
        hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
        {
            let mut f = state.lock().unwrap();
            f.delay_commit = false;
            f.in_flight = None;
        }
        // Even if the legacy pre-dispatch `sent` window has already elapsed, reopening
        // must anchor settlement at recovery before allowing a new PR.
        clock.advance(super::claim::settle());
        reopen(&bus, "host-b").await;
        next_pull(&state, LATER);
        let msg = later(&ingress, "second", LATER, "host-b");
        for wait in [
            super::claim::settle() - chrono::Duration::seconds(1),
            chrono::Duration::seconds(1),
        ] {
            let outcome = apply(&ingress, &msg).await;
            assert!(
                matches!(&outcome, Handled::Stuck(why) if why.contains("can still appear")),
                "{remove_sent}: {outcome:?}"
            );
            assert_eq!(claim(&ingress).await["marker"], marker, "{remove_sent}");
            assert_eq!(state.lock().unwrap().posts, 1, "{remove_sent}");
            clock.advance(wait);
        }
        assert_eq!(apply(&ingress, &msg).await, Handled::Done, "{remove_sent}");
        assert_eq!(state.lock().unwrap().posts, 2, "{remove_sent}");
    }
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

/// The turn of the life before still ran at the opening, on the host that has the task
/// again.
#[tokio::test(start_paused = true)]
async fn a_ready_from_between_the_opening_and_its_decision_is_refused() {
    let (bus, state, ingress) = super::transitions::opened().await;
    close(&state);
    next_pull(&state, LATER);
    let hub = ingress.hub.as_ref();
    // Any event stands for the opening, and any for the late Ready.
    let mut places = Vec::new();
    for number in [8, 9] {
        let step = decide(&bus, number).await;
        places.push(hub.fetch(&step).await.unwrap().unwrap().place);
    }
    let opening = places[0].seq;
    record(&bus, |doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings
            .push(json!({"number":2,"host":"host-a","again":true,"life":opening,"step":"step-2"}));
    })
    .await;
    let mut late = ready(&ingress, "late", 12, LATER, "host-a");
    late.place = places[1].clone();
    let outcome = apply(&ingress, &late).await;
    assert!(
        matches!(&outcome, Handled::Stuck(why) if why.contains("coordinator's decision")),
        "{outcome:?}"
    );
    let step = decide(&bus, 2).await;
    let decision = hub.fetch(&step).await.unwrap().unwrap().place;
    let why = refusal(apply(&ingress, &late).await);
    assert!(why.contains("before demo#12 was opened again"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 1);

    let new = later(&ingress, "new", LATER, "host-a");
    assert_eq!(apply(&ingress, &new).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
    let begun = json!({"binding":2,"place":decision.seq});
    assert_eq!(claim(&ingress).await["since"]["impl"], begun);
    // The claim has it from here on.
    bus.remove(&decision);
    let why = refusal(apply(&ingress, &late).await);
    assert!(why.contains("before demo#12 was opened again"), "{why}");
    let more = later(&ingress, "more", LATER, "host-a");
    assert_eq!(apply(&ingress, &more).await, Handled::Done);
}

/// Changes the record of the task's pin updater.
async fn pin_record(bus: &MemoryHub, change: impl FnOnce(&mut Value)) {
    const PIN: &str = "doc.bridge.seat.worker.pin.demo.12";
    let bridge = bus.connect("bridge.host-a");
    let mut doc = bridge.doc_get(PIN).await.unwrap().unwrap();
    change(&mut doc.value);
    let written = bridge.doc_update(PIN, doc.value, doc.revision).await;
    written.unwrap();
}

/// The bridge binds a worker again, with no place of the opening.
fn again(number: u64, host: &str, step: String) -> impl FnOnce(&mut Value) + use<> {
    let binding = json!({"number":number,"host":host,"again":true,"step":step});
    move |doc| {
        doc["cleared"] = json!(false);
        doc["bindings"].as_array_mut().unwrap().push(binding);
    }
}

fn waits(outcome: &Handled) -> bool {
    matches!(outcome, Handled::Stuck(why) if why.contains("nothing says whether"))
}

fn by_pin(ingress: &Ingress, id: &str, branch: &str) -> Message {
    let mut msg = sent_by(ingress, id, "pin-updater", "pin");
    msg.body["branch"] = json!(branch);
    msg.place = Place::new("EVT", LIFE + 100);
    msg
}

/// The claim did not get to say that it is of the later life now.
#[tokio::test(start_paused = true)]
async fn a_lost_save_is_made_up_for_before_another_worker_of_the_ended_life() {
    let (bus, state, ingress) = super::transitions::opened().await;
    bind_pin(&bus).await;
    reopen(&bus, "host-b").await;
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    bus.cut(&key, 1);
    let same = later(&ingress, "same", BRANCH, "host-b");
    assert_eq!(apply(&ingress, &same).await, Handled::Done);
    assert!(claim(&ingress).await["life"].is_null());
    let why = refusal(apply(&ingress, &by_pin(&ingress, "pin", BRANCH)).await);
    assert!(why.contains("is of an ended life of demo#12"), "{why}");
    let saved = claim(&ingress).await;
    assert_eq!(saved["life"], LIFE);
    assert!(saved["passing"].is_null());
    assert_eq!(state.lock().unwrap().posts, 1);
}

/// No bind names a life here, and each worker counts its own bindings.
#[tokio::test(start_paused = true)]
async fn the_lives_of_two_workers_are_told_apart_also_without_a_place() {
    const THIRD: &str = "tasks/demo-12-third";
    let (bus, state, _) = super::transitions::opened().await;
    bind_pin(&bus).await;
    let step = decide(&bus, 1).await;
    pin_record(&bus, |doc| doc["bindings"][0]["step"] = json!(step)).await;
    close(&state);
    next_pull(&state, LATER);
    let step = decide(&bus, 2).await;
    record(&bus, again(2, "host-b", step)).await;
    let ingress = start(&bus, &state);
    let second = later(&ingress, "second", LATER, "host-b");
    assert_eq!(apply(&ingress, &second).await, Handled::Done);
    let marker = claim(&ingress).await["marker"].clone();

    // The bridge has not cleared the pin updater of the first life yet.
    let outcome = apply(&ingress, &by_pin(&ingress, "old", LATER)).await;
    assert!(waits(&outcome), "{outcome:?}");

    // It is bound again in the implementor's life, and goes on with its pull request.
    let step = decide(&bus, 3).await;
    pin_record(&bus, again(2, "host-a", step)).await;
    let joins = by_pin(&ingress, "joins", LATER);
    assert_eq!(apply(&ingress, &joins).await, Handled::Done);
    state.lock().unwrap().pulls.last_mut().unwrap()["state"] = json!("closed");
    let spent = by_pin(&ingress, "spent", LATER);
    assert_ne!(apply(&ingress, &spent).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!((&saved["pr"], &saved["marker"]), (&json!(41), &marker));
    assert_eq!(state.lock().unwrap().posts, 2);

    // The life has ended, and the bridge has cleared the implementor only.
    record(&bus, |doc| doc["cleared"] = json!(true)).await;
    state.lock().unwrap().task = Task {
        issue: 12,
        branch: THIRD,
        pr: 42,
    };
    let ingress = start(&bus, &state);
    let delayed = by_pin(&ingress, "delayed", THIRD);
    assert_ne!(apply(&ingress, &delayed).await, Handled::Done);
    assert_eq!(claim(&ingress).await["pr"], 41);
    assert_eq!(state.lock().unwrap().posts, 2);

    // Bound again, it begins the next one.
    let step = decide(&bus, 4).await;
    pin_record(&bus, again(3, "host-a", step)).await;
    let third = by_pin(&ingress, "third", THIRD);
    assert_eq!(apply(&ingress, &third).await, Handled::Done);
    assert_eq!(claim(&ingress).await["pr"], 42);
    assert_eq!(state.lock().unwrap().posts, 3);
}

/// The implementor has begun a life that no bind names with #41, and the pin updater is
/// bound in it. An event between the two, which any stands for, is given too.
async fn two_in_one_life() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>, u64) {
    let (bus, state, ingress) = super::transitions::opened().await;
    bind_pin(&bus).await;
    close(&state);
    next_pull(&state, LATER);
    let step = decide(&bus, 2).await;
    record(&bus, again(2, "host-b", step)).await;
    let step = decide(&bus, 7).await;
    let between = ingress.hub.fetch(&step).await.unwrap().unwrap().place.seq;
    let step = decide(&bus, 3).await;
    pin_record(&bus, again(2, "host-a", step)).await;
    let second = later(&ingress, "second", LATER, "host-b");
    assert_eq!(apply(&ingress, &second).await, Handled::Done);
    (bus, state, ingress, between)
}

/// The life has ended, and the bridge has cleared the implementor only. The forge answers
/// for the pull request of the next one.
async fn end_of_the_second(bus: &MemoryHub, state: &StdMutex<Forge>, branch: &'static str) {
    record(bus, |doc| doc["cleared"] = json!(true)).await;
    let mut f = state.lock().unwrap();
    f.pulls.last_mut().unwrap()["state"] = json!("closed");
    f.task = Task {
        issue: 12,
        branch,
        pr: 42,
    };
}

/// The adaptor's own cursor of the issue: this event said last that it is open.
async fn state_issue(ingress: &Ingress, place: u64) {
    let hub = ingress.hub.as_ref();
    let about = (Some("demo"), Some(12), None::<u64>, "open");
    let last = format!("doc.forge.last.{}", crate::fact::digest(&about));
    let stated = json!({"value":"open","id":"forge-opening"});
    hub.doc_create(&last, stated).await.unwrap();
    let seen = "doc.forge.seen.forge-opening";
    hub.doc_create(seen, json!(place)).await.unwrap();
}

/// The claim did not get to say that the pin updater is of its life.
#[tokio::test(start_paused = true)]
async fn a_worker_joins_the_claims_life_also_if_the_claim_is_not_saved() {
    const THIRD: &str = "tasks/demo-12-third";
    let (bus, state, ingress, _) = two_in_one_life().await;
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    // The place of its decision and the one before the publication are saved.
    bus.cut(&key, 2);
    let joins = by_pin(&ingress, "joins", LATER);
    assert_eq!(apply(&ingress, &joins).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert!(saved["begun"]["pin"].is_null());
    assert_eq!(saved["passing"]["ready"], "joins");

    end_of_the_second(&bus, &state, THIRD).await;
    let step = decide(&bus, 4).await;
    pin_record(&bus, again(3, "host-a", step)).await;
    let ingress = start(&bus, &state);
    let third = by_pin(&ingress, "third", THIRD);
    assert_eq!(apply(&ingress, &third).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!(saved["pr"], 42);
    assert_eq!(saved["begun"]["pin"]["binding"], 3);
    assert_eq!(state.lock().unwrap().posts, 3);
}

/// A read that was asked for said again that the issue is open, between the two binds.
#[tokio::test(start_paused = true)]
async fn an_issue_that_is_stated_again_begins_no_life() {
    const THIRD: &str = "tasks/demo-12-third";
    let (bus, state, ingress, between) = two_in_one_life().await;
    state_issue(&ingress, between).await;
    end_of_the_second(&bus, &state, THIRD).await;
    let delayed = by_pin(&ingress, "delayed", THIRD);
    let outcome = apply(&ingress, &delayed).await;
    assert!(waits(&outcome), "{outcome:?}");
    assert_eq!(claim(&ingress).await["pr"], 41);
    assert_eq!(state.lock().unwrap().posts, 2);
}

/// The pin updater was bound first, and the implementor's Ready came first.
#[tokio::test(start_paused = true)]
async fn a_worker_that_was_bound_before_the_one_that_began_the_claims_life_is_of_it() {
    let (bus, state, ingress) = super::transitions::opened().await;
    bind_pin(&bus).await;
    close(&state);
    next_pull(&state, LATER);
    let hub = ingress.hub.as_ref();
    // Any event stands for the opening.
    let step = decide(&bus, 7).await;
    let opening = hub.fetch(&step).await.unwrap().unwrap().place.seq;
    let step = decide(&bus, 3).await;
    pin_record(&bus, again(2, "host-a", step)).await;
    let step = decide(&bus, 2).await;
    record(&bus, again(2, "host-b", step)).await;
    let second = later(&ingress, "second", LATER, "host-b");
    assert_eq!(apply(&ingress, &second).await, Handled::Done);

    let pin = by_pin(&ingress, "pin", LATER);
    let outcome = apply(&ingress, &pin).await;
    assert!(waits(&outcome), "{outcome:?}");
    state_issue(&ingress, opening).await;
    assert_eq!(apply(&ingress, &pin).await, Handled::Done);
    let saved = claim(&ingress).await;
    assert_eq!(saved["pr"], 41);
    assert_eq!(saved["begun"]["pin"]["binding"], 2);
    assert_eq!(state.lock().unwrap().posts, 2);
}

/// The queue keeps a Ready for longer than the hub keeps its events.
#[tokio::test(start_paused = true)]
async fn a_ready_waits_if_the_hub_has_dropped_the_opening_and_the_decision() {
    let (bus, state, ingress) = super::transitions::opened().await;
    close(&state);
    next_pull(&state, LATER);
    let hub = ingress.hub.as_ref();
    let mut places = Vec::new();
    for number in [8, 9, 2] {
        let step = decide(&bus, number).await;
        places.push(hub.fetch(&step).await.unwrap().unwrap().place);
    }
    let opening = places[0].seq;
    record(&bus, |doc| {
        let binding =
            json!({"number":2,"host":"host-a","again":true,"life":opening,"step":"step-2"});
        doc["bindings"].as_array_mut().unwrap().push(binding);
    })
    .await;
    let mut late = ready(&ingress, "late", 12, LATER, "host-a");
    late.place = places[1].clone();
    for place in &places {
        bus.remove(place);
    }
    let outcome = apply(&ingress, &late).await;
    assert!(waits(&outcome), "{outcome:?}");
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(claim(&ingress).await["pr"], 40);
}

/// Only the kit's handler of that unskip may finish its batch, under its lease.
#[tokio::test(start_paused = true)]
async fn an_ordinary_delivery_leaves_the_batch_of_an_unskip() {
    let (bus, _, ingress) = super::transitions::opened().await;
    reopen(&bus, "host-b").await;
    bus.cut("evt.forge.pr", 0);
    let same = later(&ingress, "same", BRANCH, "host-b");
    assert!(matches!(apply(&ingress, &same).await, Handled::Stuck(_)));
    assert_eq!(claim(&ingress).await["passing"]["ready"], "same");
    // As if an unskip had got that far.
    let hub = ingress.hub.as_ref();
    let key = record::key("demo", 40);
    let mut batch = hub.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(batch.value["request"], "ready:same");
    batch.value["request"] = json!("unskip:same");
    let left = hub.doc_update(&key, batch.value, batch.revision).await;
    let left = left.unwrap();
    for id in ["same", "other"] {
        let msg = later(&ingress, id, BRANCH, "host-b");
        let outcome = apply(&ingress, &msg).await;
        assert!(
            matches!(&outcome, Handled::Stuck(why) if why.contains("has yet to finish")),
            "{id}: {outcome:?}"
        );
        let batch = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(batch.revision, left, "{id}");
    }
}

/// The answer to the create names #39, which is another's, and #40 is still open.
#[tokio::test(start_paused = true)]
async fn an_open_pull_request_goes_on_also_if_the_answer_named_another() {
    // The other one can also be at another head, where this branch never was.
    let head = json!({"number":39,"head":{"sha":NEXT},"base":{"sha":BASE}});
    for (answer, tips) in [(json!({"number":39}), Value::Null), (head, json!([NEXT]))] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            after_create: Some(Reply::new(201, answer.to_string())),
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        let first = ready(&ingress, "first", 12, BRANCH, "host-a");
        assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
        assert_eq!(claim(&ingress).await["created"], 39);
        assert_eq!(claim(&ingress).await["tips"], tips);
        reopen(&bus, "host-b").await;
        let msg = later(&ingress, "second", BRANCH, "host-b");
        assert_eq!(apply(&ingress, &msg).await, Handled::Done);
        let saved = claim(&ingress).await;
        assert_eq!((&saved["pr"], &saved["life"]), (&json!(40), &json!(LIFE)));
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn reopened_settlement_is_measured_at_absence_read_start() {
    let (bus, clock) = MemoryHub::scripted();
    let figures = WriteFigures {
        settle_s: 31,
        ..Default::default()
    };
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let mut ingress = start(&bus, &state);
    Arc::get_mut(&mut ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.delay_commit = false;
        f.in_flight = None;
    }
    reopen(&bus, "host-b").await;
    next_pull(&state, LATER);
    let stall = super::skip::stall::Stall::over(&mut ingress, "/pulls?state=all", false);
    let msg = later(&ingress, "second", LATER, "host-b");

    // Begin the ended-life absence read 1 s before the 31 s deadline, finishing 1 s after.
    clock.advance(chrono::Duration::seconds(30));
    stall.on.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut second = Box::pin(apply(&ingress, &msg));
    tokio::select! {
        biased;
        outcome = &mut second => panic!("{outcome:?} before the forge answered"),
        () = stall.reached.notified() => (),
    }
    clock.advance(chrono::Duration::seconds(2));
    stall.on.store(false, std::sync::atomic::Ordering::SeqCst);
    stall.release.notify_waiters();
    let outcome = second.await;
    assert!(
        matches!(&outcome, Handled::Stuck(why) if why.contains("can still appear")),
        "{outcome:?}"
    );
    assert_eq!(state.lock().unwrap().posts, 1);

    // A fresh absence read started after the deadline permits the later life's PR.
    assert_eq!(apply(&ingress, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
}
