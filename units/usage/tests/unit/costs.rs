//! Per-pull-request cost folding (`doc.usage.cost.v1`, hgl-ai#2398, hgl-ai#2449, hgl-ai#5369),
//! with the contracts' examples as input.

use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{About, Ctx, Draft, Handled, Hub, Message, ScriptedClock, Unit};
use hgl_ai_usage::cost::{self, cost_doc_name};
use hgl_ai_usage::{UsageService, schema};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::tasks::inputs;

const HEAD_1: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
const HEAD_2: &str = "7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b";
const MERGE_1: &str = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
const MERGE_2: &str = "5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f80";

struct Bench {
    bus: MemoryHub,
    clock: ScriptedClock,
    ctx: Ctx,
    svc: UsageService,
}

fn example(path: &str) -> Value {
    let whole: Value = serde_json::from_str(&inputs::CONTRACTS[path]).unwrap();
    whole["body"].clone()
}

fn bench() -> Bench {
    let (bus, clock) = MemoryHub::scripted();
    bus.unit("bridge", "bridge", true);
    bus.grant("bridge", "evt.roles.>");
    let ctx = Ctx {
        unit: "usage".into(),
        hub: Arc::new(bus.connect("usage")),
    };
    Bench {
        bus,
        clock,
        ctx,
        svc: UsageService::default(),
    }
}

fn about(repo: &str, issue: Option<u64>, pr: Option<u64>, head: Option<&str>) -> About {
    About {
        repo: Some(repo.to_owned()),
        issue,
        pr,
        head: head.map(str::to_owned),
        ..About::default()
    }
}

fn event(kind: &str, v: u32, id: &str, about: About, body: Value) -> Draft {
    Draft::new(kind, body).v(v).id(id).about(about)
}

fn bare_event(kind: &str, v: u32, id: &str, body: Value) -> Draft {
    Draft::new(kind, body).v(v).id(id)
}

impl Bench {
    async fn publish(&self, sender: &str, stamp: &str, draft: Draft) -> Message {
        self.clock.set(parse_stamp(stamp).unwrap());
        let peer = self.bus.connect(sender);
        let receipt = peer.publish(draft).await.unwrap();
        peer.fetch(&receipt.id).await.unwrap().unwrap()
    }

    async fn give(&self, sender: &str, stamp: &str, draft: Draft) -> Message {
        let msg = self.publish(sender, stamp, draft).await;
        let handled = self.svc.handle(&self.ctx, &msg).await;
        assert_eq!(handled, Handled::Done, "{}", msg.env.id);
        msg
    }

    async fn cost(&self, repo: &str, pr: u64) -> Option<Value> {
        let key = cost_doc_name(repo, pr).unwrap();
        let doc = self.ctx.hub.doc_get(&key).await.unwrap()?;
        assert!(schema::accepts("doc.usage.cost.v1", &doc.value), "{key}");
        Some(doc.value)
    }
}

fn worker_turn(id: &str, role: &str, seat_role: &str, issue: u64, head: Option<&str>) -> Value {
    let mut body = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    body["id"] = json!(id);
    body["role"] = json!(role);
    body["seat"] = json!({"kind": "worker", "role": seat_role, "repo": "demo", "issue": issue});
    body["task"] = json!({"repo": "demo", "issue": issue});
    body["target"] = json!({"kind": "tree", "repo": "demo", "issue": issue});
    if let Some(head) = head {
        body["can_write"] = json!(true);
        body["end_head"] = json!(head);
    } else {
        body["can_write"] = json!(false);
        body.as_object_mut().unwrap().remove("end_head");
    }
    body
}

fn worker_run(turn: &str, seat_role: &str, issue: u64, input: Value, output: Value) -> Value {
    let mut body = example("roles/evt.roles.run.v2.examples/ok/v3-binding-1.json");
    body["seat"] = json!({"kind": "worker", "role": seat_role, "repo": "demo", "issue": issue});
    body["task"] = json!({"repo": "demo", "issue": issue});
    body["turn"] = json!(turn);
    body["input_tokens"] = input;
    body["output_tokens"] = output;
    body
}

fn receipt_body(pr: u64, head: &str, verdict: &str) -> Value {
    let mut body = example("roles/evt.roles.receipt.v2.examples/ok/findings.json");
    body["repo"] = json!("demo");
    body["pr"] = json!(pr);
    body["head"] = json!(head);
    body["verdict"] = json!(verdict);
    body
}

fn landed_body(merge_commit: &str) -> Value {
    let mut body = example("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
    body["merge"]["merge_commit"] = json!(merge_commit);
    body["merge"]["resulting_main"] = json!(merge_commit);
    body
}

/// Full lifecycle: turns (implementor, refused v3 reviewer, clean reviewer, deputy),
/// summed runs with 12-hex account fingerprint and provider, a control run without `about`
/// joining its deputy turn by turn ID, unknown tokens, two review rounds, landing metadata,
/// escaped defect, zero-write replay, and reverse-order replay.
#[tokio::test]
async fn full_pr_lifecycle_folds_turns_reviews_landing_escaped_and_is_order_independent() {
    let b = bench();
    let t_impl = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let t_rev_fail = "20261219T100000Z-host-a-review-final-demo-12-1-1";
    let t_rev_ok = "20261219T113430Z-host-a-review-final-demo-12-2-2";
    let t_deputy = "20261219T120000Z-host-a-deputy-1-1";

    let mut rev_fail = example("bridge/evt.bridge.turn.v3.examples/ok/failed-refused-review.json");
    rev_fail["id"] = json!(t_rev_fail);
    rev_fail["host"] = json!("host-a");

    let mut rev_ok = example("bridge/evt.bridge.turn.v2.examples/ok/ended-with-effort.json");
    rev_ok["id"] = json!(t_rev_ok);
    rev_ok["host"] = json!("host-a");

    let mut deputy_turn = example("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json");
    deputy_turn["id"] = json!(t_deputy);
    let mut deputy_run = example("roles/evt.roles.run.v2.examples/ok/v3-with-turn.json");
    deputy_run["turn"] = json!(t_deputy);
    deputy_run["input_tokens"] = json!(500);
    deputy_run["output_tokens"] = json!(80);

    let task12 = || about("demo", Some(12), None, None);
    let pr40 = || about("demo", None, Some(40), None);
    let mut given = Vec::new();

    // Turn and two runs arrive before the PR is opened (linked later via HEAD_1).
    let turn_impl = worker_turn(t_impl, "implementor", "impl", 12, Some(HEAD_1));
    let d = event("evt.bridge.turn", 2, "turn-impl", task12(), turn_impl);
    given.push(b.give("bridge.host-a", "20261219T085000Z", d).await);
    let r1 = worker_run(t_impl, "impl", 12, json!(100_000), json!(5_000));
    let d = event("evt.roles.run", 2, "run-impl-1", task12(), r1);
    given.push(b.give("bridge.host-a", "20261219T084000Z", d).await);
    let r2 = worker_run(t_impl, "impl", 12, json!(20_000), json!(1_400));
    let d = event("evt.roles.run", 2, "run-impl-2", task12(), r2);
    given.push(b.give("bridge.host-a", "20261219T084900Z", d).await);
    assert!(b.cost("demo", 40).await.is_none());

    // Forge opens PR 40 at HEAD_1 without naming about.issue; HEAD_1 links it to task 12.
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let open_about = about("demo", None, Some(40), Some(HEAD_1));
    let d = event("evt.forge.pr", 1, "pr-open", open_about, opened);
    given.push(b.give("forge", "20261219T085100Z", d).await);

    // Reviewer v3 refused turn (no runs -> null tokens), then clean reviewer turn + unknown run.
    let d = event("evt.bridge.turn", 3, "turn-rev-fail", task12(), rev_fail);
    given.push(b.give("bridge.host-a", "20261219T101000Z", d).await);
    let d = event("evt.bridge.turn", 2, "turn-rev-ok", task12(), rev_ok);
    given.push(b.give("bridge.host-a", "20261219T114430Z", d).await);
    let rev_run = worker_run(t_rev_ok, "review-final", 12, Value::Null, Value::Null);
    let d = event("evt.roles.run", 2, "run-rev-unknown", task12(), rev_run);
    given.push(b.give("bridge.host-a", "20261219T114400Z", d).await);

    // Direct deputy turn (about.pr = 40) and deputy run WITHOUT env.about (real roles/bridge).
    let d = event("evt.bridge.turn", 2, "turn-deputy", pr40(), deputy_turn);
    given.push(b.give("bridge.host-a", "20261219T120500Z", d).await);
    let d = bare_event("evt.roles.run", 2, "run-deputy", deputy_run);
    given.push(b.give("bridge.host-a", "20261219T120400Z", d).await);

    // Two review rounds.
    let r1_about = about("demo", Some(12), Some(40), Some(HEAD_1));
    let body = receipt_body(40, HEAD_1, "findings");
    let d = event("evt.roles.receipt", 2, "rcpt-1", r1_about, body);
    given.push(b.give("bridge.host-a", "20261219T101500Z", d).await);
    let r2_about = about("demo", Some(12), Some(40), Some(HEAD_2));
    let body = receipt_body(40, HEAD_2, "clean");
    let d = event("evt.roles.receipt", 2, "rcpt-2", r2_about.clone(), body);
    given.push(b.give("bridge.host-a", "20261219T114500Z", d).await);

    // Landed.
    let body = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "land-40", r2_about, body);
    given.push(b.give("lander", "20261219T123000Z", d).await);

    // Escaped defect traced to PR 40 (about.issue = 50 is the defect, must not overwrite task 12).
    let esc_about = about("demo", Some(50), Some(40), Some(HEAD_2));
    let traced = example("roles/evt.roles.escaped.v1.examples/ok/traced.json");
    let d = event("evt.roles.escaped", 1, "esc-40", esc_about, traced);
    given.push(b.give("bridge.host-a", "20261220T090000Z", d).await);

    let whole = b.cost("demo", 40).await.unwrap();
    assert_eq!(whole["repo"], "demo");
    assert_eq!(whole["pr"], 40);
    assert_eq!(whole["task"], json!({"repo": "demo", "issue": 12}));
    assert_eq!(whole["review_rounds"], 2);
    assert_eq!(whole["escaped"], 1);
    assert_eq!(
        whole["landed"],
        json!({"merge_commit": MERGE_1, "at": "20261219T123000Z"})
    );
    assert_eq!(whole["folded"]["id"], "esc-40");

    let turns = whole["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[0]["id"], t_impl);
    assert_eq!(turns[0]["seat"], "impl");
    assert_eq!(turns[0]["role"], "implementor");
    assert_eq!(turns[0]["runtime"], "claude");
    assert_eq!(turns[0]["family"], "claude");
    assert_eq!(turns[0]["model"], "claude-opus-5-5");
    assert_eq!(turns[0]["account"], "5e1f0c2a9b77");
    assert_eq!(turns[0]["provider"], "claude");
    assert_eq!(turns[0]["started_at"], "20261219T083000Z");
    assert_eq!(turns[0]["ended_at"], "20261219T085000Z");
    assert_eq!(turns[0]["duration_ms"], 1_200_000);
    assert_eq!(turns[0]["outcome"], "clean");
    assert_eq!(turns[0]["input_tokens"], 120_000);
    assert_eq!(turns[0]["output_tokens"], 6_400);
    assert_eq!(turns[1]["id"], t_rev_fail);
    assert_eq!(turns[1]["seat"], "review-final");
    assert_eq!(turns[1]["outcome"], "failed");
    assert!(turns[1].get("account").is_none());
    assert!(turns[1].get("duration_ms").is_none());
    assert_eq!(turns[1]["input_tokens"], Value::Null);
    assert_eq!(turns[1]["output_tokens"], Value::Null);
    assert_eq!(turns[2]["id"], t_rev_ok);
    assert_eq!(turns[2]["account"], "5e1f0c2a9b77");
    assert_eq!(turns[2]["input_tokens"], Value::Null);
    assert_eq!(turns[2]["output_tokens"], Value::Null);
    // Deputy turn joined with its about-less control run by turn ID.
    assert_eq!(turns[3]["id"], t_deputy);
    assert_eq!(turns[3]["seat"], "deputy");
    assert_eq!(turns[3]["role"], "deputy");
    assert_eq!(turns[3]["account"], "5e1f0c2a9b77");
    assert_eq!(turns[3]["provider"], "claude");
    assert_eq!(turns[3]["input_tokens"], 500);
    assert_eq!(turns[3]["output_tokens"], 80);

    // Replaying all events on a fresh service writes nothing.
    let writes = b.bus.writes().len();
    let again = UsageService::default();
    for msg in &given {
        assert_eq!(again.handle(&b.ctx, msg).await, Handled::Done);
    }
    assert_eq!(b.bus.writes().len(), writes);
    assert_eq!(b.cost("demo", 40).await.unwrap(), whole);

    // Replaying in reverse order on a fresh hub yields the exact same document.
    let other = bench();
    for msg in given.iter().rev() {
        assert_eq!(other.svc.handle(&other.ctx, msg).await, Handled::Done);
    }
    assert_eq!(other.cost("demo", 40).await.unwrap(), whole);
}

/// Unknown token readings stay null: any side with an unknown reading in a multi-run turn
/// stays null rather than reporting an incomplete sum as an exact total.
#[tokio::test]
async fn unknown_token_readings_stay_null_and_incomplete_sides_stay_null() {
    let b = bench();
    let at = "20261219T090000Z";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let open_about = about("demo", Some(12), Some(40), Some(HEAD_1));
    let d = event("evt.forge.pr", 1, "pr-open", open_about, opened);
    b.give("forge", at, d).await;

    let ids = [
        "20261219T090000Z-host-a-impl-demo-12-1-1",
        "20261219T090100Z-host-a-impl-demo-12-1-2",
        "20261219T090200Z-host-a-impl-demo-12-1-3",
        "20261219T090300Z-host-a-impl-demo-12-1-4",
        "20261219T090400Z-host-a-impl-demo-12-1-5",
    ];
    let task12 = || about("demo", Some(12), None, None);
    for (n, id) in ids.iter().enumerate() {
        let body = worker_turn(id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, &format!("t-{n}"), task12(), body);
        b.give("bridge.host-a", at, d).await;
    }
    // Turn 1: no runs. Turn 2: null/null. Turn 3: 100/null.
    // Turn 4: 100/null + 50/12 -> 150/null. Turn 5: 100/8 + 50/12 -> 150/20.
    for (eid, turn, input, output) in [
        ("r-2", ids[1], Value::Null, Value::Null),
        ("r-3", ids[2], json!(100), Value::Null),
        ("r-4a", ids[3], json!(100), Value::Null),
        ("r-4b", ids[3], json!(50), json!(12)),
        ("r-5a", ids[4], json!(100), json!(8)),
        ("r-5b", ids[4], json!(50), json!(12)),
    ] {
        let body = worker_run(turn, "impl", 12, input, output);
        let d = event("evt.roles.run", 2, eid, task12(), body);
        b.give("bridge.host-a", at, d).await;
    }

    let doc = b.cost("demo", 40).await.unwrap();
    let turns = doc["turns"].as_array().unwrap();
    let pairs: Vec<_> = turns
        .iter()
        .map(|t| (t["input_tokens"].clone(), t["output_tokens"].clone()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (Value::Null, Value::Null),
            (Value::Null, Value::Null),
            (json!(100), Value::Null),
            (json!(150), Value::Null),
            (json!(150), json!(20)),
        ]
    );
}

/// A batch review receipt increments `review_rounds` on each member PR once, including when
/// the batch carries an extra top-level `pr` field allowed by the schema.
#[tokio::test]
async fn batch_receipt_counts_one_review_round_per_member_pr() {
    let b = bench();
    let mut body = example("roles/evt.roles.receipt.v2.examples/ok/batch.json");
    body["pr"] = json!(41);
    body["members"] = json!([
        {"pr": 41, "head": HEAD_1, "verdict": "clean", "evidence": "ok"},
        {"pr": 42, "head": HEAD_2, "verdict": "clean", "evidence": "ok"},
    ]);
    body["tip"] = json!(HEAD_2);
    let batch_about = about("demo", None, None, Some(HEAD_2));
    let d = event("evt.roles.receipt", 2, "batch-1", batch_about, body);
    let msg = b.give("bridge.host-a", "20261219T120000Z", d).await;
    assert_eq!(b.svc.handle(&b.ctx, &msg).await, Handled::Done);

    for pr in [41, 42] {
        let doc = b.cost("demo", pr).await.unwrap();
        assert_eq!(doc["review_rounds"], 1);
        assert!(doc.get("task").is_none());
    }
}

/// When a task has multiple linked PRs, turns explicitly about PR 41 and unassigned turns
/// after PR 40 lands are not leaked onto PR 40.
#[tokio::test]
async fn per_turn_pr_scoping_and_post_landing_isolation() {
    let b = bench();
    let t40 = "20261219T090000Z-host-a-impl-demo-12-1-1";
    let t41_explicit = "20261219T093000Z-host-a-impl-demo-12-1-2";
    let t41_post_land = "20261219T110000Z-host-a-review-demo-12-1-3";

    let opened = || example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let mut events = Vec::new();
    let d = event(
        "evt.forge.pr",
        1,
        "open-40",
        about("demo", Some(12), Some(40), Some(HEAD_1)),
        opened(),
    );
    events.push(b.give("forge", "20261219T085000Z", d).await);
    let d = event(
        "evt.forge.pr",
        1,
        "open-41",
        about("demo", Some(12), Some(41), Some(HEAD_2)),
        opened(),
    );
    events.push(b.give("forge", "20261219T085500Z", d).await);

    // Turn 1 writes HEAD_1 (belongs to PR 40).
    let body = worker_turn(t40, "implementor", "impl", 12, Some(HEAD_1));
    let d = event(
        "evt.bridge.turn",
        2,
        "t-40",
        about("demo", Some(12), None, None),
        body,
    );
    events.push(b.give("bridge.host-a", "20261219T090500Z", d).await);

    // Turn 2 is explicitly about PR 41 before PR 40 lands -> must NOT appear on PR 40.
    let body = worker_turn(t41_explicit, "implementor", "impl", 12, None);
    let d = event(
        "evt.bridge.turn",
        2,
        "t-41-exp",
        about("demo", Some(12), Some(41), None),
        body,
    );
    events.push(b.give("bridge.host-a", "20261219T093500Z", d).await);

    // PR 40 lands.
    let body = landed_body(MERGE_1);
    let d = event(
        "evt.lander.landed",
        1,
        "land-40",
        about("demo", Some(12), Some(40), Some(HEAD_1)),
        body,
    );
    events.push(b.give("lander", "20261219T100000Z", d).await);

    // Turn 3 is unassigned and ends after PR 40 landed -> must go to PR 41, NOT PR 40.
    let body = worker_turn(t41_post_land, "reviewer", "review", 12, None);
    let d = event(
        "evt.bridge.turn",
        2,
        "t-41-post",
        about("demo", Some(12), None, None),
        body,
    );
    events.push(b.give("bridge.host-a", "20261219T110500Z", d).await);

    let doc40 = b.cost("demo", 40).await.unwrap();
    let doc41 = b.cost("demo", 41).await.unwrap();
    let ids40: Vec<_> = doc40["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    let ids41: Vec<_> = doc41["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids40, [t40]);
    assert_eq!(doc40["folded"]["id"], "land-40");
    assert_eq!(ids41, [t41_explicit, t41_post_land]);
    assert_eq!(doc41["folded"]["id"], "t-41-post");

    // Reverse order yields identical documents for both PRs.
    let other = bench();
    for msg in events.iter().rev() {
        assert_eq!(other.svc.handle(&other.ctx, msg).await, Handled::Done);
    }
    assert_eq!(other.cost("demo", 40).await.unwrap(), doc40);
    assert_eq!(other.cost("demo", 41).await.unwrap(), doc41);
}

/// Two PRs sharing the same branch SHA with explicit issue bindings keep their own tasks
/// and do not cross-pollinate turns.
#[tokio::test]
async fn explicit_issue_overrides_shared_branch_sha() {
    let b = bench();
    let at = "20261219T100000Z";
    let t12 = "20261219T090000Z-host-a-impl-demo-12-1-1";
    let t13 = "20261219T091000Z-host-a-impl-demo-13-1-1";
    let opened = || example("forge/evt.forge.pr.v1.examples/ok/opened.json");

    let mut events = Vec::new();
    let body = worker_turn(t12, "implementor", "impl", 12, Some(HEAD_1));
    let d = event(
        "evt.bridge.turn",
        2,
        "turn-12",
        about("demo", Some(12), None, None),
        body,
    );
    events.push(b.give("bridge.host-a", at, d).await);
    let body = worker_turn(t13, "implementor", "impl", 13, Some(HEAD_1));
    let d = event(
        "evt.bridge.turn",
        2,
        "turn-13",
        about("demo", Some(13), None, None),
        body,
    );
    events.push(b.give("bridge.host-a", at, d).await);
    let d = event(
        "evt.forge.pr",
        1,
        "pr-40",
        about("demo", Some(12), Some(40), Some(HEAD_1)),
        opened(),
    );
    events.push(b.give("forge", at, d).await);
    let d = event(
        "evt.forge.pr",
        1,
        "pr-41",
        about("demo", Some(13), Some(41), Some(HEAD_1)),
        opened(),
    );
    events.push(b.give("forge", at, d).await);

    let doc40 = b.cost("demo", 40).await.unwrap();
    let doc41 = b.cost("demo", 41).await.unwrap();
    assert_eq!(doc40["task"], json!({"repo": "demo", "issue": 12}));
    assert_eq!(doc40["turns"].as_array().unwrap().len(), 1);
    assert_eq!(doc40["turns"][0]["id"], t12);
    assert_eq!(doc41["task"], json!({"repo": "demo", "issue": 13}));
    assert_eq!(doc41["turns"].as_array().unwrap().len(), 1);
    assert_eq!(doc41["turns"][0]["id"], t13);

    let other = bench();
    for msg in events.iter().rev() {
        assert_eq!(other.svc.handle(&other.ctx, msg).await, Handled::Done);
    }
    assert_eq!(other.cost("demo", 40).await.unwrap(), doc40);
    assert_eq!(other.cost("demo", 41).await.unwrap(), doc41);
}

/// Head-only `evt.roles.escaped` resolves ONLY against landed PRs (never unlanded PRs
/// sharing a commit) and picks a single deterministic landing when two PRs land at a head.
#[tokio::test]
async fn head_only_escaped_resolves_against_landed_prs_only() {
    for (label, target_sha) in [("branch-head", HEAD_1), ("merge-commit", MERGE_1)] {
        let mut docs = Vec::new();
        for escaped_first in [false, true] {
            let b = bench();
            let land_about = about("demo", Some(12), Some(40), Some(HEAD_1));
            let body = landed_body(MERGE_1);
            let d = event("evt.lander.landed", 1, "land-1", land_about, body);
            let land_msg = b.publish("lander", "20261219T120000Z", d).await;

            // Another PR opens at HEAD_1 (unlanded) -> must NEVER receive the escape.
            let open_about = about("demo", Some(13), Some(41), Some(HEAD_1));
            let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
            let d = event("evt.forge.pr", 1, "open-41", open_about, opened);
            let open_msg = b.publish("forge", "20261219T123000Z", d).await;

            let esc_about = about("demo", Some(99), None, Some(target_sha));
            let esc_body = json!({"text": "traced by commit"});
            let d = event("evt.roles.escaped", 1, "esc-1", esc_about, esc_body);
            let esc_msg = b.publish("bridge.host-a", "20261220T120000Z", d).await;

            // Later PR 42 also lands at HEAD_1 after the escape -> escape stays on PR 40.
            let land2_about = about("demo", Some(14), Some(42), Some(HEAD_1));
            let body = landed_body(MERGE_2);
            let d = event("evt.lander.landed", 1, "land-2", land2_about, body);
            let land2_msg = b.publish("lander", "20261221T120000Z", d).await;

            let order = if escaped_first {
                [&land2_msg, &esc_msg, &open_msg, &land_msg]
            } else {
                [&land_msg, &open_msg, &esc_msg, &land2_msg]
            };
            for msg in order {
                let handled = b.svc.handle(&b.ctx, msg).await;
                assert_eq!(handled, Handled::Done, "{label}");
            }
            let doc40 = b.cost("demo", 40).await.unwrap();
            let doc41 = b.cost("demo", 41).await.unwrap();
            let doc42 = b.cost("demo", 42).await.unwrap();
            assert_eq!(doc40["escaped"], 1, "{label} ({escaped_first})");
            assert!(doc41.get("escaped").is_none(), "{label} ({escaped_first})");
            assert!(doc42.get("escaped").is_none(), "{label} ({escaped_first})");
            docs.push((doc40, doc41, doc42));
        }
        assert_eq!(docs[0], docs[1], "{label}");
    }
}

/// Unchanged `start_head == end_head` and `evt.forge.pr` `pull-request-merged` do not
/// falsely link an unrelated task or set `landed`.
#[tokio::test]
async fn unchanged_head_and_merge_commit_do_not_falsely_link_another_task() {
    let b = bench();
    let at = "20261219T120000Z";
    let mut merged = example("forge/evt.forge.pr.v1.examples/ok/merged.json");
    merged["merge"]["merge_commit"] = json!(MERGE_1);
    merged["merge"]["resulting_main"] = json!(MERGE_1);
    let m_about = about("demo", Some(10), Some(34), Some(HEAD_1));
    let d = event("evt.forge.pr", 1, "forge-merge-34", m_about, merged);
    b.give("forge", at, d).await;
    let doc = b.cost("demo", 34).await.unwrap();
    assert!(doc.get("landed").is_none());

    let mut idle = worker_turn(
        "20261219T130000Z-host-a-impl-demo-11-1-1",
        "implementor",
        "impl",
        11,
        Some(MERGE_1),
    );
    idle["start_head"] = json!(MERGE_1);
    let t_about = about("demo", Some(11), None, None);
    let d = event("evt.bridge.turn", 2, "turn-11", t_about, idle);
    b.give("bridge.host-a", "20261219T130000Z", d).await;

    let doc = b.cost("demo", 34).await.unwrap();
    assert_eq!(doc["task"], json!({"repo": "demo", "issue": 10}));
    assert_eq!(doc["turns"], json!([]));
}

/// `round-end-done` joins `from_turn` to its owing turn, advances `folded` even when
/// completion arrives after PR open, and ignores stationary debts (`end_head == start_head`).
/// Also checks `designer` role omission, `start-failed` model omission, long model cutting,
/// and `key_token` repo encoding.
#[tokio::test]
async fn round_end_done_join_folded_stationary_guard_and_schema_edge_cases() {
    let at = "20261219T100000Z";
    let task12 = || about("demo", Some(12), None, None);

    // Owing turn (no end_head yet, start_head = HEAD_1), PR open at HEAD_2, then round-end-done.
    let mut owed = example("bridge/evt.bridge.turn.v2.examples/ok/failed-round-end-owed.json");
    owed.as_object_mut().unwrap().remove("end_head");
    let red = example("bridge/evt.bridge.turn.v2.examples/ok/round-end-done.json");
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");

    let mut docs = Vec::new();
    for reverse in [false, true] {
        let b = bench();
        let b1 = owed.clone();
        let d1 = event("evt.bridge.turn", 2, "evt-0111-7c1e", task12(), b1);
        let m1 = b.publish("bridge.host-a", at, d1).await;
        let open_about = about("demo", None, Some(40), Some(HEAD_2));
        let b2 = opened.clone();
        let d2 = event("evt.forge.pr", 1, "pr-40", open_about, b2);
        let m2 = b.publish("forge", at, d2).await;
        let b3 = red.clone();
        let d3 = event("evt.bridge.turn", 2, "evt-0112-7c1e", task12(), b3);
        let m3 = b.publish("bridge.host-a", at, d3).await;
        let order = if reverse {
            [&m3, &m2, &m1]
        } else {
            [&m1, &m2, &m3]
        };
        for msg in order {
            assert_eq!(b.svc.handle(&b.ctx, msg).await, Handled::Done);
        }
        let doc = b.cost("demo", 40).await.unwrap();
        assert_eq!(doc["task"], json!({"repo": "demo", "issue": 12}));
        assert_eq!(doc["turns"].as_array().unwrap().len(), 1);
        assert_eq!(doc["folded"]["id"], "evt-0112-7c1e");
        docs.push(doc);
    }
    assert_eq!(docs[0], docs[1]);

    // Stationary round-end-done (end_head == start_head == HEAD_2) must NOT attach task 15.
    let b = bench();
    let d = event(
        "evt.forge.pr",
        1,
        "pr-40",
        about("demo", None, Some(40), Some(HEAD_2)),
        opened.clone(),
    );
    b.give("forge", at, d).await;
    let mut stat_owed = owed.clone();
    stat_owed["id"] = json!("20261219T090000Z-host-a-impl-demo-15-1-1");
    stat_owed["seat"] = json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 15});
    stat_owed["task"] = json!({"repo": "demo", "issue": 15});
    stat_owed["target"] = json!({"kind": "tree", "repo": "demo", "issue": 15});
    stat_owed["start_head"] = json!(HEAD_2);
    let mut stat_red = red.clone();
    stat_red["id"] = json!("20261219T090000Z-host-a-impl-demo-15-1-1");
    stat_red["seat"] = json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 15});
    stat_red["task"] = json!({"repo": "demo", "issue": 15});
    stat_red["from_turn"] = json!("stat-owed");
    stat_red["end_head"] = json!(HEAD_2);
    let task15 = || about("demo", Some(15), None, None);
    let d = event("evt.bridge.turn", 2, "stat-owed", task15(), stat_owed);
    b.give("bridge.host-a", at, d).await;
    let d = event("evt.bridge.turn", 2, "stat-red", task15(), stat_red);
    b.give("bridge.host-a", at, d).await;
    let doc = b.cost("demo", 40).await.unwrap();
    assert!(doc.get("task").is_none());
    assert_eq!(doc["turns"], json!([]));

    // Designer role omitted, start-failed omits model, 129-char model cut, underscore repo key.
    let b = bench();
    let d = event(
        "evt.forge.pr",
        1,
        "pr-40",
        about("demo", Some(12), Some(40), Some(HEAD_2)),
        opened,
    );
    b.give("forge", at, d).await;

    let t_design = "20261219T100100Z-host-a-designer-demo-12-1-1";
    let mut design = example("bridge/evt.bridge.turn.v2.examples/ok/ended-escalate-by-topic.json");
    design["id"] = json!(t_design);
    design["seat"] = json!({"kind": "topic", "name": "designer", "repo": "demo", "issue": 12});
    design["role"] = json!("designer");
    let d = event("evt.bridge.turn", 2, "t-design", task12(), design);
    b.give("bridge.host-a", at, d).await;

    let t_unstarted = "20261219T100200Z-host-a-impl-demo-12-1-2";
    let mut unstarted = worker_turn(t_unstarted, "implementor", "impl", 12, None);
    unstarted["phase"] = json!("failed");
    unstarted["outcome"] = json!("failed");
    unstarted["ending"] = json!({"kind": "start-failed", "why": "no login"});
    let d = event("evt.bridge.turn", 2, "t-unstarted", task12(), unstarted);
    b.give("bridge.host-a", at, d).await;

    let t_long = "20261219T100300Z-host-a-impl-demo-12-1-3";
    let mut silent = worker_turn(t_long, "implementor", "impl", 12, None);
    silent.as_object_mut().unwrap().remove("model");
    let raw_model = "m".repeat(129);
    let mut long_run = worker_run(t_long, "impl", 12, json!(10), json!(2));
    long_run["model"] = json!(raw_model);
    let d = event("evt.bridge.turn", 2, "t-long", task12(), silent);
    b.give("bridge.host-a", at, d).await;
    let d = event("evt.roles.run", 2, "r-long", task12(), long_run);
    b.give("bridge.host-a", at, d).await;

    let doc = b.cost("demo", 40).await.unwrap();
    let turns = doc["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["seat"], "designer");
    assert!(turns[0].get("role").is_none());
    assert!(turns[1].get("model").is_none());
    let digest = format!("{:x}", Sha256::digest(&raw_model));
    let expected_model = format!("{}…{}", &raw_model[..111], &digest[..16]);
    assert_eq!(turns[2]["model"], expected_model);

    let std_about = about("hgl_std", Some(56), Some(61), Some(HEAD_1));
    let body = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "land-std", std_about, body);
    b.give("lander", at, d).await;
    let key = "doc.usage.cost.hgl_5fstd.61";
    let raw = b.ctx.hub.doc_get(key).await.unwrap().unwrap();
    assert_eq!(raw.value["repo"], "hgl_std");
    assert_eq!(raw.value["pr"], 61);
}

/// Token overflow is resolved deterministically by EVT order regardless of delivery order.
#[tokio::test]
async fn overflow_is_resolved_deterministically_by_evt_order() {
    let at = "20261219T120000Z";
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let task12 = || about("demo", Some(12), None, None);
    let mut docs = Vec::new();
    for reverse in [false, true] {
        let b = bench();
        let turn_about = about("demo", Some(12), Some(40), None);
        let body = worker_turn(t_id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "ovf-turn", turn_about, body);
        b.give("bridge.host-a", at, d).await;

        let b1 = worker_run(t_id, "impl", 12, json!(u64::MAX), json!(1));
        let d1 = event("evt.roles.run", 2, "ovf-r1", task12(), b1);
        let m1 = b.publish("bridge.host-a", at, d1).await;
        let b2 = worker_run(t_id, "impl", 12, json!(1), json!(1));
        let d2 = event("evt.roles.run", 2, "ovf-r2", task12(), b2);
        let m2 = b.publish("bridge.host-a", at, d2).await;

        if reverse {
            assert_eq!(b.svc.handle(&b.ctx, &m2).await, Handled::Done);
            let h = b.svc.handle(&b.ctx, &m1).await;
            assert!(matches!(h, Handled::Refused(_)));
        } else {
            assert_eq!(b.svc.handle(&b.ctx, &m1).await, Handled::Done);
            let h = b.svc.handle(&b.ctx, &m2).await;
            assert!(matches!(h, Handled::Refused(_)));
        }
        let doc = b.cost("demo", 40).await.unwrap();
        assert_eq!(doc["turns"][0]["input_tokens"], u64::MAX);
        assert_eq!(doc["turns"][0]["output_tokens"], 1);
        assert_eq!(doc["folded"]["id"], "ovf-r1");
        docs.push(doc);
    }
    assert_eq!(docs[0], docs[1]);

    // Directly through `cost::count`, reversing delivery accepts the earlier-EVT run.
    let b = bench();
    let turn_about = about("demo", Some(12), Some(40), None);
    let body = worker_turn(t_id, "implementor", "impl", 12, None);
    let d = event("evt.bridge.turn", 2, "ovf-turn", turn_about, body);
    let mt = b.publish("bridge.host-a", at, d).await;
    let b1 = worker_run(t_id, "impl", 12, json!(u64::MAX), json!(1));
    let d1 = event("evt.roles.run", 2, "ovf-r1", task12(), b1);
    let m1 = b.publish("bridge.host-a", at, d1).await;
    let b2 = worker_run(t_id, "impl", 12, json!(1), json!(1));
    let d2 = event("evt.roles.run", 2, "ovf-r2", task12(), b2);
    let m2 = b.publish("bridge.host-a", at, d2).await;
    for msg in [&mt, &m2, &m1] {
        let change = cost::read(msg).unwrap().unwrap();
        let res = cost::count(b.ctx.hub.as_ref(), &change).await;
        assert_eq!(res.unwrap(), Ok(()));
    }
    assert_eq!(b.cost("demo", 40).await.unwrap(), docs[0]);
}

/// Concurrent publisher advancing `doc.usage.cost.<repo>.<pr>` forces the slow publisher
/// to retry with a fresh snapshot instead of overwriting newer state.
#[tokio::test]
async fn publish_pr_retries_when_output_advances_concurrently() {
    let b = bench();
    let at = "20261219T120000Z";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let d = event(
        "evt.forge.pr",
        1,
        "pr-open",
        about("demo", Some(12), Some(40), Some(HEAD_1)),
        opened,
    );
    b.give("forge", at, d).await;

    let r1_body = receipt_body(40, HEAD_1, "findings");
    let d1 = event(
        "evt.roles.receipt",
        2,
        "rcpt-1",
        about("demo", Some(12), Some(40), Some(HEAD_1)),
        r1_body,
    );
    let m1 = b.publish("bridge.host-a", at, d1).await;
    let r2_body = receipt_body(40, HEAD_2, "clean");
    let d2 = event(
        "evt.roles.receipt",
        2,
        "rcpt-2",
        about("demo", Some(12), Some(40), Some(HEAD_2)),
        r2_body,
    );
    let m2 = b.publish("bridge.host-a", at, d2).await;

    // Gate the second private PR read (inside `publish_pr`, after `apply_pr_update` saves
    // rcpt-1) right after snapshotting `doc.usage.cost-pr.demo.40`. On code that read the
    // output revision after the private snapshot, the slow instance would read the newer
    // output revision and overwrite review_rounds = 2 back to 1.
    let update_read = b.bus.gate("get:doc.usage.cost-pr.demo.40");
    let publish_read = b.bus.gate("get:doc.usage.cost-pr.demo.40");
    let ctx1 = b.ctx.clone();
    let slow = tokio::spawn(async move {
        let svc1 = UsageService::default();
        svc1.handle(&ctx1, &m1).await
    });
    update_read.reached().await;
    update_read.open();
    publish_read.reached().await;

    // Second instance folds rcpt-2 and advances the output document to review_rounds = 2.
    let svc2 = UsageService::default();
    assert_eq!(svc2.handle(&b.ctx, &m2).await, Handled::Done);
    assert_eq!(b.cost("demo", 40).await.unwrap()["review_rounds"], 2);

    // Release the slow publisher: CAS conflict retries and preserves review_rounds = 2.
    publish_read.open();
    assert_eq!(slow.await.unwrap(), Handled::Done);
    assert_eq!(b.cost("demo", 40).await.unwrap()["review_rounds"], 2);
}

/// A stop before any private or public write recovers cleanly on redelivery.
#[tokio::test]
async fn stop_between_writes_recovers_and_counts_once() {
    let at = "20261219T120000Z";
    for cut in [
        format!("doc.usage.cost-head.demo.{HEAD_1}"),
        "doc.usage.cost-pr.demo.40".into(),
        "doc.usage.cost-task.demo.12".into(),
        "doc.usage.cost.demo.40".into(),
    ] {
        let b = bench();
        b.bus.cut(&cut, 0);
        let r_about = about("demo", Some(12), Some(40), Some(HEAD_1));
        let body = receipt_body(40, HEAD_1, "clean");
        let d = event("evt.roles.receipt", 2, "rcpt-1", r_about, body);
        let msg = b.publish("bridge.host-a", at, d).await;
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(matches!(handled, Handled::Stuck(_)), "{cut}: {handled:?}");
        assert!(b.cost("demo", 40).await.is_none(), "{cut}");

        let restarted = UsageService::default();
        let handled = restarted.handle(&b.ctx, &msg).await;
        assert_eq!(handled, Handled::Done, "{cut}");
        let doc = b.cost("demo", 40).await.unwrap();
        assert_eq!(doc["review_rounds"], 1, "{cut}");
        assert_eq!(doc["task"], json!({"repo": "demo", "issue": 12}));
    }
}

/// Earlier PR cost events on EVT are counted once at the first start, and a stop before
/// writing `doc.usage.cost-history` restarts cleanly without double counting.
#[tokio::test]
async fn first_start_counts_earlier_pr_cost_events_once() {
    let b = bench();
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let at = "20261219T090000Z";
    let task12 = || about("demo", Some(12), None, None);
    let pr40 = || about("demo", Some(12), Some(40), Some(HEAD_1));

    let body = worker_turn(t_id, "implementor", "impl", 12, Some(HEAD_1));
    let d = event("evt.bridge.turn", 2, "t1", task12(), body);
    b.publish("bridge.host-a", at, d).await;
    let body = worker_run(t_id, "impl", 12, json!(1_200), json!(300));
    let d = event("evt.roles.run", 2, "r1", task12(), body);
    b.publish("bridge.host-a", at, d).await;
    let body = receipt_body(40, HEAD_1, "clean");
    let d = event("evt.roles.receipt", 2, "rcpt-1", pr40(), body);
    b.publish("bridge.host-a", at, d).await;
    let body = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "land-1", pr40(), body);
    b.publish("lander", "20261219T100000Z", d).await;

    b.bus.cut("doc.usage.cost-history", 0);
    assert!(hgl_ai_usage::start(b.ctx.hub.clone()).await.is_err());

    for _ in 0..2 {
        let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
        running.stop().await.unwrap();
        let doc = b.cost("demo", 40).await.unwrap();
        assert_eq!(doc["turns"].as_array().unwrap().len(), 1);
        assert_eq!(doc["turns"][0]["input_tokens"], 1_200);
        assert_eq!(doc["review_rounds"], 1);
        assert_eq!(doc["landed"]["merge_commit"], MERGE_1);
    }
    let marker = b.ctx.hub.doc_get("doc.usage.cost-history").await.unwrap();
    assert!(marker.is_some());
}

/// Invalid versions, wrong senders, zero merge heads, missing about targets, and
/// mismatched receipt PRs are refused with nothing published.
#[tokio::test]
async fn invalid_cost_events_are_refused() {
    let b = bench();
    let at = "20261219T120000Z";
    let zero = "0".repeat(40);
    let ok_about = || about("demo", None, Some(40), Some(HEAD_1));
    let zero_about = || about("demo", None, Some(40), Some(&zero));
    let mut bad_cases = Vec::new();

    let body = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 2, "bad-land-v2", ok_about(), body);
    bad_cases.push(("landed-v2", b.publish("lander", at, d).await));
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let d = event("evt.forge.pr", 2, "bad-pr-v2", ok_about(), opened);
    bad_cases.push(("pr-v2", b.publish("forge", at, d).await));

    let body = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "bad-land-zero", zero_about(), body);
    bad_cases.push(("landed-zero-head", b.publish("lander", at, d).await));
    let merged = example("forge/evt.forge.pr.v1.examples/ok/merged.json");
    let d = event("evt.forge.pr", 1, "bad-merge-zero", zero_about(), merged);
    bad_cases.push(("merged-zero-head", b.publish("forge", at, d).await));

    let esc_about = about("demo", Some(50), None, None);
    let body = json!({"text": "x"});
    let d = event("evt.roles.escaped", 1, "bad-esc-none", esc_about, body);
    bad_cases.push(("escaped-no-target", b.publish("bridge.host-a", at, d).await));

    let mismatch = about("demo", None, Some(41), Some(HEAD_1));
    let body = receipt_body(40, HEAD_1, "clean");
    let d = event("evt.roles.receipt", 2, "bad-rcpt-pr", mismatch, body);
    bad_cases.push((
        "receipt-pr-mismatch",
        b.publish("bridge.host-a", at, d).await,
    ));

    let body = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "bad-land-sender", ok_about(), body);
    let mut wrong_sender = b.publish("lander", at, d).await;
    wrong_sender.env.sender = "forge".into();
    bad_cases.push(("landed-wrong-sender", wrong_sender));

    for (name, msg) in bad_cases {
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(
            matches!(handled, Handled::Refused(_)),
            "{name}: {handled:?}"
        );
    }
    assert!(b.cost("demo", 40).await.is_none());
}

/// Three runs in EVT order (MAX,0), (1,MAX), (0,1) converge to MAX/1 folded at 3 under
/// every delivery permutation because rejected runs are preserved as candidates.
#[tokio::test]
async fn three_run_overflow_converges_across_all_delivery_orders() {
    let at = "20261219T120000Z";
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let task12 = || about("demo", Some(12), None, None);
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let mut expected: Option<Value> = None;
    for order in orders {
        let b = bench();
        let turn_about = about("demo", Some(12), Some(40), None);
        let body = worker_turn(t_id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "ovf3-turn", turn_about, body);
        b.give("bridge.host-a", at, d).await;

        let runs = [
            ("ovf3-r1", json!(u64::MAX), json!(0)),
            ("ovf3-r2", json!(1), json!(u64::MAX)),
            ("ovf3-r3", json!(0), json!(1)),
        ];
        let mut msgs = Vec::new();
        for (id, inp, out) in runs {
            let body = worker_run(t_id, "impl", 12, inp, out);
            let d = event("evt.roles.run", 2, id, task12(), body);
            msgs.push(b.publish("bridge.host-a", at, d).await);
        }
        for idx in order {
            let _ = b.svc.handle(&b.ctx, &msgs[idx]).await;
        }
        let doc = b.cost("demo", 40).await.unwrap();
        assert_eq!(doc["turns"][0]["input_tokens"], u64::MAX, "{order:?}");
        assert_eq!(doc["turns"][0]["output_tokens"], 1, "{order:?}");
        assert_eq!(doc["folded"]["id"], "ovf3-r3", "{order:?}");
        if let Some(first) = &expected {
            assert_eq!(&doc, first, "{order:?}");
        } else {
            expected = Some(doc);
        }
    }
}

/// Failing the sibling publication write after saving the task-PR link still republishes
/// the sibling on redelivery and removes the stale turn.
#[tokio::test]
async fn sibling_republication_recovers_on_retry() {
    let b = bench();
    let at = "20261219T120000Z";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let open40 = about("demo", Some(12), Some(40), Some(HEAD_1));
    let d = event("evt.forge.pr", 1, "open-40", open40, opened.clone());
    b.give("forge", at, d).await;

    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let body = worker_turn(t_id, "implementor", "impl", 12, Some(HEAD_2));
    let t12 = about("demo", Some(12), None, None);
    let d = event("evt.bridge.turn", 2, "t-40", t12, body);
    b.give("bridge.host-a", at, d).await;
    assert_eq!(b.cost("demo", 40).await.unwrap()["turns"][0]["id"], t_id);

    // Cut the sibling write to PR 40 when PR 41 opens at HEAD_2.
    b.bus.cut("doc.usage.cost.demo.40", 0);
    let open41 = about("demo", Some(12), Some(41), Some(HEAD_2));
    let d = event("evt.forge.pr", 1, "open-41", open41, opened);
    let m_open41 = b.publish("forge", at, d).await;
    let first = b.svc.handle(&b.ctx, &m_open41).await;
    assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
    // PR 41 is already published while PR 40 still holds the stale turn.
    assert_eq!(b.cost("demo", 41).await.unwrap()["turns"][0]["id"], t_id);
    assert_eq!(b.cost("demo", 40).await.unwrap()["turns"][0]["id"], t_id);

    // Redelivery sees the saved link and still republishes sibling PR 40.
    assert_eq!(b.svc.handle(&b.ctx, &m_open41).await, Handled::Done);
    assert!(
        b.cost("demo", 40).await.unwrap()["turns"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(b.cost("demo", 41).await.unwrap()["turns"][0]["id"], t_id);
}

/// An inactive branch-head inference on another issue's PR must not alter a task's active
/// PR fallback or head-matching, regardless of arrival order (including late explicit bind).
#[tokio::test]
async fn inactive_inferred_link_does_not_alter_other_pr_costs() {
    let at = "20261219T120000Z";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let t_post = "20261219T090000Z-host-a-impl-demo-12-2-1";
    let t_writer = "20261219T100000Z-host-a-impl-demo-12-3-1";
    let task12 = || about("demo", Some(12), None, None);

    let mut pr40_docs = Vec::new();
    for mode in ["open-then-write", "write-then-open", "late-explicit"] {
        let b = bench();
        let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
        let land40 = landed_body(MERGE_1);
        let d = event("evt.lander.landed", 1, "land-40", a40, land40);
        b.give("lander", at, d).await;

        let post = worker_turn(t_post, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "t-post", task12(), post);
        b.give("bridge.host-a", at, d).await;

        let open_issue = if mode == "late-explicit" {
            None
        } else {
            Some(13)
        };
        let a41 = about("demo", open_issue, Some(41), Some(HEAD_2));
        let d_open = event("evt.forge.pr", 1, "open-41", a41, opened.clone());
        let m_open = b.publish("forge", at, d_open).await;
        let writer = worker_turn(t_writer, "implementor", "impl", 12, Some(HEAD_2));
        let d_write = event("evt.bridge.turn", 2, "t-writer", task12(), writer);
        let m_write = b.publish("bridge.host-a", at, d_write).await;

        match mode {
            "open-then-write" => {
                assert_eq!(b.svc.handle(&b.ctx, &m_open).await, Handled::Done);
                assert_eq!(b.svc.handle(&b.ctx, &m_write).await, Handled::Done);
            }
            "write-then-open" => {
                assert_eq!(b.svc.handle(&b.ctx, &m_write).await, Handled::Done);
                assert_eq!(b.svc.handle(&b.ctx, &m_open).await, Handled::Done);
            }
            "late-explicit" => {
                assert_eq!(b.svc.handle(&b.ctx, &m_open).await, Handled::Done);
                assert_eq!(b.svc.handle(&b.ctx, &m_write).await, Handled::Done);
                let rcpt_about = about("demo", Some(13), Some(41), Some(HEAD_2));
                let rcpt = receipt_body(41, HEAD_2, "clean");
                let d_rcpt = event("evt.roles.receipt", 2, "rcpt-41", rcpt_about, rcpt);
                b.give("bridge.host-a", at, d_rcpt).await;
            }
            _ => unreachable!(),
        }

        let p40 = b.cost("demo", 40).await.unwrap();
        let p41 = b.cost("demo", 41).await.unwrap();
        let ids40: Vec<&str> = p40["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids40, [t_post, t_writer], "{mode}");
        assert_eq!(p41["task"], json!({"repo": "demo", "issue": 13}), "{mode}");
        assert!(p41["turns"].as_array().unwrap().is_empty(), "{mode}");
        pr40_docs.push(p40);
    }
    assert_eq!(pr40_docs[0], pr40_docs[1]);
    assert_eq!(pr40_docs[1], pr40_docs[2]);
}

/// Concurrent control runs without `about` merge into private turn state rather than
/// letting a slower handler overwrite a newer run snapshot.
#[tokio::test]
async fn concurrent_control_runs_do_not_regress_turn_totals() {
    let b = bench();
    let at = "20261219T120000Z";
    let t_dep = "20261219T120000Z-host-a-deputy-1-1";
    let mut dep_turn = example("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json");
    dep_turn["id"] = json!(t_dep);
    let pr40 = about("demo", None, Some(40), None);
    let d = event("evt.bridge.turn", 2, "dep-end", pr40, dep_turn);
    b.give("bridge.host-a", at, d).await;

    let mut r1 = example("roles/evt.roles.run.v2.examples/ok/v3-with-turn.json");
    r1["turn"] = json!(t_dep);
    r1["input_tokens"] = json!(500);
    r1["output_tokens"] = json!(80);
    let mut r2 = r1.clone();
    r2["input_tokens"] = json!(200);
    r2["output_tokens"] = json!(30);
    let d1 = bare_event("evt.roles.run", 2, "dep-r1", r1);
    let d2 = bare_event("evt.roles.run", 2, "dep-r2", r2);
    let m1 = b.publish("bridge.host-a", at, d1).await;
    let m2 = b.publish("bridge.host-a", at, d2).await;

    // Pause run 1 inside `apply_pr_update` after it captured its single-run snapshot.
    let gate = b.bus.gate("get:doc.usage.cost-pr.demo.40");
    let ctx1 = b.ctx.clone();
    let slow = tokio::spawn(async move {
        let svc1 = UsageService::default();
        svc1.handle(&ctx1, &m1).await
    });
    gate.reached().await;

    let svc2 = UsageService::default();
    assert_eq!(svc2.handle(&b.ctx, &m2).await, Handled::Done);
    let mid = b.cost("demo", 40).await.unwrap();
    assert_eq!(mid["turns"][0]["input_tokens"], 700);
    assert_eq!(mid["turns"][0]["output_tokens"], 110);

    gate.open();
    assert_eq!(slow.await.unwrap(), Handled::Done);
    let after = b.cost("demo", 40).await.unwrap();
    assert_eq!(after["turns"][0]["input_tokens"], 700);
    assert_eq!(after["turns"][0]["output_tokens"], 110);
}

/// Concurrent head-only escape and newer landing reconcile against the latest head revision
/// so a stale escape snapshot cannot double-count the defect onto the earlier landed PR.
#[tokio::test]
async fn concurrent_escape_and_landing_reconcile_against_latest_head() {
    let b = bench();
    let at = "20261219T120000Z";
    let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
    let land40 = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "land-40", a40, land40);
    b.give("lander", at, d).await;

    // Publish landing 41 at place 2 and head-only escape at place 3, then deliver escape first
    // and pause it after reading the head with only landing 40.
    let a41 = about("demo", Some(13), Some(41), Some(HEAD_1));
    let land41 = landed_body(MERGE_2);
    let d_land41 = event("evt.lander.landed", 1, "land-41", a41, land41);
    let m_land41 = b.publish("lander", at, d_land41).await;
    let a_esc = about("demo", Some(99), None, Some(HEAD_1));
    let esc_body = json!({"text": "bug"});
    let d_esc = event("evt.roles.escaped", 1, "esc-1", a_esc, esc_body);
    let m_esc = b.publish("bridge.host-a", at, d_esc).await;

    let gate = b.bus.gate("get:doc.usage.cost-pr.demo.40");
    let ctx1 = b.ctx.clone();
    let slow = tokio::spawn(async move {
        let svc1 = UsageService::default();
        svc1.handle(&ctx1, &m_esc).await
    });
    gate.reached().await;

    // Second handler records landing 41 (later than 40, earlier than esc-1) and moves esc-1.
    let svc2 = UsageService::default();
    assert_eq!(svc2.handle(&b.ctx, &m_land41).await, Handled::Done);
    assert!(b.cost("demo", 40).await.unwrap().get("escaped").is_none());
    assert_eq!(b.cost("demo", 41).await.unwrap()["escaped"], 1);

    // Resuming the first handler must reconcile against the latest head revision.
    gate.open();
    assert_eq!(slow.await.unwrap(), Handled::Done);
    assert!(b.cost("demo", 40).await.unwrap().get("escaped").is_none());
    assert_eq!(b.cost("demo", 41).await.unwrap()["escaped"], 1);
}

/// Three-run overflow reconciles explicit PR links from the full retained set, both when
/// a rejected run with `about.pr` is later restored and when an overflowing run with
/// `about.pr` is displaced by an earlier run.
#[tokio::test]
async fn three_run_overflow_reconciles_retained_and_displaced_pr_links() {
    let at = "20261219T120000Z";
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let task12 = || about("demo", Some(12), None, None);
    let task12_pr41 = || about("demo", Some(12), Some(41), None);
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    // Case 1: only r3 carries about.pr=41 (end stays on 40); r3 is rejected in order 2,3,1
    // and later restored by r1, linking PR 41 identically across all 6 permutations.
    let mut expected_case1: Option<(Value, Value)> = None;
    for order in orders {
        let b = bench();
        let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
        let d = event("evt.forge.pr", 1, "open-40", a40, opened.clone());
        b.give("forge", at, d).await;
        let a41 = about("demo", None, Some(41), Some(HEAD_2));
        let d = event("evt.forge.pr", 1, "open-41", a41, opened.clone());
        b.give("forge", at, d).await;

        let turn_about = about("demo", Some(12), Some(40), None);
        let body = worker_turn(t_id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "ovf3-turn", turn_about, body);
        b.give("bridge.host-a", at, d).await;

        let runs = [
            ("ovf3-r1", task12(), json!(u64::MAX), json!(0)),
            ("ovf3-r2", task12(), json!(1), json!(u64::MAX)),
            ("ovf3-r3", task12_pr41(), json!(0), json!(1)),
        ];
        let mut msgs = Vec::new();
        for (id, ab, inp, out) in runs {
            let body = worker_run(t_id, "impl", 12, inp, out);
            let d = event("evt.roles.run", 2, id, ab, body);
            msgs.push(b.publish("bridge.host-a", at, d).await);
        }
        for idx in order {
            let _ = b.svc.handle(&b.ctx, &msgs[idx]).await;
        }
        let p40 = b.cost("demo", 40).await.unwrap();
        let p41 = b.cost("demo", 41).await.unwrap();
        assert_eq!(p40["turns"][0]["input_tokens"], u64::MAX, "{order:?}");
        assert_eq!(p40["turns"][0]["output_tokens"], 1, "{order:?}");
        assert_eq!(p40["folded"]["id"], "ovf3-r3", "{order:?}");
        assert_eq!(
            p41["task"],
            json!({"repo": "demo", "issue": 12}),
            "{order:?}"
        );
        if let Some(first) = &expected_case1 {
            assert_eq!((&p40, &p41), (&first.0, &first.1), "{order:?}");
        } else {
            expected_case1 = Some((p40, p41));
        }
    }

    // Case 2: only r2 carries about.pr=41 (end has no about.pr); when r1 displaces r2,
    // PR 41 loses its displaced run link and PR 40 keeps the turn across all 6 permutations.
    let mut expected_case2: Option<(Value, Value)> = None;
    for order in orders {
        let b = bench();
        let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
        let d = event("evt.forge.pr", 1, "open-40", a40, opened.clone());
        b.give("forge", at, d).await;
        let a41 = about("demo", None, Some(41), Some(HEAD_2));
        let d = event("evt.forge.pr", 1, "open-41", a41, opened.clone());
        b.give("forge", at, d).await;

        let body = worker_turn(t_id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "ovf3-turn", task12(), body);
        b.give("bridge.host-a", at, d).await;

        let runs = [
            ("ovf3-r1", task12(), json!(u64::MAX), json!(0)),
            ("ovf3-r2", task12_pr41(), json!(1), json!(u64::MAX)),
            ("ovf3-r3", task12(), json!(0), json!(1)),
        ];
        let mut msgs = Vec::new();
        for (id, ab, inp, out) in runs {
            let body = worker_run(t_id, "impl", 12, inp, out);
            let d = event("evt.roles.run", 2, id, ab, body);
            msgs.push(b.publish("bridge.host-a", at, d).await);
        }
        for idx in order {
            let _ = b.svc.handle(&b.ctx, &msgs[idx]).await;
        }
        let p40 = b.cost("demo", 40).await.unwrap();
        let p41 = b.cost("demo", 41).await.unwrap();
        assert_eq!(p40["turns"][0]["input_tokens"], u64::MAX, "{order:?}");
        assert_eq!(p40["turns"][0]["output_tokens"], 1, "{order:?}");
        assert_eq!(p40["folded"]["id"], "ovf3-r3", "{order:?}");
        assert!(p41.get("task").is_none(), "{order:?}");
        assert!(p41["turns"].as_array().unwrap().is_empty(), "{order:?}");
        if let Some(first) = &expected_case2 {
            assert_eq!((&p40, &p41), (&first.0, &first.1), "{order:?}");
        } else {
            expected_case2 = Some((p40, p41));
        }
    }

    // Case 3: omit open-41 so r2 is the only evidence for PR 41; when r1 displaces r2,
    // the transient public doc.usage.cost.demo.41 is deleted across all 6 permutations.
    let mut expected_case3: Option<Value> = None;
    for order in orders {
        let b = bench();
        let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
        let d = event("evt.forge.pr", 1, "open-40", a40, opened.clone());
        b.give("forge", at, d).await;

        let body = worker_turn(t_id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "ovf3-turn", task12(), body);
        b.give("bridge.host-a", at, d).await;

        let runs = [
            ("ovf3-r1", task12(), json!(u64::MAX), json!(0)),
            ("ovf3-r2", task12_pr41(), json!(1), json!(u64::MAX)),
            ("ovf3-r3", task12(), json!(0), json!(1)),
        ];
        let mut msgs = Vec::new();
        for (id, ab, inp, out) in runs {
            let body = worker_run(t_id, "impl", 12, inp, out);
            let d = event("evt.roles.run", 2, id, ab, body);
            msgs.push(b.publish("bridge.host-a", at, d).await);
        }
        for (step, idx) in order.into_iter().enumerate() {
            let _ = b.svc.handle(&b.ctx, &msgs[idx]).await;
            if step == 0 && idx == 1 {
                assert!(b.cost("demo", 41).await.is_some());
            }
        }
        let p40 = b.cost("demo", 40).await.unwrap();
        assert_eq!(p40["turns"][0]["input_tokens"], u64::MAX, "{order:?}");
        assert_eq!(p40["turns"][0]["output_tokens"], 1, "{order:?}");
        assert_eq!(p40["folded"]["id"], "ovf3-r3", "{order:?}");
        assert!(b.cost("demo", 41).await.is_none(), "{order:?}");
        if let Some(first) = &expected_case3 {
            assert_eq!(&p40, first, "{order:?}");
        } else {
            expected_case3 = Some(p40);
        }
    }
}

/// Pausing an overflowing run after its task write while an earlier run displaces it
/// forces reconciliation against the latest task revision so PR 41 does not retain a
/// stale run-explicit link.
#[tokio::test]
async fn concurrent_displaced_run_reconciles_against_latest_task_revision() {
    let b = bench();
    let at = "20261219T120000Z";
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let task12 = || about("demo", Some(12), None, None);
    let task12_pr41 = || about("demo", Some(12), Some(41), None);

    let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
    let d = event("evt.forge.pr", 1, "open-40", a40, opened.clone());
    b.give("forge", at, d).await;
    let a41 = about("demo", None, Some(41), Some(HEAD_2));
    let d = event("evt.forge.pr", 1, "open-41", a41, opened);
    b.give("forge", at, d).await;

    let body = worker_turn(t_id, "implementor", "impl", 12, None);
    let d = event("evt.bridge.turn", 2, "ovf3-turn", task12(), body);
    b.give("bridge.host-a", at, d).await;

    let b1 = worker_run(t_id, "impl", 12, json!(u64::MAX), json!(0));
    let d1 = event("evt.roles.run", 2, "ovf3-r1", task12(), b1);
    let m1 = b.publish("bridge.host-a", at, d1).await;
    let b2 = worker_run(t_id, "impl", 12, json!(1), json!(u64::MAX));
    let d2 = event("evt.roles.run", 2, "ovf3-r2", task12_pr41(), b2);
    let m2 = b.publish("bridge.host-a", at, d2).await;

    // Pause r2 inside `reconcile_run_pr_link` right after its task write, before PR 41 is updated.
    let gate = b.bus.gate("get:doc.usage.cost-pr.demo.41");
    let ctx1 = b.ctx.clone();
    let slow = tokio::spawn(async move {
        let svc1 = UsageService::default();
        svc1.handle(&ctx1, &m2).await
    });
    gate.reached().await;

    // r1 arrives, displaces r2, and completes.
    let svc2 = UsageService::default();
    assert!(matches!(
        svc2.handle(&b.ctx, &m1).await,
        Handled::Refused(_)
    ));

    // Resuming r2 must recheck the task revision and leave PR 41 without task 12.
    gate.open();
    assert_eq!(slow.await.unwrap(), Handled::Done);
    let p40 = b.cost("demo", 40).await.unwrap();
    let p41 = b.cost("demo", 41).await.unwrap();
    assert_eq!(p40["turns"][0]["input_tokens"], u64::MAX);
    assert_eq!(p40["turns"][0]["output_tokens"], 0);
    assert!(p41.get("task").is_none());
    assert!(p41["turns"].as_array().unwrap().is_empty());
}

/// Revalidating private inputs after `doc_create` prevents a delayed sibling publisher from
/// resurrecting a deleted sole-run PR document (ABA across deletion).
#[tokio::test]
async fn stale_sibling_create_after_displaced_run_deletion_is_reconciled() {
    let b = bench();
    let at = "20261219T120000Z";
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let task12 = || about("demo", Some(12), None, None);
    let task12_pr41 = || about("demo", Some(12), Some(41), None);

    let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
    let d_open40 = event("evt.forge.pr", 1, "open-40", a40, opened);
    let m_open40 = b.give("forge", at, d_open40).await;

    let body = worker_turn(t_id, "implementor", "impl", 12, None);
    let d = event("evt.bridge.turn", 2, "ovf3-turn", task12(), body);
    b.give("bridge.host-a", at, d).await;

    let b1 = worker_run(t_id, "impl", 12, json!(u64::MAX), json!(0));
    let d1 = event("evt.roles.run", 2, "ovf3-r1", task12(), b1);
    let m1 = b.publish("bridge.host-a", at, d1).await;
    let b2 = worker_run(t_id, "impl", 12, json!(1), json!(u64::MAX));
    let d2 = event("evt.roles.run", 2, "ovf3-r2", task12_pr41(), b2);
    let m2 = b.publish("bridge.host-a", at, d2).await;

    // Two successive gates at create:doc.usage.cost.demo.41: first for r2, second for a
    // concurrent replay of open-40 that observes 41 as an active sibling before deletion.
    let g_r2 = b.bus.gate("create:doc.usage.cost.demo.41");
    let g_replay = b.bus.gate("create:doc.usage.cost.demo.41");

    let ctx_r2 = b.ctx.clone();
    let slow_r2 = tokio::spawn(async move {
        let svc = UsageService::default();
        svc.handle(&ctx_r2, &m2).await
    });
    g_r2.reached().await;

    let ctx_replay = b.ctx.clone();
    let slow_replay = tokio::spawn(async move {
        let svc = UsageService::default();
        svc.handle(&ctx_replay, &m_open40).await
    });
    g_replay.reached().await;

    // Release r2 so it creates PR 41 and finishes.
    g_r2.open();
    assert_eq!(slow_r2.await.unwrap(), Handled::Done);
    assert!(b.cost("demo", 41).await.is_some());

    // Deliver r1 through displacement and deletion of PR 41.
    let svc3 = UsageService::default();
    assert!(matches!(
        svc3.handle(&b.ctx, &m1).await,
        Handled::Refused(_)
    ));
    assert!(b.cost("demo", 41).await.is_none());

    // Release the delayed replay: its stale create sees changed private revisions and deletes
    // the resurrected document instead of leaving the displaced turn on PR 41.
    g_replay.open();
    assert_eq!(slow_replay.await.unwrap(), Handled::Done);
    assert!(b.cost("demo", 41).await.is_none());
    let p40 = b.cost("demo", 40).await.unwrap();
    assert_eq!(p40["turns"][0]["input_tokens"], u64::MAX);
    assert_eq!(p40["turns"][0]["output_tokens"], 0);
}

/// If a delayed sibling publisher's stale create succeeds but its corrective delete fails
/// with `Stuck`, both redelivering the sibling event on a fresh service and running startup
/// `cost::settle_pending` (with `doc.usage.cost-history` already present) clear PR 41.
#[tokio::test]
async fn failed_corrective_delete_recovers_on_redelivery_and_restart() {
    let at = "20261219T120000Z";
    let t_id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let task12 = || about("demo", Some(12), None, None);
    let task12_pr41 = || about("demo", Some(12), Some(41), None);

    for recover_by_restart in [false, true] {
        let b = bench();
        // Recovery must work even when the one-time scan has already run.
        cost::settle_pending(b.ctx.hub.as_ref()).await.unwrap();
        let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
        let d_open40 = event("evt.forge.pr", 1, "open-40", a40, opened.clone());
        let m_open40 = b.give("forge", at, d_open40).await;
        let m_open40_retry = m_open40.clone();

        let body = worker_turn(t_id, "implementor", "impl", 12, None);
        let d = event("evt.bridge.turn", 2, "ovf3-turn", task12(), body);
        b.give("bridge.host-a", at, d).await;

        let b1 = worker_run(t_id, "impl", 12, json!(u64::MAX), json!(0));
        let d1 = event("evt.roles.run", 2, "ovf3-r1", task12(), b1);
        let m1 = b.publish("bridge.host-a", at, d1).await;
        let b2 = worker_run(t_id, "impl", 12, json!(1), json!(u64::MAX));
        let d2 = event("evt.roles.run", 2, "ovf3-r2", task12_pr41(), b2);
        let m2 = b.publish("bridge.host-a", at, d2).await;

        let g_r2 = b.bus.gate("create:doc.usage.cost.demo.41");
        let g_replay = b.bus.gate("create:doc.usage.cost.demo.41");

        let ctx_r2 = b.ctx.clone();
        let slow_r2 = tokio::spawn(async move {
            let svc = UsageService::default();
            svc.handle(&ctx_r2, &m2).await
        });
        g_r2.reached().await;

        let ctx_replay = b.ctx.clone();
        let slow_replay = tokio::spawn(async move {
            let svc = UsageService::default();
            svc.handle(&ctx_replay, &m_open40).await
        });
        g_replay.reached().await;

        g_r2.open();
        assert_eq!(slow_r2.await.unwrap(), Handled::Done);
        assert!(b.cost("demo", 41).await.is_some());

        let svc3 = UsageService::default();
        assert!(matches!(
            svc3.handle(&b.ctx, &m1).await,
            Handled::Refused(_)
        ));
        assert!(b.cost("demo", 41).await.is_none());

        // Startup clears the marker. Public names must cover the delayed create.
        cost::settle_pending(b.ctx.hub.as_ref()).await.unwrap();
        // Permit the stale create (after=1) and fail the corrective delete.
        b.bus.cut("doc.usage.cost.demo.41", 1);
        g_replay.open();
        let res = slow_replay.await.unwrap();
        assert!(matches!(res, Handled::Stuck(_)));
        assert!(b.cost("demo", 41).await.is_some());

        if recover_by_restart {
            let hub = &b.ctx.hub;
            let h = json!({"through": 10});
            hub.doc_create("doc.usage.cost-history", h).await.unwrap();
            assert!(
                hub.doc_keys("doc.usage.cost-pending.")
                    .await
                    .unwrap()
                    .is_empty()
            );
            cost::settle_pending(hub.as_ref()).await.unwrap();
            assert!(
                hub.doc_keys("doc.usage.cost-pending.")
                    .await
                    .unwrap()
                    .is_empty()
            );
        } else {
            let fresh = UsageService::default();
            assert_eq!(fresh.handle(&b.ctx, &m_open40_retry).await, Handled::Done);
        }
        assert!(b.cost("demo", 41).await.is_none(), "{recover_by_restart}");
        let p40 = b.cost("demo", 40).await.unwrap();
        assert_eq!(p40["turns"][0]["input_tokens"], u64::MAX);
        assert_eq!(p40["turns"][0]["output_tokens"], 0);
    }
}

/// A stale inferred revocation from a paused writer must not remove a concurrently added
/// explicit PR link or its heads from the task's active PR set.
#[tokio::test]
async fn concurrent_explicit_link_survives_stale_inferred_revocation() {
    let b = bench();
    let at = "20261219T120000Z";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let task12 = || about("demo", Some(12), None, None);

    let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
    let land40 = landed_body(MERGE_1);
    let d = event("evt.lander.landed", 1, "land-40", a40, land40);
    b.give("lander", at, d).await;

    let t_post = "20261219T090000Z-host-a-impl-demo-12-2-1";
    let post = worker_turn(t_post, "implementor", "impl", 12, None);
    let d = event("evt.bridge.turn", 2, "t-post", task12(), post);
    b.give("bridge.host-a", at, d).await;

    let a41 = about("demo", Some(13), Some(41), Some(HEAD_2));
    let d = event("evt.forge.pr", 1, "open-41", a41, opened);
    b.give("forge", at, d).await;

    let t_writer = "20261219T100000Z-host-a-impl-demo-12-3-1";
    let writer = worker_turn(t_writer, "implementor", "impl", 12, Some(HEAD_2));
    let d_writer = event("evt.bridge.turn", 2, "t-writer", task12(), writer);
    let m_writer = b.publish("bridge.host-a", at, d_writer).await;

    let t_exp = "20261219T103000Z-host-a-impl-demo-12-4-1";
    let exp_body = worker_turn(t_exp, "implementor", "impl", 12, None);
    let a_exp = about("demo", Some(12), Some(41), None);
    let d_exp = event("evt.bridge.turn", 2, "t-exp-41", a_exp, exp_body);
    let m_exp = b.publish("bridge.host-a", at, d_exp).await;

    // Pause the writer inside `unlink_inferred_task_pr` right after `link_pr_task` saw PR 41
    // explicitly bound only to issue 13.
    let task_write_read = b.bus.gate("get:doc.usage.cost-task.demo.12");
    let unlink_read = b.bus.gate("get:doc.usage.cost-task.demo.12");
    let ctx1 = b.ctx.clone();
    let slow = tokio::spawn(async move {
        let svc1 = UsageService::default();
        svc1.handle(&ctx1, &m_writer).await
    });
    task_write_read.reached().await;
    task_write_read.open();
    unlink_read.reached().await;

    // While the writer is paused, an explicit issue 12 turn about PR 41 completes.
    let svc2 = UsageService::default();
    assert_eq!(svc2.handle(&b.ctx, &m_exp).await, Handled::Done);
    assert!(
        b.cost("demo", 40).await.unwrap()["turns"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Resuming the writer must keep the explicit link to PR 41 and not leak t-post onto 40.
    unlink_read.open();
    assert_eq!(slow.await.unwrap(), Handled::Done);
    let p40 = b.cost("demo", 40).await.unwrap();
    let p41 = b.cost("demo", 41).await.unwrap();
    assert!(p40["turns"].as_array().unwrap().is_empty());
    let ids41: Vec<&str> = p41["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids41, [t_post, t_writer, t_exp]);
}

/// Real bridge review turns publish without `env.about` and with task-only `evt.roles.run`,
/// carrying the reviewed commit in `start_head` (or `target.head`). With two open PRs on one
/// issue, the review turn and its tokens scope exclusively to the reviewed PR.
#[tokio::test]
async fn real_bridge_review_turn_without_about_scopes_to_reviewed_pr() {
    let at = "20261219T120000Z";
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let t_rev = "20261219T113430Z-host-a-review-final-demo-12-2-2";

    for (mode, use_start_head) in [("bridge-start-head", true), ("contract-target-head", false)] {
        let b = bench();
        let a40 = about("demo", Some(12), Some(40), Some(HEAD_1));
        let d = event("evt.forge.pr", 1, "open-40", a40, opened.clone());
        b.give("forge", at, d).await;
        let a41 = about("demo", Some(12), Some(41), Some(HEAD_2));
        let d = event("evt.forge.pr", 1, "open-41", a41, opened.clone());
        b.give("forge", at, d).await;

        let mut rev = example("bridge/evt.bridge.turn.v2.examples/ok/ended-with-effort.json");
        rev["id"] = json!(t_rev);
        rev["host"] = json!("host-a");
        if use_start_head {
            rev["start_head"] = json!(HEAD_2);
            rev["target"].as_object_mut().unwrap().remove("head");
        } else {
            rev["target"]["head"] = json!(HEAD_2);
        }
        // No env.about on either evt.bridge.turn or evt.roles.run, matching bridge/roles.
        let d_turn = bare_event("evt.bridge.turn", 3, "t-rev-41", rev);
        b.give("bridge.host-a", at, d_turn).await;
        let run = worker_run(t_rev, "review-final", 12, json!(900), json!(150));
        let d_run = bare_event("evt.roles.run", 2, "r-rev-41", run);
        b.give("bridge.host-a", at, d_run).await;

        let rcpt_about = about("demo", Some(12), Some(41), Some(HEAD_2));
        let rcpt = receipt_body(41, HEAD_2, "clean");
        let d_rcpt = event("evt.roles.receipt", 2, "rcpt-41", rcpt_about, rcpt);
        b.give("bridge.host-a", at, d_rcpt).await;

        let p40 = b.cost("demo", 40).await.unwrap();
        let p41 = b.cost("demo", 41).await.unwrap();
        assert!(p40["turns"].as_array().unwrap().is_empty(), "{mode}");
        assert!(p40.get("review_rounds").is_none(), "{mode}");
        assert_eq!(p41["review_rounds"], 1, "{mode}");
        let turns41 = p41["turns"].as_array().unwrap();
        assert_eq!(turns41.len(), 1, "{mode}");
        assert_eq!(turns41[0]["id"], t_rev, "{mode}");
        assert_eq!(turns41[0]["input_tokens"], 900, "{mode}");
        assert_eq!(turns41[0]["output_tokens"], 150, "{mode}");
    }
}

#[tokio::test]
async fn settled_restart_skips_unchanged_private_pr_state() {
    let b = bench();
    let opened = example("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let a = about("demo", Some(12), Some(40), Some(HEAD_1));
    b.give(
        "forge",
        "20261219T120000Z",
        event("evt.forge.pr", 1, "open-40", a, opened),
    )
    .await;
    let key = "doc.usage.cost-pr.demo.40";
    assert!(b.ctx.hub.doc_get(key).await.unwrap().is_some());
    cost::settle_pending(b.ctx.hub.as_ref()).await.unwrap();
    let hub = super::fail_read(&b.ctx, key);
    cost::settle_pending(hub.as_ref()).await.unwrap();
    assert!(hub.fail_get.lock().unwrap().is_some());
}

#[tokio::test]
async fn legacy_publisher_can_resurrect_an_empty_pr_after_migration() {
    let b = bench();
    let hub = b.ctx.hub.as_ref();
    cost::settle_pending(hub).await.unwrap();
    hub.doc_create("doc.usage.cost-pr.demo.41", json!({"repo":"demo","pr":41}))
        .await
        .unwrap();
    hub.doc_create("doc.usage.cost.demo.41", json!({"repo":"demo","pr":41}))
        .await
        .unwrap();
    cost::settle_pending(hub).await.unwrap();
    assert!(
        hub.doc_get("doc.usage.cost.demo.41")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn restart_retires_a_marker_left_after_the_delete() {
    let b = bench();
    let hub = b.ctx.hub.as_ref();
    let key = "doc.usage.cost-pr.demo.41";
    let marker = "doc.usage.cost-pending.demo.41";
    hub.doc_create(key, json!({"repo":"demo","pr":41}))
        .await
        .unwrap();
    hub.doc_create(marker, json!(["demo", 41])).await.unwrap();
    cost::settle_pending(hub).await.unwrap();
    assert!(hub.doc_get(marker).await.unwrap().is_none());
    let fault = super::fail_read(&b.ctx, key);
    cost::settle_pending(fault.as_ref()).await.unwrap();
    assert!(fault.fail_get.lock().unwrap().is_some());
}
