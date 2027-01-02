//! End-to-end contract tests for wrong-branch Ready mending (`evt.forge.refused.v1`
//! with `expected_branch` -> `cmd.roles.turn.v5` `request.mend` -> replacement Ready or
//! one-shot failure without an AI turn, hgl-ai#8869).
use super::*;
use hgl_ai_kit::hub::{Answer, Seat};
use std::sync::{Arc, Mutex};

const WORKER_DOC: &str = "doc.bridge.seat.worker.impl.demo.12";
const BRANCH_DOC: &str = "doc.forge.branch.demo.12";
const HEAD: &str = "7d1f3b5a9c2e4f60718293a4b5c6d7e8f9012a3b";
const REMOTE_HEAD: &str = "c0ea2788a5dae72f06120952a7891a478fe0bcc5";
const BUILD_ID: &str = "20270102-100500-b2c3d4";
const RUN_ID: &str = "20270102-101000-a1b2c3";
const CLAIMED_BRANCH: &str = "v3/q12-task";
const WRONG_BRANCH: &str = "q12-assign";

fn impl_seat(issue: u64) -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue,
    }
}

async fn allow_impl_mix(h: &H) {
    let hub = h.p.connect("rules");
    let live = hub.doc_get(RULES).await.unwrap().unwrap();
    let mut next = live.value;
    next["mix"] = json!([{
        "role": "impl",
        "class": "standard",
        "models": [{"model": "model-a", "accounts": ["login"]}]
    }]);
    hub.doc_update(RULES, next, live.revision).await.unwrap();
}

async fn bind_impl(h: &H, host: &str, issue: u64, life: Option<u64>) {
    let mut body = json!({
        "worker": impl_seat(issue),
        "number": 1,
        "host": host,
        "account": "login",
        "model": "model-a",
        "step": format!("step-bind-{issue}"),
    });
    if let Some(life) = life {
        body["life"] = json!(life);
    }
    let coord = h.p.connect("coordinator");
    let until = h.p.clock.now() + chrono::Duration::hours(1);
    let draft = Draft::new("req.bridge.bind", body).id(format!("bind-{issue}"));
    let Answer::Reply(reply) = coord.request(draft, until).await.unwrap() else {
        panic!("bind had no answer");
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
}

async fn bind_and_serve(h: &H, issue: u64) {
    bind_impl(h, PLAYED_HOST, issue, None).await;
    h.p.hub
        .until(|hub| {
            hub.stored().iter().any(|s| {
                s.subject == "evt.bridge.seat"
                    && s.decode()
                        .is_ok_and(|m| m.body["seat"] == json!(impl_seat(issue)))
            })
        })
        .await;
}

fn prepared_mend(request: &Value) -> Value {
    json!({
        "token": "played",
        "prepared": {
            "turn_id": request["turn_id"],
            "binding": request["binding"]["number"],
            "writes": false,
            "start_head": HEAD,
            "session": "none"
        }
    })
}

fn clean_mend_result(request: &Value) -> Value {
    let mend = &request["mend"];
    let mut ready_body = mend["ready"]["body"].clone();
    ready_body["branch"] = mend["branch"]["branch"].clone();
    json!({
        "outcome": "clean",
        "messages": [{
            "kind": "evt.roles.ready",
            "body": ready_body,
            "about": mend["ready"]["env"]["about"]
        }],
        "round_end": {
            "head": HEAD,
            "branch": "task",
            "pushed": true,
            "commits": []
        }
    })
}

fn failed_mend_result(request: &Value, why: &str, pushed: bool) -> Value {
    let mut round_end = json!({
        "head": HEAD,
        "branch": "task",
        "pushed": pushed,
        "commits": []
    });
    if !pushed {
        round_end["refusal"] = json!(why);
    }
    json!({
        "outcome": "failed",
        "messages": [],
        "failure": {
            "why": why,
            "ending": {"kind": "crashed", "why": why},
            "ready_refused": {"head": HEAD, "reason": why},
            "turn_id": request["turn_id"],
            "task": {"repo": "demo", "issue": 12}
        },
        "round_end": round_end
    })
}

async fn seed_claimed_branch(h: &H) {
    h.p.connect("forge")
        .doc_create(
            BRANCH_DOC,
            json!({"repo": "demo", "issue": 12, "branch": CLAIMED_BRANCH, "pr": 40, "life": 0}),
        )
        .await
        .unwrap();
}

async fn seed_passing_tests(h: &H) {
    let mut note = ready_pass(h)["body"].clone();
    note["id"] = json!(RUN_ID);
    note["build"] = json!(BUILD_ID);
    note["repo"] = json!("demo");
    note["head"] = json!(HEAD);
    tester_wrote(&h.p, &json!(impl_seat(12)), "ask-ready-1", &note).await;
}

async fn publish_ready(h: &H, id: &str, body: Value, pr: Option<u64>) {
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let about = kit::About {
        repo: Some("demo".into()),
        issue: Some(12),
        head: Some(HEAD.into()),
        pr,
        ..Default::default()
    };
    let draft = Draft::new("evt.roles.ready", body)
        .id(id)
        .about(about)
        .from_parts(impl_seat(12), "implementor");
    bridge.publish(draft).await.unwrap();
}

async fn publish_refusal(h: &H, id: &str, body: Value, pr: Option<u64>) -> Place {
    let forge = h.p.connect("forge");
    let about = kit::About {
        repo: Some("demo".into()),
        issue: Some(12),
        head: Some(HEAD.into()),
        pr,
        ..Default::default()
    };
    let draft = Draft::new("evt.forge.refused", body).id(id).about(about);
    forge.publish(draft).await.unwrap().place
}

fn mend_refusal_body(ready_id: &str, expected: &str) -> Value {
    json!({
        "ready": ready_id,
        "cause": "branch",
        "expected_branch": expected,
        "to": "worker",
        "line": format!("the task's branch is {expected}, not {WRONG_BRANCH}: the service will mend the clean copy and send the Ready again")
    })
}

#[tokio::test(start_paused = true)]
async fn wrong_branch_refusal_triggers_no_model_mend_and_resubmits_ready_with_kept_tests() {
    let mut h = H::new(json!([])).await;
    let seen_requests: Arc<Mutex<Vec<Value>>> = Default::default();
    let seen = seen_requests.clone();
    h.opts.played_command = Some(Arc::new(move |command, request| {
        if command != "turn" {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        seen.lock().unwrap().push(request.clone());
        Ok(vec![prepared_mend(request), clean_mend_result(request)])
    }));

    seed_passing_tests(&h).await;
    seed_claimed_branch(&h).await;
    let orig_ready_body = json!({
        "text": "The repair keeps the finished work and its passing release run.\n",
        "headline": "A finished change no longer stalls on an old local branch name",
        "branch": WRONG_BRANCH,
        "tested": {"run": RUN_ID, "build": BUILD_ID},
        "rule": {"id": "standard", "rev": 4, "needs": ["tested-alone"]}
    });
    publish_ready(&h, "ready-orig-1", orig_ready_body.clone(), Some(40)).await;

    allow_impl_mix(&h).await;
    let mut running = h.start().await;
    bind_and_serve(&h, 12).await;

    let place = publish_refusal(
        &h,
        "refused-mend-1",
        mend_refusal_body("ready-orig-1", CLAIMED_BRANCH),
        Some(40),
    )
    .await;

    // Wait for the mend turn to end and the refusal to be acked.
    h.p.hub
        .until(|hub| {
            messages(hub, "evt.bridge.turn")
                .iter()
                .any(|m| matches!(m.body["phase"].as_str(), Some("ended" | "failed")))
                && hub.events(&place).contains(&Ev::Ack)
        })
        .await;

    let reqs = seen_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["mend"]["refusal"]["env"]["id"], "refused-mend-1");
    assert_eq!(reqs[0]["mend"]["ready"]["env"]["id"], "ready-orig-1");
    assert_eq!(reqs[0]["mend"]["branch"]["branch"], CLAIMED_BRANCH);
    assert!(reqs[0].get("notes").is_none());
    assert!(reqs[0].get("override").is_none());
    assert!(reqs[0].get("owed").is_none());
    assert!(reqs[0].get("layers").is_none());

    let readies = h.events("evt.roles.ready");
    assert_eq!(readies.len(), 2);
    let resent = &readies[1];
    assert_ne!(resent.env.id, "ready-orig-1");
    assert_eq!(resent.body["branch"], CLAIMED_BRANCH);
    assert_eq!(resent.body["tested"], orig_ready_body["tested"]);
    assert_eq!(resent.body["headline"], orig_ready_body["headline"]);
    assert_eq!(resent.body["text"], orig_ready_body["text"]);
    assert_eq!(resent.body["rule"], orig_ready_body["rule"]);
    assert_eq!(
        resent.env.about.as_ref().unwrap().head.as_deref(),
        Some(HEAD)
    );
    assert_eq!(resent.env.about.as_ref().unwrap().pr, Some(40));

    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2, "{turns:?}");
    let (started, ended) = (&turns[0].body, &turns[1].body);
    assert_eq!(started["phase"], "started");
    assert_eq!(started["mend"], "refused-mend-1");
    assert_eq!(started["notes"], json!([]));
    assert_eq!(started["can_write"], false);
    assert!(started["family"].is_null());
    assert!(started.get("runtime").is_none());
    assert!(started.get("model").is_none());
    assert_eq!(ended["phase"], "ended");
    assert_eq!(ended["outcome"], "clean");
    assert_eq!(ended["mend"], "refused-mend-1");
    assert_eq!(ended["can_write"], false);
    assert!(ended["family"].is_null());
    assert_eq!(ended["end_head"], HEAD);
    assert_eq!(ended["forge_has"], true);
    assert!(ended.get("owed_host").is_none());

    // Restarting bridge does not start a second mend for the same refusal.
    h.check_loop(&mut running).await;
    running.stop().await.unwrap();
    allow_impl_mix(&h).await;
    let mut running = h.start().await;
    h.p.clock.advance(chrono::Duration::seconds(35));
    h.check_loop(&mut running).await;
    assert_eq!(seen_requests.lock().unwrap().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn non_containing_branch_mend_fails_once_with_no_ready_and_no_loop() {
    let mut h = H::new(json!([])).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    h.opts.played_command = Some(Arc::new(move |command, request| {
        if command != "turn" {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        count.fetch_add(1, Ordering::Relaxed);
        let why = format!(
            "the work head {HEAD} does not contain claimed branch {CLAIMED_BRANCH} at head {REMOTE_HEAD}; no further turn starts"
        );
        Ok(vec![
            prepared_mend(request),
            failed_mend_result(request, &why, true),
        ])
    }));

    seed_claimed_branch(&h).await;
    publish_ready(
        &h,
        "ready-div-1",
        json!({"text": "Diverged work.\n", "branch": WRONG_BRANCH}),
        Some(40),
    )
    .await;

    allow_impl_mix(&h).await;
    let mut running = h.start().await;
    bind_and_serve(&h, 12).await;

    let place = publish_refusal(
        &h,
        "refused-div-1",
        mend_refusal_body("ready-div-1", CLAIMED_BRANCH),
        Some(40),
    )
    .await;

    h.p.hub
        .until(|hub| {
            messages(hub, "evt.bridge.turn")
                .iter()
                .any(|m| m.body["phase"] == "failed")
                && hub.events(&place).contains(&Ev::Ack)
        })
        .await;

    // Advance beats: no retry loop starts.
    for _ in 0..3 {
        h.p.clock.advance(chrono::Duration::seconds(31));
        h.check_loop(&mut running).await;
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(h.events("evt.roles.ready").len(), 1);

    let failed = h
        .events("evt.bridge.turn")
        .into_iter()
        .find(|m| m.body["phase"] == "failed")
        .unwrap();
    assert_eq!(failed.body["mend"], "refused-div-1");
    assert_eq!(failed.body["outcome"], "failed");
    assert_eq!(failed.body["ending"]["kind"], "crashed");
    assert_eq!(failed.body["ready_refused"]["head"], HEAD);
    assert!(
        failed.body["ready_refused"]["reason"]
            .as_str()
            .unwrap()
            .contains(REMOTE_HEAD)
    );
    assert_eq!(failed.body["end_head"], HEAD);
    assert_eq!(failed.body["forge_has"], true);
    assert!(failed.body.get("owed_host").is_none());

    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn uncertain_push_mend_omits_forge_has_and_owed_host_and_keeps_private_debt() {
    let mut h = H::new(json!([])).await;
    h.opts.played_command = Some(Arc::new(move |command, request| {
        if command != "turn" {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        if request.get("owed").is_some() {
            // Later private debt recovery attempt also fails cleanly without stating round-end-done.
            return Ok(vec![json!({
                "outcome": "failed",
                "messages": [],
                "failure": {
                    "why": "origin still away",
                    "ending": {"kind": "crashed", "why": "origin still away"},
                    "turn_id": request["turn_id"]
                },
                "owed_end": {
                    "turn": request["owed"]["turn"],
                    "head": HEAD,
                    "pushed": false,
                    "refusal": "origin still away"
                }
            })]);
        }
        let why = "push to claimed branch v3/q12-task did not complete: timed out";
        Ok(vec![
            prepared_mend(request),
            failed_mend_result(request, why, false),
        ])
    }));

    seed_claimed_branch(&h).await;
    publish_ready(
        &h,
        "ready-uncertain-1",
        json!({"text": "Uncertain push.\n", "branch": WRONG_BRANCH}),
        Some(40),
    )
    .await;

    allow_impl_mix(&h).await;
    let running = h.start().await;
    bind_and_serve(&h, 12).await;

    let place = publish_refusal(
        &h,
        "refused-uncertain-1",
        mend_refusal_body("ready-uncertain-1", CLAIMED_BRANCH),
        Some(40),
    )
    .await;

    h.p.hub
        .until(|hub| {
            messages(hub, "evt.bridge.turn")
                .iter()
                .any(|m| m.body["mend"] == "refused-uncertain-1" && m.body["phase"] == "failed")
                && hub.events(&place).contains(&Ev::Ack)
        })
        .await;

    let failed = h
        .events("evt.bridge.turn")
        .into_iter()
        .find(|m| m.body["mend"] == "refused-uncertain-1" && m.body["phase"] == "failed")
        .unwrap();
    assert_eq!(failed.body["end_head"], HEAD);
    assert!(failed.body.get("forge_has").is_none());
    assert!(failed.body.get("owed_host").is_none());
    assert_eq!(failed.body["ready_refused"]["head"], HEAD);
    let doc = h.doc(WORKER_DOC).await;
    assert_eq!(doc["turns"][0]["owed"]["host"], PLAYED_HOST);
    assert_eq!(doc["turns"][0]["owed"]["committed"], HEAD);
    // No round-end-done is ever published for a mend.
    assert!(
        !h.events("evt.bridge.turn")
            .iter()
            .any(|m| m.body["phase"] == "round-end-done")
    );

    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn non_mendable_mismatched_and_other_host_refusals_start_no_mend() {
    let mut h = H::new(json!([])).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    h.opts.played_command = Some(Arc::new(move |command, _| {
        if command == "turn" {
            count.fetch_add(1, Ordering::Relaxed);
        }
        Err(std::io::ErrorKind::NotFound.into())
    }));

    seed_claimed_branch(&h).await;
    let forge = h.p.connect("forge");
    publish_ready(
        &h,
        "ready-skip-1",
        json!({"text": "Work.\n", "branch": WRONG_BRANCH}),
        Some(40),
    )
    .await;

    allow_impl_mix(&h).await;
    let running = h.start().await;
    bind_and_serve(&h, 12).await;

    let mut places = Vec::new();
    // 1. Refusal without expected_branch (cause outside).
    places.push(
        publish_refusal(
            &h,
            "ref-outside",
            json!({"ready": "ready-skip-1", "cause": "outside", "to": "worker", "line": "outside scope", "paths": ["a.rs"]}),
            Some(40),
        )
        .await,
    );
    // 2. Refusal naming main as expected_branch (reader-bad).
    places.push(
        publish_refusal(
            &h,
            "ref-main",
            mend_refusal_body("ready-skip-1", "main"),
            Some(40),
        )
        .await,
    );
    // 3. Refusal whose expected_branch disagrees with doc.forge.branch.
    places.push(
        publish_refusal(
            &h,
            "ref-stale",
            mend_refusal_body("ready-skip-1", "v3/q12-other"),
            Some(40),
        )
        .await,
    );
    // 4. Refusal for a task with no worker on this host (issue 13).
    let p_other = {
        let draft = Draft::new(
            "evt.forge.refused",
            mend_refusal_body("ready-other", "v3/q13-task"),
        )
        .id("ref-other-host")
        .about(kit::About {
            repo: Some("demo".into()),
            issue: Some(13),
            head: Some(HEAD.into()),
            ..Default::default()
        });
        forge.publish(draft).await.unwrap().place
    };
    places.push(p_other);

    h.p.hub
        .until(|hub| places.iter().all(|p| hub.events(p).contains(&Ev::Ack)))
        .await;
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(h.events("evt.bridge.turn").is_empty());

    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn override_ready_mend_preserves_override_field_under_new_envelope_id() {
    let mut h = H::new(json!([])).await;
    h.opts.played_command = Some(Arc::new(move |command, request| {
        if command != "turn" {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(vec![prepared_mend(request), clean_mend_result(request)])
    }));

    seed_claimed_branch(&h).await;
    publish_ready(
        &h,
        "ready-ov-1",
        json!({
            "text": "Override ready.\n",
            "branch": WRONG_BRANCH,
            "override": "ov-req-8869"
        }),
        Some(40),
    )
    .await;

    allow_impl_mix(&h).await;
    let running = h.start().await;
    bind_and_serve(&h, 12).await;

    let place = publish_refusal(
        &h,
        "refused-ov-1",
        mend_refusal_body("ready-ov-1", CLAIMED_BRANCH),
        Some(40),
    )
    .await;

    h.p.hub
        .until(|hub| {
            messages(hub, "evt.roles.ready").len() == 2 && hub.events(&place).contains(&Ev::Ack)
        })
        .await;

    let readies = h.events("evt.roles.ready");
    assert_ne!(readies[1].env.id, "ready-ov-1");
    assert_eq!(readies[1].body["branch"], CLAIMED_BRANCH);
    assert_eq!(readies[1].body["override"], "ov-req-8869");

    running.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn queued_mend_does_not_starve_closing_note() {
    let mut h = H::new(json!([])).await;
    let seen_requests: Arc<Mutex<Vec<Value>>> = Default::default();
    let seen = seen_requests.clone();
    h.opts.played_command = Some(Arc::new(move |command, request| {
        if command != "turn" {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        seen.lock().unwrap().push(request.clone());
        if request.get("mend").is_some() {
            return Ok(vec![prepared_mend(request), clean_mend_result(request)]);
        }
        Ok(vec![
            prepared_mend(request),
            json!({
                "outcome": "clean",
                "messages": [],
                "round_end": {"head": HEAD, "branch": "task", "pushed": true, "commits": []}
            }),
        ])
    }));

    seed_claimed_branch(&h).await;
    publish_ready(
        &h,
        "ready-close-1",
        json!({"text": "Work.\n", "branch": WRONG_BRANCH}),
        Some(40),
    )
    .await;

    allow_impl_mix(&h).await;
    let running = h.start().await;
    bind_and_serve(&h, 12).await;

    // Deliver a closing note and a mend refusal together; the closing note must run and end the task.
    let close_draft = Draft::new("note.closed", json!({"reason": "closed"}))
        .id("close-note-1")
        .about(kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        });
    let close_place =
        h.p.connect("coordinator")
            .send_note_to(&impl_seat(12), close_draft)
            .await
            .unwrap()
            .place;
    let refusal_place = publish_refusal(
        &h,
        "refused-close-1",
        mend_refusal_body("ready-close-1", CLAIMED_BRANCH),
        Some(40),
    )
    .await;

    h.p.hub
        .until(|hub| {
            hub.events(&close_place).contains(&Ev::Ack)
                && hub.events(&refusal_place).contains(&Ev::Ack)
        })
        .await;

    // The closing note must run without being starved by the queued mend.
    let reqs = seen_requests.lock().unwrap().clone();
    assert!(
        reqs.iter()
            .any(|r| r["notes"][0]["note"]["env"]["id"] == "close-note-1"),
        "{reqs:?}"
    );
    running.stop().await.unwrap();
    h.check();
}
