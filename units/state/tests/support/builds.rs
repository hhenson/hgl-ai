//! Builder progress ends with its result, of any version, or with its PR.
use super::*;
use hgl_ai_kit::Hub;

const TASK: &str = "doc.state.task.hgl-ai.2448";
const LIVE: &str = "20261219-151200-a1b2c3";

fn progress(id: &str, about: Value) -> Value {
    let mut v = example("evt.builder.progress.v1", "step-starts");
    v["body"]["task"] = json!({"repo":about["repo"],"issue":about["issue"]});
    v["env"]["about"] = about;
    v["body"]["work"]["id"] = json!(id);
    v
}

fn on_pr(id: &str, pr: u64) -> Value {
    let head = "a".repeat(40);
    progress(
        id,
        json!({"repo":"hgl-ai","issue":2448,"pr":pr,"head":head}),
    )
}

fn close(pr: u64) -> Value {
    let mut v = close_at(&"a".repeat(40));
    v["env"]["about"] = json!({"repo":"hgl-ai","pr":pr,"head":"a".repeat(40)});
    v
}

/// The builds that `task` shows.
fn shown(task: &Value) -> Vec<&str> {
    rows(&task["progress"])
        .iter()
        .map(|p| p["work"]["id"].as_str().unwrap())
        .collect()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

#[tokio::test]
async fn a_result_of_each_version_ends_its_own_progress_for_good() {
    for (version, name, line, waits) in [
        ("v1", "gate-pass-fresh", "pass", None),
        ("v2", "ready-worker", "pass", Some("test")),
        ("v3", "compiled", "compiled", None),
        ("v3", "compiled-kept", "compiled", None),
        ("v3", "compile-failed", "fail", None),
        ("v4", "ready-merged", "pass", Some("test")),
        ("v4", "ready-head-alone", "pass", Some("test")),
    ] {
        let done = example(&format!("evt.builder.built.{version}"), name);
        let mut about = done["env"]["about"].clone();
        if about["issue"].is_null() {
            about["issue"] = json!(2448);
        }
        let task = format!(
            "doc.state.task.{}.{}",
            about["repo"].as_str().unwrap(),
            about["issue"]
        );
        let first = progress(done["body"]["id"].as_str().unwrap(), about.clone());
        let live = progress(LIVE, about);
        let mut end = example("evt.builder.built.v1", "gate-pass-fresh");
        end["env"]["about"] = json!({"repo":done["body"]["repo"]});
        end["body"]["repo"] = done["body"]["repo"].clone();
        end["body"]["id"] = json!(LIVE);
        let states = replay_steps(&[first.clone(), live, done, first, end]).await;
        let case = format!("{version} {name}");
        assert_eq!(shown(&states[1][&task]).len(), 2, "{case}");
        for state in &states[2..4] {
            assert_eq!(shown(&state[&task]), [LIVE], "{case}");
            assert_eq!(state[&task]["state"]["name"], "BUILDING", "{case}");
        }
        let last = &states[4][&task];
        assert!(shown(last).is_empty(), "{case}");
        assert_eq!(last["state"]["for"].as_str(), waits, "{case}");
        let timeline = &states[2][&task.replace(".task.", ".timeline.")];
        let summary = rows(&timeline["rows"]).last().unwrap()["summary"].clone();
        let summary = summary.as_str().unwrap();
        assert_eq!(summary.split(' ').next(), Some(line), "{case}");
    }
}

#[tokio::test]
async fn progress_that_comes_only_after_its_result_starts_nothing() {
    let done = example("evt.builder.built.v3", "compiled");
    let late = on_pr(done["body"]["id"].as_str().unwrap(), 2421);
    let states = replay_steps(&[done, late]).await;
    assert!(shown(&states[1][TASK]).is_empty());
    assert_eq!(states[1][TASK]["state"]["name"], "QUEUED");
}

#[tokio::test]
async fn a_compiled_gate_leaves_the_wait_for_its_test() {
    let done = example("evt.builder.built.v3", "compiled");
    let mut stop = example("evt.tester.not_run.v1", "no-tester");
    stop["env"]["about"] = done["env"]["about"].clone();
    stop["env"]["about"]["issue"] = json!(2448);
    for field in ["repo", "head", "base_sha", "platform", "arch", "purpose"] {
        stop["body"][field] = done["body"][field].clone();
    }
    stop["body"]["build"] = done["body"]["id"].clone();
    let states = replay_steps(&[stop, done]).await;
    for state in &states {
        assert_eq!(state[TASK]["state"]["for"], "test");
        let pr = &state["doc.state.pr.hgl-ai.2420"];
        assert_eq!(pr["waits"]["platforms"][0]["work"], "test");
    }
}

#[tokio::test]
async fn a_closed_pr_ends_only_the_progress_that_names_it() {
    let stale = on_pr("20261218-164110-a70101", 2420);
    let about = json!({"repo":"hgl-ai","issue":2448,"head":"b".repeat(40)});
    for live in [on_pr(LIVE, 2421), progress(LIVE, about)] {
        let mut done = example("evt.builder.built.v3", "compiled");
        done["env"]["about"] = json!({"repo":"hgl-ai"});
        let mut end = done.clone();
        end["body"]["id"] = json!(LIVE);
        let events = [stale.clone(), live, close(2420), stale.clone(), done, end];
        let states = replay_steps(&events).await;
        assert_eq!(shown(&states[1][TASK]).len(), 2);
        for state in &states[2..5] {
            assert_eq!(shown(&state[TASK]), [LIVE]);
            assert_eq!(state[TASK]["state"]["name"], "BUILDING");
        }
        assert!(shown(&states[5][TASK]).is_empty());
        assert_eq!(states[5][TASK]["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn a_closed_pr_ends_its_progress_also_on_a_task_that_does_not_own_it() {
    let mut read = example("evt.forge.pr.v1", "read");
    read["env"]["about"] = json!({"repo":"hgl-ai","issue":12,"pr":2420,"head":"a".repeat(40)});
    let build = on_pr(LIVE, 2420);
    // The link to the owner is known before and after the progress.
    for events in [
        [read.clone(), build.clone(), read.clone(), close(2420)],
        [build.clone(), read.clone(), read, close(2420)],
    ] {
        let states = replay_steps(&events).await;
        assert_eq!(states[2][TASK]["state"]["name"], "BUILDING");
        assert_eq!(states[3][TASK]["state"]["name"], "QUEUED");
        assert!(shown(&states[3][TASK]).is_empty());
    }
}

#[tokio::test]
async fn a_build_that_a_closure_ended_stays_ended_after_a_reopen() {
    let stale = on_pr("20261218-164110-a70101", 2420);
    let fresh = on_pr(LIVE, 2420);
    let mut open = example("evt.forge.pr.v1", "opened");
    open["env"]["about"] = close(2420)["env"]["about"].clone();
    let mut end = example("evt.builder.built.v3", "compiled");
    end["env"]["about"] = json!({"repo":"hgl-ai"});
    end["body"]["id"] = json!(LIVE);
    // The progress of the old build is known before the closure, or comes during it.
    for first in [[stale.clone(), close(2420)], [close(2420), stale.clone()]] {
        let mut events = first.to_vec();
        events.extend([open.clone(), stale.clone(), fresh.clone()]);
        events.extend([stale.clone(), end.clone(), stale.clone()]);
        let states = replay_steps(&events).await;
        assert_eq!(states[3][TASK]["pr"]["number"], 2420);
        for (n, builds) in [(1, 0), (3, 0), (4, 1), (5, 1), (6, 0), (7, 0)] {
            let task = &states[n][TASK];
            assert_eq!(shown(task), [LIVE][..builds], "{n}");
            assert_eq!(task["state"]["name"] == "BUILDING", builds == 1, "{n}");
        }
    }
}

#[tokio::test]
async fn only_a_contract_that_declares_the_proof_can_say_compiled() {
    for (version, name) in [("v1", "gate-pass-fresh"), ("v2", "ready-failed")] {
        let mut done = example(&format!("evt.builder.built.{version}"), name);
        done["env"]["about"]["issue"] = done["body"]["notify_parts"]["issue"]
            .as_u64()
            .unwrap_or(2448)
            .into();
        done["body"]["status"] = json!("fail");
        done["body"]["proof"] = json!("compiled");
        let key = format!(
            "doc.state.timeline.{}.{}",
            done["body"]["repo"].as_str().unwrap(),
            done["env"]["about"]["issue"]
        );
        let states = replay_steps(&[done]).await;
        let summary = states[0][&key]["rows"][0]["summary"].as_str().unwrap();
        assert!(summary.starts_with("fail"), "{version}: {summary}");
    }
}

/// The progress and the end of a build that the operator asked for, with no seat:
/// one that passed, one that failed and one that was not run.
fn operators_builds() -> Vec<[Value; 2]> {
    let passed = example("evt.builder.built.v1", "iterate-manual-ran");
    let mut failed = passed.clone();
    failed["body"]["status"] = json!("fail");
    failed["body"]["steps"][0]["status"] = json!("fail");
    failed["body"]["steps"][0]["exit"] = json!(1);
    let not_run = example("evt.builder.not_run.v1", "invalid-request");
    let with_progress = |mut end: Value| {
        end["body"].as_object_mut().unwrap().remove("notify");
        end["env"]["about"] = json!({"repo":"hgl-ai","issue":2448,"ask":"operator-ask"});
        let id = end["body"]["id"].as_str().unwrap().to_owned();
        let start = progress(&id, json!({"repo":"hgl-ai","issue":2448}));
        [start, end]
    };
    [passed, failed, not_run].map(with_progress).into()
}

fn issue(kind: &str) -> Value {
    let mut v = example("evt.forge.issue.v1", "closed");
    v["body"] = json!({"kind":kind,"number":2448});
    if kind == "issue-closed" {
        v["body"]["closed_at"] = json!("2026-12-19T10:00:00Z");
    }
    v
}

fn names(states: &[BTreeMap<String, Value>]) -> Vec<&str> {
    let states = states.iter();
    states
        .map(|state| state[TASK]["state"]["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn an_operators_build_leaves_no_building_on_an_open_or_a_closed_issue() {
    for [start, end] in operators_builds() {
        let case = end["env"]["kind"].clone();
        let (open, close) = (issue("issue-opened"), issue("issue-closed"));

        let events = [open.clone(), start.clone(), end.clone()];
        let states = replay_steps(&events).await;
        assert_eq!(names(&states), ["QUEUED", "BUILDING", "QUEUED"], "{case}");
        assert!(shown(&states[2][TASK]).is_empty(), "{case}");
        assert!(states[2][TASK].get("waits").is_none(), "{case}");

        // The issue closes after the build's end, before it, and before its start.
        let events = [start.clone(), end.clone(), close.clone()];
        let states = replay_steps(&events).await;
        assert_eq!(names(&states), ["BUILDING", "QUEUED", "DONE"], "{case}");
        let events = [start.clone(), close.clone(), end.clone()];
        let states = replay_steps(&events).await;
        assert_eq!(names(&states), ["BUILDING", "DONE", "DONE"], "{case}");
        assert!(shown(&states[2][TASK]).is_empty(), "{case}");
        let states = replay_steps(&[close, start, end]).await;
        assert_eq!(names(&states), ["DONE"; 3], "{case}");
    }
}

/// The operator builds a pull request that has no issue under its own number.
#[tokio::test]
async fn a_closed_pull_request_ends_the_task_of_its_own_number() {
    let mut open = close(2448);
    open["body"] = json!({"kind":"pull-request-opened"});
    let mut merged = example("evt.forge.pr.v1", "merged");
    merged["env"]["about"] = open["env"]["about"].clone();
    for [start, end] in operators_builds() {
        let case = end["env"]["kind"].clone();
        for close in [close(2448), merged.clone()] {
            let events = [start.clone(), open.clone(), end.clone(), close.clone()];
            let states = replay_steps(&events).await;
            let want = ["BUILDING", "BUILDING", "QUEUED", "DONE"];
            assert_eq!(names(&states), want, "{case}");
            let timeline = &states[3][&TASK.replace(".task.", ".timeline.")];
            assert!(timeline["done_at"].is_string(), "{case}");

            let events = [start.clone(), close.clone(), end.clone()];
            let states = replay_steps(&events).await;
            assert_eq!(names(&states), ["BUILDING", "DONE", "DONE"], "{case}");
            assert!(shown(&states[2][TASK]).is_empty(), "{case}");

            // The whole build can come after the end of the pull request.
            let events = [open.clone(), close, start.clone(), end.clone()];
            let states = replay_steps(&events).await;
            assert_eq!(names(&states[2..]), ["DONE"; 2], "{case}");
            assert!(shown(&states[3][TASK]).is_empty(), "{case}");
        }
        let events = [start.clone(), close(2448), open.clone(), end];
        let states = replay_steps(&events).await;
        let want = ["BUILDING", "DONE", "BUILDING", "QUEUED"];
        assert_eq!(names(&states), want, "{case}");

        // The close of another pull request ends nothing here.
        let states = replay_steps(&[start, close(2449)]).await;
        assert_eq!(names(&states), ["BUILDING"; 2], "{case}");
    }
}

/// Handle what EVT has at `place`, as its consumer gives it.
async fn deliver(p: &Projector, c: &Ctx, bus: &MemoryHub, place: &Place) {
    let msg = bus.connect("state").read_at(place).await.unwrap().unwrap();
    assert_eq!(p.handle(c, &msg).await, Handled::Done);
}

#[tokio::test]
async fn a_full_read_takes_the_result_that_an_older_build_refused() {
    for [start, mut end] in operators_builds() {
        let case = end["env"]["kind"].clone();
        let id = end["body"]["id"].as_str().unwrap();
        end["env"]["id"] = json!(format!("result-{id}"));
        let mut hubs = Vec::new();
        for refused in [true, false] {
            let (bus, c) = context();
            let mut places = Vec::new();
            let mut other = issue("issue-opened");
            other["body"]["number"] = json!(2449);
            for (n, v) in [&start, &end, &other, &other, &other]
                .into_iter()
                .enumerate()
            {
                let mut v = v.clone();
                if n != 1 {
                    v["env"]["id"] = json!(format!("given-{n}"));
                }
                let kind = v["env"]["kind"].as_str().unwrap().to_owned();
                places.push(bus.inject(&kind, serde_json::to_vec(&v).unwrap()));
            }
            // The older build passes the result by: its index has no trace of it.
            let old = Projector::saving_as("older", 1);
            deliver(&old, &c, &bus, &places[0]).await;
            if !refused {
                deliver(&old, &c, &bus, &places[1]).await;
            }
            deliver(&old, &c, &bus, &places[2]).await;
            let want = if refused { "BUILDING" } else { "QUEUED" };
            let key = "task.hgl-ai.2448";
            assert_eq!(get(&c, key).await["state"]["name"], want, "{case}");

            let new = Projector::saving_every(1);
            deliver(&new, &c, &bus, &places[3]).await;
            let task = get(&c, key).await;
            assert_eq!(task["state"]["name"], "QUEUED", "{case}");
            assert!(task.get("progress").is_none(), "{case}");
            // The saved picture has it, so the next start reads no more than that.
            let counted = rejection::RejectOnce::new(c.hub.clone());
            let again = Ctx {
                unit: "state".into(),
                hub: counted.clone(),
            };
            deliver(&Projector::default(), &again, &bus, &places[4]).await;
            assert!(!saved::entries(&counted).contains(&places[0].seq), "{case}");
            hubs.push(picture(&c).await);
        }
        assert_eq!(hubs[0], hubs[1], "{case}");
    }
}

/// The result is in EVT and was not delivered yet, so a full read leaves it to that.
#[tokio::test]
async fn a_full_read_leaves_a_result_that_is_still_to_come() {
    let [start, mut end] = operators_builds().remove(0);
    let id = end["body"]["id"].as_str().unwrap();
    end["env"]["id"] = json!(format!("result-{id}"));
    let (bus, c) = context();
    let give = |v: &Value| {
        let kind = v["env"]["kind"].as_str().unwrap();
        bus.inject(kind, serde_json::to_vec(v).unwrap())
    };
    let (first, second) = (give(&start), give(&issue("issue-opened")));
    let last = give(&end);
    deliver(&Projector::default(), &c, &bus, &first).await;
    let p = Projector::saving_as("another", 1);
    deliver(&p, &c, &bus, &second).await;
    let key = "task.hgl-ai.2448";
    assert_eq!(get(&c, key).await["state"]["name"], "BUILDING");
    deliver(&p, &c, &bus, &last).await;
    assert_eq!(get(&c, key).await["state"]["name"], "QUEUED");
}

/// What else ended the task stays when its pull request opens again, and an assignment
/// does not open a task whose pull request is closed.
#[tokio::test]
async fn a_pull_request_that_opens_again_undoes_only_its_own_closure() {
    let mut open = close(2448);
    open["body"] = json!({"kind":"pull-request-opened"});
    let [start, _] = operators_builds().remove(0);
    let of_task = |action: &str, seq: u64| {
        let mut v = decision(action, seq);
        v["env"]["about"] = json!({"repo":"hgl-ai","issue":2448});
        v
    };
    let ended = of_task("closed", 88010);
    let (shut, assign) = (close(2448), of_task("assign", 88020));

    for events in [
        [start.clone(), ended.clone(), shut.clone(), open.clone()],
        [start.clone(), shut.clone(), ended, open.clone()],
    ] {
        let states = replay_steps(&events).await;
        let want = ["BUILDING", "DONE", "DONE", "DONE"];
        assert_eq!(names(&states), want);
    }

    let events = [start, shut, assign, open];
    let states = replay_steps(&events).await;
    assert_eq!(names(&states[1..3]), ["DONE"; 2]);
    assert!(states[2][TASK].get("slot").is_none());
    assert_eq!(states[3][TASK]["state"]["name"], "BUILDING");
}

/// The consumer of state gets all that EVT has, and acknowledges it.
async fn acknowledge_all(bus: &MemoryHub, count: usize) {
    use futures::StreamExt;
    let hub = bus.connect("state");
    let filters = ["evt.builder.>".to_owned()];
    let mut given = hub.consume("state", &filters).await.unwrap();
    for _ in 0..count {
        given.next().await.unwrap().unwrap().ack().await.unwrap();
    }
}

#[tokio::test]
async fn a_start_takes_a_refused_result_that_nothing_follows() {
    for [start, mut end] in operators_builds() {
        let case = end["env"]["kind"].clone();
        let id = end["body"]["id"].as_str().unwrap();
        end["env"]["id"] = json!(format!("result-{id}"));
        let (bus, c) = context();
        let give = |v: &Value| {
            let kind = v["env"]["kind"].as_str().unwrap();
            bus.inject(kind, serde_json::to_vec(v).unwrap())
        };
        let (first, last) = (give(&start), give(&end));
        let key = "task.hgl-ai.2448";
        deliver(&Projector::saving_as("older", 1), &c, &bus, &first).await;
        acknowledge_all(&bus, 2).await;
        assert_eq!(get(&c, key).await["state"]["name"], "BUILDING", "{case}");

        for _ in 0..2 {
            let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
            let task = get(&c, key).await;
            assert_eq!(task["state"]["name"], "QUEUED", "{case}");
            assert_eq!(task["folded"]["place"], last.seq, "{case}");
            service.stop().await.unwrap();
        }
    }
}

/// EVT keeps an event for 14 days, and no build runs that long without progress.
#[tokio::test]
async fn a_build_whose_result_has_left_evt_is_over() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let [start, _] = operators_builds().remove(0);
    let give = |v: &Value| {
        let kind = v["env"]["kind"].as_str().unwrap();
        bus.inject(kind, serde_json::to_vec(v).unwrap())
    };
    let first = give(&start);
    let key = "task.hgl-ai.2448";
    deliver(&Projector::saving_as("older", 1), &c, &bus, &first).await;
    for (days, fold, want) in [(14, "one", "BUILDING"), (1, "two", "QUEUED")] {
        clock.advance(chrono::Duration::days(days));
        let mut other = issue("issue-opened");
        other["body"]["number"] = json!(2449);
        other["env"]["id"] = json!(fold);
        let place = give(&other);
        let new = Projector::saving_as(fold, 1);
        deliver(&new, &c, &bus, &place).await;
        assert_eq!(get(&c, key).await["state"]["name"], want);
    }
    assert!(get(&c, key).await.get("progress").is_none());
}

/// State still refuses the result, but the build has ended.
#[tokio::test]
async fn a_result_that_is_refused_again_ends_its_build() {
    let [start, mut end] = operators_builds().remove(0);
    let id = end["body"]["id"].as_str().unwrap();
    end["env"]["id"] = json!(format!("result-{id}"));
    end["body"]["notify"] = Value::Null;
    let (bus, c) = context();
    let give = |v: &Value| {
        let kind = v["env"]["kind"].as_str().unwrap();
        bus.inject(kind, serde_json::to_vec(v).unwrap())
    };
    let first = give(&start);
    give(&end);
    let other = give(&issue("issue-opened"));
    deliver(&Projector::saving_as("older", 1), &c, &bus, &first).await;
    deliver(&Projector::default(), &c, &bus, &other).await;
    let task = get(&c, "task.hgl-ai.2448").await;
    assert_eq!(task["state"]["name"], "QUEUED");
    assert!(task.get("progress").is_none());
}
