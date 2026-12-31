//! Builder progress ends with its result, of any version, or with its PR.
use super::*;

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
