//! Per-model (`doc.usage.model.v1`) and per-host (`doc.usage.host.v1`) usage records
//! (hgl-ai#5368, #2398, #2449), on `MemoryHub` and `ScriptedClock`.

use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{About, Ctx, Draft, Handled, Hub, Message, ScriptedClock, Unit};
use hgl_ai_usage::rollup::{fit_model, fit_role};
use hgl_ai_usage::{UsageService, schema};
use serde_json::{Value, json};

use super::tasks::inputs;

const HEAD_1: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
const HEAD_2: &str = "7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b";
const MERGE_1: &str = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";

struct Bench {
    bus: MemoryHub,
    clock: ScriptedClock,
    ctx: Ctx,
    svc: UsageService,
}

struct Send<'a> {
    sender: &'a str,
    kind: &'a str,
    v: u32,
    id: &'a str,
    stamp: &'a str,
    about: Option<About>,
    body: Value,
}

struct Worker<'a> {
    host: &'a str,
    role: &'a str,
    repo: &'a str,
    issue: u64,
    binding: u64,
}

fn example(path: &str) -> Value {
    let whole: Value = serde_json::from_str(&inputs::CONTRACTS[path]).unwrap();
    whole["body"].clone()
}

fn bench() -> Bench {
    let (bus, clock) = MemoryHub::scripted();
    bus.unit("bridge", "bridge", true);
    bus.grant("bridge", "evt.roles.>");
    bus.unit("forge", "forge", false);
    bus.grant("forge", "evt.forge.>");
    bus.unit("lander", "lander", false);
    bus.grant("lander", "evt.lander.>");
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

fn worker_seat(w: &Worker<'_>) -> Value {
    json!({"kind": "worker", "role": w.role, "repo": w.repo, "issue": w.issue})
}

fn bound(w: &Worker<'_>, account: Option<&str>, model: Option<&str>) -> Value {
    let mut body = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json");
    body["host"] = json!(w.host);
    body["seat"] = worker_seat(w);
    body["task"] = json!({"repo": w.repo, "issue": w.issue});
    let mut b = json!({"number": w.binding, "host": w.host});
    if let Some(a) = account {
        body["account"] = json!(a);
        b["account"] = json!(a);
        b["level"] = json!("full");
    } else {
        body.as_object_mut().unwrap().remove("account");
    }
    if let Some(m) = model {
        body["model"] = json!(m);
        b["model"] = json!(m);
    } else {
        body.as_object_mut().unwrap().remove("model");
    }
    if w.role == "pin" {
        body["role"] = json!("pin-updater");
        body.as_object_mut().unwrap().remove("runtime");
        body.as_object_mut().unwrap().remove("family");
    } else if w.role.starts_with("review") {
        body["role"] = json!("reviewer");
    } else {
        body["role"] = json!("implementor");
    }
    body["binding"] = b;
    body
}

fn task_run(w: &Worker<'_>, input: Value, output: Value) -> Value {
    let mut body = example("roles/evt.roles.run.v2.examples/ok/v3-binding-1.json");
    body["host"] = json!(w.host);
    body["seat"] = worker_seat(w);
    body["task"] = json!({"repo": w.repo, "issue": w.issue});
    body["binding"] = json!(w.binding);
    body["input_tokens"] = input;
    body["output_tokens"] = output;
    body
}

fn worker_turn(
    w: &Worker<'_>,
    turn_id: &str,
    account: Option<&str>,
    model: Option<&str>,
    end_head: Option<&str>,
) -> Value {
    let mut body = example("bridge/evt.bridge.turn.v3.examples/ok/ended.json");
    body["id"] = json!(turn_id);
    body["host"] = json!(w.host);
    body["seat"] = worker_seat(w);
    body["task"] = json!({"repo": w.repo, "issue": w.issue});
    body["binding"] = json!(w.binding);
    body["can_write"] = json!(end_head.is_some());
    match account {
        Some(a) => body["account"] = json!(a),
        None => {
            body.as_object_mut().unwrap().remove("account");
        }
    }
    match model {
        Some(m) => body["model"] = json!(m),
        None => {
            body.as_object_mut().unwrap().remove("model");
        }
    }
    match end_head {
        Some(h) => body["end_head"] = json!(h),
        None => {
            body.as_object_mut().unwrap().remove("end_head");
        }
    }
    body
}

fn failed_turn(
    w: &Worker<'_>,
    turn_id: &str,
    account: Option<&str>,
    model: Option<&str>,
    ending_kind: &str,
) -> Value {
    let mut body = example("bridge/evt.bridge.turn.v3.examples/ok/failed.json");
    body["id"] = json!(turn_id);
    body["host"] = json!(w.host);
    body["seat"] = worker_seat(w);
    body["task"] = json!({"repo": w.repo, "issue": w.issue});
    body["binding"] = json!(w.binding);
    body["ending"] = match ending_kind {
        "refused" => json!({"kind": "refused", "why": "flagged"}),
        other => json!({"kind": other}),
    };
    body["outcome"] = json!(if ending_kind == "allowance-spent" {
        "quota"
    } else {
        "failed"
    });
    match account {
        Some(a) => body["account"] = json!(a),
        None => {
            body.as_object_mut().unwrap().remove("account");
        }
    }
    match model {
        Some(m) => body["model"] = json!(m),
        None => {
            body.as_object_mut().unwrap().remove("model");
        }
    }
    body
}

fn receipt(
    repo: &str,
    issue: u64,
    head: &str,
    reviewer_role: &str,
    verdict: &str,
    findings_count: usize,
) -> Value {
    let mut body = example("roles/evt.roles.receipt.v2.examples/ok/v3-effort-of-its-turn.json");
    body["repo"] = json!(repo);
    body["head"] = json!(head);
    body["reviewer"] = json!({
        "kind": "worker",
        "role": reviewer_role,
        "repo": repo,
        "issue": issue,
    });
    body["verdict"] = json!(verdict);
    if findings_count > 0 {
        let items: Vec<Value> = (1..=findings_count)
            .map(|n| json!({"rule": format!("PC-{n}")}))
            .collect();
        body["findings"] = json!(items);
    } else {
        body.as_object_mut().unwrap().remove("findings");
    }
    body
}

fn issue_labelled(issue: u64, names: &[&str]) -> Value {
    let mut body = example("forge/evt.forge.issue.v1.examples/ok/labelled.json");
    body["number"] = json!(issue);
    body["labels"] = json!((1..=names.len()).collect::<Vec<_>>());
    body["names"] = json!(names);
    body
}

fn issue_closed(issue: u64) -> Value {
    let mut body = example("forge/evt.forge.issue.v1.examples/ok/closed.json");
    body["number"] = json!(issue);
    body
}

fn issue_opened(issue: u64) -> Value {
    let mut body = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    body["number"] = json!(issue);
    body
}

fn landed_body(merge_commit: &str) -> Value {
    let mut body = example("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
    body["merge"]["merge_commit"] = json!(merge_commit);
    body["merge"]["resulting_main"] = json!(merge_commit);
    body
}

fn about_repo(repo: &str) -> Option<About> {
    Some(About {
        repo: Some(repo.into()),
        ..About::default()
    })
}

fn about_task(repo: &str, issue: u64, pr: Option<u64>, head: Option<&str>) -> Option<About> {
    Some(About {
        repo: Some(repo.into()),
        issue: Some(issue),
        pr,
        head: head.map(str::to_owned),
        ..About::default()
    })
}

impl Bench {
    async fn publish(&self, s: Send<'_>) -> Message {
        self.clock.set(parse_stamp(s.stamp).unwrap());
        let hub = self.bus.connect(s.sender);
        let mut draft = Draft::new(s.kind, s.body).v(s.v).id(s.id);
        if let Some(a) = s.about {
            draft = draft.about(a);
        }
        hub.publish(draft).await.unwrap();
        hub.fetch(s.id).await.unwrap().unwrap()
    }

    async fn give(&self, s: Send<'_>) -> Message {
        let id = s.id.to_owned();
        let msg = self.publish(s).await;
        let handled = self.svc.handle(&self.ctx, &msg).await;
        assert_eq!(handled, Handled::Done, "{id}");
        msg
    }

    async fn model_doc(&self, key: &str) -> Option<Value> {
        let doc = self.ctx.hub.doc_get(key).await.unwrap()?;
        assert!(
            schema::accepts("doc.usage.model.v1", &doc.value),
            "invalid doc.usage.model.v1 at {key}: {}",
            doc.value
        );
        Some(doc.value)
    }

    async fn host_doc(&self, key: &str) -> Option<Value> {
        let doc = self.ctx.hub.doc_get(key).await.unwrap()?;
        assert!(
            schema::accepts("doc.usage.host.v1", &doc.value),
            "invalid doc.usage.host.v1 at {key}: {}",
            doc.value
        );
        Some(doc.value)
    }
}

/// Full lifecycle: bindings across two hosts/models, runs, failed turn, review rounds with
/// findings attributed by `end_head`, landing, escaped defect by merge commit, duplicate replay
/// (0 extra writes), and reverse-order replay (identical documents).
#[tokio::test]
async fn model_and_host_records_fold_idempotently_and_order_independently() {
    let b = bench();
    let impl1 = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 12,
        binding: 1,
    };
    let impl2 = Worker {
        host: "host-b",
        role: "impl",
        repo: "demo",
        issue: 12,
        binding: 2,
    };
    let rev1 = Worker {
        host: "host-b",
        role: "review-final",
        repo: "demo",
        issue: 12,
        binding: 1,
    };

    let sends = [
        Send {
            sender: "forge",
            kind: "evt.forge.issue",
            v: 1,
            id: "lbl-1",
            stamp: "20261220T090000Z",
            about: about_repo("demo"),
            body: issue_labelled(12, &["complexity:standard", "risk:ordinary"]),
        },
        Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.seat",
            v: 1,
            id: "b-impl-1",
            stamp: "20261220T100000Z",
            about: None,
            body: bound(&impl1, Some("claude-a"), Some("claude-opus-5-5")),
        },
        Send {
            sender: "bridge.host-a",
            kind: "evt.roles.run",
            v: 2,
            id: "r-impl-1",
            stamp: "20261220T101000Z",
            about: None,
            body: task_run(&impl1, json!(100_000), json!(5_000)),
        },
        Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.turn",
            v: 3,
            id: "t-impl-1",
            stamp: "20261220T101500Z",
            about: about_task("demo", 12, None, None),
            body: worker_turn(
                &impl1,
                "20261220T100500Z-host-a-impl-demo-12-1-1",
                Some("claude-a"),
                Some("claude-opus-5-5"),
                Some(HEAD_1),
            ),
        },
        Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.turn",
            v: 3,
            id: "t-impl-fail",
            stamp: "20261220T102000Z",
            about: about_task("demo", 12, None, None),
            body: failed_turn(
                &impl1,
                "20261220T101600Z-host-a-impl-demo-12-1-2",
                Some("claude-a"),
                Some("claude-opus-5-5"),
                "allowance-spent",
            ),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.bridge.seat",
            v: 1,
            id: "b-rev-1",
            stamp: "20261220T102500Z",
            about: None,
            body: bound(&rev1, Some("codex-b"), Some("gpt-6.2-sol")),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.roles.run",
            v: 2,
            id: "r-rev-1",
            stamp: "20261220T102800Z",
            about: None,
            body: task_run(&rev1, json!(20_000), json!(1_000)),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.roles.receipt",
            v: 2,
            id: "rcpt-1",
            stamp: "20261220T103000Z",
            about: about_task("demo", 12, Some(40), Some(HEAD_1)),
            body: receipt("demo", 12, HEAD_1, "review-final", "findings", 2),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.bridge.seat",
            v: 1,
            id: "b-impl-2",
            stamp: "20261220T104000Z",
            about: None,
            body: bound(&impl2, Some("claude-b"), Some("claude-opus-5-5")),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.roles.run",
            v: 2,
            id: "r-impl-2",
            stamp: "20261220T104500Z",
            about: None,
            body: task_run(&impl2, json!(40_000), json!(2_000)),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.bridge.turn",
            v: 3,
            id: "t-impl-2",
            stamp: "20261220T105000Z",
            about: about_task("demo", 12, None, None),
            body: worker_turn(
                &impl2,
                "20261220T104200Z-host-b-impl-demo-12-2-1",
                Some("claude-b"),
                Some("claude-opus-5-5"),
                Some(HEAD_2),
            ),
        },
        Send {
            sender: "bridge.host-b",
            kind: "evt.roles.receipt",
            v: 2,
            id: "rcpt-2",
            stamp: "20261220T105500Z",
            about: about_task("demo", 12, Some(40), Some(HEAD_2)),
            body: receipt("demo", 12, HEAD_2, "review-final", "clean", 0),
        },
        Send {
            sender: "lander",
            kind: "evt.lander.landed",
            v: 1,
            id: "land-1",
            stamp: "20261220T110000Z",
            about: about_task("demo", 12, Some(40), Some(HEAD_2)),
            body: landed_body(MERGE_1),
        },
        // Escaped defect traced to MERGE_1 (issue 99 is the new defect, not 12).
        Send {
            sender: "bridge.host-a",
            kind: "evt.roles.escaped",
            v: 1,
            id: "esc-1",
            stamp: "20261220T120000Z",
            about: about_task("demo", 99, Some(40), Some(MERGE_1)),
            body: json!({"text": "regression traced to landed merge"}),
        },
    ];
    let mut events = Vec::new();
    for s in sends {
        events.push(b.give(s).await);
    }

    let claude_a = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(
        claude_a["cost"],
        json!({"input_tokens": 100_000, "output_tokens": 5_000})
    );
    assert_eq!(claude_a["findings"], 2);
    assert_eq!(claude_a["failures"], 1);
    assert_eq!(
        claude_a["by"],
        json!([{
            "role": "impl",
            "class": "standard",
            "tasks": [{
                "task": {"repo": "demo", "issue": 12},
                "done_at": "20261220T110000Z",
                "time_s": 3600,
                "cost": {"input_tokens": 100_000, "output_tokens": 5_000},
                "rounds": 2,
                "findings": 2,
            }]
        }])
    );

    let claude_b = b
        .model_doc("doc.usage.model.claude-b.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(
        claude_b["cost"],
        json!({"input_tokens": 40_000, "output_tokens": 2_000})
    );
    assert_eq!(claude_b["findings"], 1);
    assert_eq!(claude_b["failures"], 0);
    assert_eq!(claude_b["by"][0]["tasks"][0]["time_s"], 1200);
    assert_eq!(claude_b["by"][0]["tasks"][0]["rounds"], 2);
    assert_eq!(claude_b["by"][0]["tasks"][0]["findings"], 1);

    let codex_b = b
        .model_doc("doc.usage.model.codex-b.gpt-6_2e2-sol")
        .await
        .unwrap();
    assert_eq!(
        codex_b["cost"],
        json!({"input_tokens": 20_000, "output_tokens": 1_000})
    );
    assert_eq!(codex_b["findings"], 0);
    assert_eq!(codex_b["failures"], 0);
    assert_eq!(codex_b["by"][0]["role"], "review-final");
    assert_eq!(codex_b["by"][0]["tasks"][0]["rounds"], 2);
    assert_eq!(codex_b["by"][0]["tasks"][0]["findings"], 0);

    let host_a = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(
        host_a["cost"],
        json!({"input_tokens": 100_000, "output_tokens": 5_000})
    );
    assert_eq!(host_a["findings"], 2);
    assert_eq!(host_a["failures"], 1);

    let host_b = b.host_doc("doc.usage.host.host-b").await.unwrap();
    assert_eq!(
        host_b["cost"],
        json!({"input_tokens": 60_000, "output_tokens": 3_000})
    );
    assert_eq!(host_b["findings"], 1);
    assert_eq!(host_b["failures"], 0);
    assert_eq!(host_b["by"].as_array().unwrap().len(), 2);

    // Duplicate replay on a fresh service writes nothing at all.
    let writes_before = b.bus.writes().len();
    let again = UsageService::default();
    for msg in &events {
        assert_eq!(again.handle(&b.ctx, msg).await, Handled::Done);
    }
    assert_eq!(b.bus.writes().len(), writes_before);

    // Reverse-order replay produces identical public documents.
    let rev = bench();
    for msg in events.iter().rev() {
        assert_eq!(rev.svc.handle(&rev.ctx, msg).await, Handled::Done);
    }
    assert_eq!(
        rev.model_doc("doc.usage.model.claude-a.claude-opus-5-5")
            .await
            .unwrap(),
        claude_a
    );
    assert_eq!(
        rev.model_doc("doc.usage.model.claude-b.claude-opus-5-5")
            .await
            .unwrap(),
        claude_b
    );
    assert_eq!(
        rev.model_doc("doc.usage.model.codex-b.gpt-6_2e2-sol")
            .await
            .unwrap(),
        codex_b
    );
    assert_eq!(rev.host_doc("doc.usage.host.host-a").await.unwrap(), host_a);
    assert_eq!(rev.host_doc("doc.usage.host.host-b").await.unwrap(), host_b);
}

/// Unknown token readings (`null`) add nothing and never fabricate non-zero totals.
#[tokio::test]
async fn unknown_token_readings_add_nothing_and_known_readings_sum() {
    let b = bench();
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 21,
        binding: 1,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b1",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w, Some("claude-a"), Some("claude-opus-5-5")),
    })
    .await;
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r1",
        stamp: "20261220T100100Z",
        about: None,
        body: task_run(&w, Value::Null, Value::Null),
    })
    .await;
    let doc = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(doc["cost"], json!({"input_tokens": 0, "output_tokens": 0}));

    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r2",
        stamp: "20261220T100200Z",
        about: None,
        body: task_run(&w, json!(120), Value::Null),
    })
    .await;
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r3",
        stamp: "20261220T100300Z",
        about: None,
        body: task_run(&w, Value::Null, json!(45)),
    })
    .await;
    let doc = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(
        doc["cost"],
        json!({"input_tokens": 120, "output_tokens": 45})
    );
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(
        host["cost"],
        json!({"input_tokens": 120, "output_tokens": 45})
    );
}

/// Key encoding follows `key-token.v1` for account underscores and model punctuation.
#[tokio::test]
async fn model_and_host_document_keys_use_key_token_encoding() {
    let b = bench();
    let acct = "acct_one";
    let model = "vendor/gpt-6.2:v1+beta";
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 31,
        binding: 1,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b1",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w, Some(acct), Some(model)),
    })
    .await;
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r1",
        stamp: "20261220T100500Z",
        about: None,
        body: task_run(&w, json!(500), json!(50)),
    })
    .await;

    let expected_key = "doc.usage.model.acct_5fone.vendor_2fgpt-6_2e2_3av1_2bbeta";
    let doc = b.model_doc(expected_key).await.unwrap();
    assert_eq!(doc["account"], acct);
    assert_eq!(doc["model"], model);
    assert_eq!(
        doc["cost"],
        json!({"input_tokens": 500, "output_tokens": 50})
    );
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host["host"], "host-a");
}

/// A pin worker has no account/model and counts only on `doc.usage.host.<host>`.
/// Closing, reopening and re-labelling an issue update `by` cleanly.
#[tokio::test]
async fn pin_worker_issue_close_reopen_and_relabel() {
    let b = bench();
    let w = Worker {
        host: "host-a",
        role: "pin",
        repo: "demo",
        issue: 41,
        binding: 1,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b-pin",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w, None, None),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-1",
        stamp: "20261220T100500Z",
        about: about_repo("demo"),
        body: issue_labelled(41, &["complexity:simple"]),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "close-1",
        stamp: "20261220T101000Z",
        about: about_repo("demo"),
        body: issue_closed(41),
    })
    .await;

    assert!(
        b.ctx
            .hub
            .doc_keys("doc.usage.model.")
            .await
            .unwrap()
            .is_empty()
    );
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host["by"][0]["role"], "pin");
    assert_eq!(host["by"][0]["class"], "simple");
    assert_eq!(host["by"][0]["tasks"][0]["time_s"], 600);

    // Re-labelling moves the task from `simple` to `complex`.
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-2",
        stamp: "20261220T101500Z",
        about: about_repo("demo"),
        body: issue_labelled(41, &["complexity:complex"]),
    })
    .await;
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host["by"].as_array().unwrap().len(), 1);
    assert_eq!(host["by"][0]["class"], "complex");

    // Reopening removes the task from done `by` until closed again.
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "reopen-1",
        stamp: "20261220T102000Z",
        about: about_repo("demo"),
        body: issue_opened(41),
    })
    .await;
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host["by"], json!([]));
}

/// Control seat runs and failed turns fold into model and host records without `by` rows.
#[tokio::test]
async fn control_seat_runs_and_failures_fold_into_model_and_host() {
    let b = bench();
    let tid = "20261223T120000Z-host-a-deputy-1-1";
    let mut fail = example("bridge/evt.bridge.turn.v3.examples/ok/ended-deputy.json");
    fail["id"] = json!(tid);
    fail["phase"] = json!("failed");
    fail["outcome"] = json!("failed");
    fail["ending"] = json!({"kind": "refused", "why": "provider refusal"});
    let mut run = example("roles/evt.roles.run.v2.examples/ok/v3-with-turn.json");
    run["turn"] = json!(tid);
    run["input_tokens"] = json!(300);
    run["output_tokens"] = json!(40);

    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "cr-1",
        stamp: "20261223T120100Z",
        about: None,
        body: run,
    })
    .await;
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.turn",
        v: 3,
        id: "ct-1",
        stamp: "20261223T120200Z",
        about: None,
        body: fail,
    })
    .await;

    let model = b
        .model_doc("doc.usage.model.claude-b.model-b")
        .await
        .unwrap();
    assert_eq!(
        model["cost"],
        json!({"input_tokens": 300, "output_tokens": 40})
    );
    assert_eq!(model["failures"], 1);
    assert_eq!(model["by"], json!([]));

    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(
        host["cost"],
        json!({"input_tokens": 300, "output_tokens": 40})
    );
    assert_eq!(host["failures"], 1);
    assert_eq!(host["by"], json!([]));
}

/// A stop before any private or public rollup write recovers cleanly on redelivery.
#[tokio::test]
async fn crash_between_rollup_writes_recovers_on_redelivery() {
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 51,
        binding: 1,
    };
    for cut in [
        "doc.usage.record-task.demo.51",
        "doc.usage.record-model.claude-a.claude-opus-5-5",
        "doc.usage.model.claude-a.claude-opus-5-5",
        "doc.usage.record-host.host-a",
        "doc.usage.host.host-a",
    ] {
        let b = bench();
        b.give(Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.seat",
            v: 1,
            id: "b1",
            stamp: "20261220T100000Z",
            about: None,
            body: bound(&w, Some("claude-a"), Some("claude-opus-5-5")),
        })
        .await;
        b.bus.cut(cut, 0);
        let run = Send {
            sender: "bridge.host-a",
            kind: "evt.roles.run",
            v: 2,
            id: "r1",
            stamp: "20261220T100500Z",
            about: None,
            body: task_run(&w, json!(777), json!(33)),
        };
        let msg = b.publish(run).await;
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(matches!(handled, Handled::Stuck(_)), "{cut}: {handled:?}");

        let restarted = UsageService::default();
        let done = restarted.handle(&b.ctx, &msg).await;
        assert_eq!(done, Handled::Done, "{cut}");
        let model = b
            .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
            .await
            .unwrap();
        let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
        assert_eq!(
            model["cost"],
            json!({"input_tokens": 777, "output_tokens": 33}),
            "{cut}"
        );
        assert_eq!(
            host["cost"],
            json!({"input_tokens": 777, "output_tokens": 33}),
            "{cut}"
        );
    }
}

/// First-start history scan counts earlier events once and retries if cut before the marker.
#[tokio::test]
async fn first_start_counts_earlier_model_and_host_events() {
    let b = bench();
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 61,
        binding: 1,
    };
    b.publish(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b1",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w, Some("claude-a"), Some("claude-opus-5-5")),
    })
    .await;
    b.publish(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r1",
        stamp: "20261220T100500Z",
        about: None,
        body: task_run(&w, json!(900), json!(90)),
    })
    .await;
    b.publish(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-1",
        stamp: "20261220T100600Z",
        about: about_repo("demo"),
        body: issue_labelled(61, &["complexity:simple"]),
    })
    .await;
    b.publish(Send {
        sender: "lander",
        kind: "evt.lander.landed",
        v: 1,
        id: "land-1",
        stamp: "20261220T101000Z",
        about: about_task("demo", 61, Some(10), Some(HEAD_1)),
        body: landed_body(MERGE_1),
    })
    .await;

    b.bus.cut("doc.usage.record-history", 0);
    assert!(hgl_ai_usage::start(b.ctx.hub.clone()).await.is_err());

    for _ in 0..2 {
        let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
        running.stop().await.unwrap();
        let model = b
            .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
            .await
            .unwrap();
        assert_eq!(
            model["cost"],
            json!({"input_tokens": 900, "output_tokens": 90})
        );
        assert_eq!(model["by"][0]["tasks"][0]["time_s"], 600);
        let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
        assert_eq!(
            host["cost"],
            json!({"input_tokens": 900, "output_tokens": 90})
        );
    }
}

/// Invalid events (wrong sender, zero landed head, oversized issue title, bad version) are refused.
#[tokio::test]
async fn invalid_rollup_events_are_refused() {
    let b = bench();
    let zero_head = "0".repeat(40);
    let mut bad_title = issue_opened(70);
    bad_title["title"] = json!("t".repeat(1025));

    let direct = [
        Send {
            sender: "forge",
            kind: "evt.forge.issue",
            v: 1,
            id: "bad-title",
            stamp: "20261220T100000Z",
            about: about_repo("demo"),
            body: bad_title,
        },
        Send {
            sender: "lander",
            kind: "evt.lander.landed",
            v: 1,
            id: "zero-about-head",
            stamp: "20261220T100000Z",
            about: about_task("demo", 72, Some(10), Some(&zero_head)),
            body: landed_body(MERGE_1),
        },
        Send {
            sender: "bridge.host-a",
            kind: "evt.roles.receipt",
            v: 3,
            id: "bad-receipt-v",
            stamp: "20261220T100000Z",
            about: about_task("demo", 74, Some(10), Some(HEAD_1)),
            body: receipt("demo", 74, HEAD_1, "review", "clean", 0),
        },
    ];
    for s in direct {
        let id = s.id.to_owned();
        let msg = b.publish(s).await;
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(
            matches!(handled, Handled::Refused(_)),
            "{id}: expected Refused, got {handled:?}"
        );
    }

    // Wrong senders (published legitimately then tampered before delivery).
    let wrong_sender = [
        (
            Send {
                sender: "forge",
                kind: "evt.forge.issue",
                v: 1,
                id: "wrong-issue-sender",
                stamp: "20261220T100000Z",
                about: about_repo("demo"),
                body: issue_opened(71),
            },
            "bridge.host-a",
        ),
        (
            Send {
                sender: "lander",
                kind: "evt.lander.landed",
                v: 1,
                id: "wrong-lander-sender",
                stamp: "20261220T100000Z",
                about: about_task("demo", 73, Some(10), Some(HEAD_1)),
                body: landed_body(MERGE_1),
            },
            "forge",
        ),
        (
            Send {
                sender: "bridge.host-a",
                kind: "evt.roles.escaped",
                v: 1,
                id: "wrong-escaped-sender",
                stamp: "20261220T100000Z",
                about: Some(About {
                    repo: Some("demo".into()),
                    head: Some(HEAD_1.into()),
                    ..About::default()
                }),
                body: json!({"text": "defect"}),
            },
            "forge",
        ),
    ];
    for (s, spoofed) in wrong_sender {
        let id = s.id.to_owned();
        let mut msg = b.publish(s).await;
        msg.env.sender = spoofed.into();
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(
            matches!(handled, Handled::Refused(_)),
            "{id}: expected Refused, got {handled:?}"
        );
    }
}

/// Finding 2: landing without `about.issue` (`H -> M`), then escaped on `M`, then writer of `H`
/// resolves the reverse alias and produces the exact same finding as writer-first order.
#[tokio::test]
async fn landing_without_issue_then_escaped_on_merge_then_writer_resolves() {
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 81,
        binding: 1,
    };
    let mut results = Vec::new();
    for writer_first in [true, false] {
        let b = bench();
        b.give(Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.seat",
            v: 1,
            id: "b1",
            stamp: "20261220T100000Z",
            about: None,
            body: bound(&w, Some("claude-a"), Some("claude-opus-5-5")),
        })
        .await;
        b.give(Send {
            sender: "forge",
            kind: "evt.forge.issue",
            v: 1,
            id: "lbl-1",
            stamp: "20261220T100100Z",
            about: about_repo("demo"),
            body: issue_labelled(81, &["complexity:standard"]),
        })
        .await;
        let writer = Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.turn",
            v: 3,
            id: "t-write",
            stamp: "20261220T100500Z",
            about: about_task("demo", 81, None, None),
            body: worker_turn(
                &w,
                "20261220T100200Z-host-a-impl-demo-81-1-1",
                Some("claude-a"),
                Some("claude-opus-5-5"),
                Some(HEAD_1),
            ),
        };
        let landing = Send {
            sender: "lander",
            kind: "evt.lander.landed",
            v: 1,
            id: "land-no-issue",
            stamp: "20261220T101000Z",
            about: Some(About {
                repo: Some("demo".into()),
                pr: Some(40),
                head: Some(HEAD_1.into()),
                ..About::default()
            }),
            body: landed_body(MERGE_1),
        };
        let escaped = Send {
            sender: "bridge.host-a",
            kind: "evt.roles.escaped",
            v: 1,
            id: "esc-merge",
            stamp: "20261220T102000Z",
            about: about_task("demo", 99, Some(40), Some(MERGE_1)),
            body: json!({"text": "escaped via merge commit"}),
        };
        if writer_first {
            b.give(writer).await;
            b.give(landing).await;
            b.give(escaped).await;
        } else {
            b.give(landing).await;
            b.give(escaped).await;
            b.give(writer).await;
        }
        let doc = b
            .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
            .await
            .unwrap();
        assert_eq!(doc["findings"], 1, "writer_first={writer_first}");
        assert_eq!(
            doc["by"][0]["tasks"][0]["findings"], 1,
            "writer_first={writer_first}"
        );
        results.push(doc);
    }
    assert_eq!(results[0]["findings"], results[1]["findings"]);
    assert_eq!(results[0]["by"], results[1]["by"]);
}

/// Finding 3: an unmoved writable turn (`start_head == end_head`) and an unchanged
/// `round-end-done` debt checkpoint do not steal findings from the binding that wrote the head.
#[tokio::test]
async fn unmoved_writable_turn_and_debt_checkpoint_do_not_steal_findings() {
    let b = bench();
    let w1 = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 82,
        binding: 1,
    };
    let w2 = Worker {
        host: "host-b",
        role: "impl",
        repo: "demo",
        issue: 82,
        binding: 2,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b1",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w1, Some("claude-a"), Some("claude-opus-5-5")),
    })
    .await;
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b2",
        stamp: "20261220T101000Z",
        about: None,
        body: bound(&w2, Some("claude-b"), Some("claude-opus-5-5")),
    })
    .await;
    // Binding 1 actually moves start_head -> HEAD_1.
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.turn",
        v: 3,
        id: "t1",
        stamp: "20261220T100500Z",
        about: about_task("demo", 82, None, None),
        body: worker_turn(
            &w1,
            "20261220T100200Z-host-a-impl-demo-82-1-1",
            Some("claude-a"),
            Some("claude-opus-5-5"),
            Some(HEAD_1),
        ),
    })
    .await;
    // Binding 2 runs an unmoved ended turn (`start_head == end_head == HEAD_1`).
    let mut unmoved = worker_turn(
        &w2,
        "20261220T101200Z-host-b-impl-demo-82-2-1",
        Some("claude-b"),
        Some("claude-opus-5-5"),
        Some(HEAD_1),
    );
    unmoved["start_head"] = json!(HEAD_1);
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.bridge.turn",
        v: 3,
        id: "t2-unmoved",
        stamp: "20261220T101500Z",
        about: about_task("demo", 82, None, None),
        body: unmoved,
    })
    .await;
    // Binding 2 also has an unchanged `round-end-done` for a turn whose `start_head == HEAD_1`.
    let debt_id = "20261220T101600Z-host-b-impl-demo-82-2-2";
    let mut started = example("bridge/evt.bridge.turn.v3.examples/ok/started.json");
    started["id"] = json!(debt_id);
    started["host"] = json!("host-b");
    started["seat"] = worker_seat(&w2);
    started["task"] = json!({"repo": "demo", "issue": 82});
    started["binding"] = json!(2);
    started["account"] = json!("claude-b");
    started["start_head"] = json!(HEAD_1);
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.bridge.turn",
        v: 3,
        id: "t2-start",
        stamp: "20261220T101600Z",
        about: about_task("demo", 82, None, None),
        body: started,
    })
    .await;
    let mut red = example("bridge/evt.bridge.turn.v3.examples/ok/round-end-done.json");
    red["id"] = json!(debt_id);
    red["host"] = json!("host-b");
    red["seat"] = worker_seat(&w2);
    red["task"] = json!({"repo": "demo", "issue": 82});
    red["binding"] = json!(2);
    red["end_head"] = json!(HEAD_1);
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.bridge.turn",
        v: 3,
        id: "t2-red",
        stamp: "20261220T101700Z",
        about: about_task("demo", 82, None, None),
        body: red,
    })
    .await;
    // Findings against HEAD_1 must stay on binding 1 (claude-a), never move to binding 2.
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.receipt",
        v: 2,
        id: "rcpt-unmoved",
        stamp: "20261220T102000Z",
        about: about_task("demo", 82, Some(40), Some(HEAD_1)),
        body: receipt("demo", 82, HEAD_1, "review", "findings", 2),
    })
    .await;

    let a = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(a["findings"], 2);
    assert!(
        b.model_doc("doc.usage.model.claude-b.claude-opus-5-5")
            .await
            .is_none()
    );
}

/// Finding 4: a control topic named `impl` and worker `impl` on binding 1 of the same task stay
/// in separate slots and do not charge the topic's runs to the worker's binding.
#[tokio::test]
async fn topic_named_impl_and_worker_impl_do_not_collide() {
    let b = bench();
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 83,
        binding: 1,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b-worker",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w, Some("claude-a"), Some("claude-opus-5-5")),
    })
    .await;
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r-worker",
        stamp: "20261220T100100Z",
        about: None,
        body: task_run(&w, json!(1_000), json!(100)),
    })
    .await;

    // Control seat named `impl` (role `controller`) runs a topic turn + run on demo#83 binding 1.
    let tid = "20261220T100200Z-host-b-impl-demo-83-1-1";
    let mut tturn = example("bridge/evt.bridge.turn.v3.examples/ok/ended-escalate-by-topic.json");
    tturn["id"] = json!(tid);
    tturn["host"] = json!("host-b");
    tturn["seat"] = json!({"kind": "topic", "name": "impl", "repo": "demo", "issue": 83});
    tturn["role"] = json!("controller");
    tturn["task"] = json!({"repo": "demo", "issue": 83});
    tturn["binding"] = json!(1);
    tturn["account"] = json!("codex-b");
    tturn["model"] = json!("gpt-5");
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.bridge.turn",
        v: 3,
        id: "t-topic",
        stamp: "20261220T100300Z",
        about: about_task("demo", 83, None, None),
        body: tturn,
    })
    .await;
    let mut trun = example("roles/evt.roles.run.v2.examples/ok/v3-topic.json");
    trun["host"] = json!("host-b");
    trun["seat"] = json!({"kind": "topic", "name": "impl", "repo": "demo", "issue": 83});
    trun["task"] = json!({"repo": "demo", "issue": 83});
    trun["binding"] = json!(1);
    trun["turn"] = json!(tid);
    trun["input_tokens"] = json!(2_000);
    trun["output_tokens"] = json!(200);
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.roles.run",
        v: 2,
        id: "r-topic",
        stamp: "20261220T100400Z",
        about: None,
        body: trun,
    })
    .await;

    let worker_doc = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(
        worker_doc["cost"],
        json!({"input_tokens": 1_000, "output_tokens": 100})
    );
    let topic_doc = b.model_doc("doc.usage.model.codex-b.gpt-5").await.unwrap();
    assert_eq!(
        topic_doc["cost"],
        json!({"input_tokens": 2_000, "output_tokens": 200})
    );
}

/// Finding 5 & Finding 6: 38-char `review-*` roles and non-role topic names produce valid
/// `record.v1` rows, and two `review-final` models submitting one receipt each get `rounds == 1`.
#[tokio::test]
async fn long_review_roles_topic_names_and_per_model_reviewer_rounds() {
    let b = bench();
    let long_a = format!("review-{}a", "x".repeat(30));
    let long_b = format!("review-{}b", "x".repeat(30));
    assert_eq!(long_a.len(), 38);
    assert_ne!(fit_role(&long_a), fit_role(&long_b));
    assert!(fit_role(&long_a).len() <= 32);

    let rev_a = Worker {
        host: "host-a",
        role: "review-final",
        repo: "demo",
        issue: 84,
        binding: 1,
    };
    let rev_b = Worker {
        host: "host-b",
        role: "review-final",
        repo: "demo",
        issue: 84,
        binding: 2,
    };
    let long_w = Worker {
        host: "host-a",
        role: &long_a,
        repo: "demo",
        issue: 84,
        binding: 1,
    };

    for (id, w, acct, model) in [
        ("b-ra", &rev_a, "codex-a", "gpt-5"),
        ("b-rb", &rev_b, "codex-b", "gpt-6.2-sol"),
        ("b-long", &long_w, "claude-a", "claude-opus-5-5"),
    ] {
        b.give(Send {
            sender: &format!("bridge.{}", w.host),
            kind: "evt.bridge.seat",
            v: 1,
            id,
            stamp: "20261220T100000Z",
            about: None,
            body: bound(w, Some(acct), Some(model)),
        })
        .await;
    }

    // Topic whose seat name starts with a digit and underscore, with control role `designer`.
    let mut tturn = example("bridge/evt.bridge.turn.v3.examples/ok/ended-escalate-by-topic.json");
    tturn["id"] = json!("20261220T100100Z-host-a-1st_seat-demo-84-1-1");
    tturn["host"] = json!("host-a");
    tturn["seat"] = json!({"kind": "topic", "name": "1st_seat", "repo": "demo", "issue": 84});
    tturn["role"] = json!("designer");
    tturn["task"] = json!({"repo": "demo", "issue": 84});
    tturn["binding"] = json!(1);
    tturn["account"] = json!("claude-a");
    tturn["model"] = json!("claude-opus-5-5");
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.turn",
        v: 3,
        id: "t-1st-seat",
        stamp: "20261220T100100Z",
        about: about_task("demo", 84, None, None),
        body: tturn,
    })
    .await;

    // Two review-final receipts, one stamped for codex-a/gpt-5 and one for codex-b/gpt-6.2-sol.
    for (id, sender, acct, model, head, verdict) in [
        (
            "rcpt-a",
            "bridge.host-a",
            "codex-a",
            "gpt-5",
            HEAD_1,
            "findings",
        ),
        (
            "rcpt-b",
            "bridge.host-b",
            "codex-b",
            "gpt-6.2-sol",
            HEAD_2,
            "clean",
        ),
    ] {
        b.clock.set(parse_stamp("20261220T100500Z").unwrap());
        let hub = b.bus.connect(sender);
        let draft = Draft::new(
            "evt.roles.receipt",
            receipt("demo", 84, head, "review-final", verdict, 0),
        )
        .v(2)
        .id(id)
        .about(about_task("demo", 84, Some(40), Some(head)).unwrap())
        .binding(acct, model);
        hub.publish(draft).await.unwrap();
        let msg = hub.fetch(id).await.unwrap().unwrap();
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert_eq!(handled, Handled::Done, "{id}");
    }

    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-84",
        stamp: "20261220T100600Z",
        about: about_repo("demo"),
        body: issue_labelled(84, &["complexity:complex"]),
    })
    .await;
    b.give(Send {
        sender: "lander",
        kind: "evt.lander.landed",
        v: 1,
        id: "land-84",
        stamp: "20261220T101000Z",
        about: about_task("demo", 84, Some(40), Some(HEAD_2)),
        body: landed_body(MERGE_1),
    })
    .await;

    let ra = b.model_doc("doc.usage.model.codex-a.gpt-5").await.unwrap();
    let rb = b
        .model_doc("doc.usage.model.codex-b.gpt-6_2e2-sol")
        .await
        .unwrap();
    assert_eq!(ra["by"][0]["tasks"][0]["rounds"], 1);
    assert_eq!(rb["by"][0]["tasks"][0]["rounds"], 1);

    // Long review role AND `1st_seat` topic (`designer`) both appear as valid `by` rows.
    let ca = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    let roles: Vec<&str> = ca["by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["role"].as_str().unwrap())
        .collect();
    assert!(roles.contains(&"designer"), "{roles:?}");
    assert!(roles.contains(&fit_role(&long_a).as_str()), "{roles:?}");
    assert!(
        ca["by"]
            .as_array()
            .unwrap()
            .iter()
            .any(|group| group["role"] == fit_role(&long_a) && group["full_role"] == long_a)
    );
}

/// Finding 7: `folded` advances monotonically across reopen and late identifying control turns.
#[tokio::test]
async fn folded_advances_on_reopen_and_late_identifying_control_turn() {
    let b = bench();
    let w = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 85,
        binding: 1,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b1",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&w, Some("claude-a"), Some("claude-opus-5-5")),
    })
    .await;
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "r1",
        stamp: "20261220T100100Z",
        about: None,
        body: task_run(&w, json!(100), json!(10)),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-85",
        stamp: "20261220T100200Z",
        about: about_repo("demo"),
        body: issue_labelled(85, &["complexity:simple"]),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "close-85",
        stamp: "20261220T100500Z",
        about: about_repo("demo"),
        body: issue_closed(85),
    })
    .await;
    let closed = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(closed["folded"]["id"], "close-85");
    let closed_place = closed["folded"]["place"].as_u64().unwrap();

    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "reopen-85",
        stamp: "20261220T101000Z",
        about: about_repo("demo"),
        body: issue_opened(85),
    })
    .await;
    let reopened = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(reopened["by"], json!([]));
    assert_eq!(reopened["folded"]["id"], "reopen-85");
    assert!(reopened["folded"]["place"].as_u64().unwrap() > closed_place);

    // Control run arrives before its clean identifying turn: model doc's `folded` names the turn.
    let tid = "20261223T130000Z-host-a-deputy-1-2";
    let mut run = example("roles/evt.roles.run.v2.examples/ok/v3-with-turn.json");
    run["turn"] = json!(tid);
    run["input_tokens"] = json!(50);
    run["output_tokens"] = json!(5);
    let mut clean = example("bridge/evt.bridge.turn.v3.examples/ok/ended-deputy.json");
    clean["id"] = json!(tid);

    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id: "cr-early",
        stamp: "20261223T130100Z",
        about: None,
        body: run,
    })
    .await;
    assert!(
        b.model_doc("doc.usage.model.claude-b.model-b")
            .await
            .is_none()
    );
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.turn",
        v: 3,
        id: "ct-late",
        stamp: "20261223T130200Z",
        about: None,
        body: clean,
    })
    .await;
    let model = b
        .model_doc("doc.usage.model.claude-b.model-b")
        .await
        .unwrap();
    assert_eq!(model["folded"]["id"], "ct-late");
}

/// Finding 8: valid 128-char models whose raw `key_token` exceeds 300 bytes (e.g. 87 dots + 41
/// letters) still publish distinct valid `doc.usage.model.*` records instead of being dropped.
#[tokio::test]
async fn punctuation_heavy_128_char_models_publish_distinct_records() {
    let b = bench();
    let m1 = format!("{}{}a", ".".repeat(87), "m".repeat(40));
    let m2 = format!("{}{}b", ".".repeat(87), "m".repeat(40));
    assert_eq!((m1.len(), m2.len()), (128, 128));
    let f1 = fit_model(&m1).unwrap();
    let f2 = fit_model(&m2).unwrap();
    assert_ne!(f1, f2);

    for (issue, id_b, id_r, model) in [
        (86, "b-m1", "r-m1", &m1),
        (87, "b-m2", "r-m2", &m2),
        (88, "b-alias", "r-alias", &f1),
    ] {
        let w = Worker {
            host: "host-a",
            role: "impl",
            repo: "demo",
            issue,
            binding: 1,
        };
        b.give(Send {
            sender: "bridge.host-a",
            kind: "evt.bridge.seat",
            v: 1,
            id: id_b,
            stamp: "20261220T100000Z",
            about: None,
            body: bound(&w, Some("claude-a"), Some(model)),
        })
        .await;
        b.give(Send {
            sender: "bridge.host-a",
            kind: "evt.roles.run",
            v: 2,
            id: id_r,
            stamp: "20261220T100100Z",
            about: None,
            body: task_run(&w, json!(111), json!(11)),
        })
        .await;
    }

    let keys = b.ctx.hub.doc_keys("doc.usage.model.").await.unwrap();
    assert_eq!(keys.len(), 3, "{keys:?}");
    for model in [&m1, &m2, &f1] {
        let token = hgl_ai_kit::hub::key_token(&fit_model(model).unwrap()).unwrap();
        let doc = b
            .model_doc(&format!("doc.usage.model.claude-a.{token}"))
            .await
            .unwrap();
        assert_eq!(doc["model"], model.as_str());
        assert_eq!(
            doc["cost"],
            json!({"input_tokens": 111, "output_tokens": 11})
        );
    }
}

/// Finding 7: a late binding without a run on an already closed, classified task advances
/// `folded` to the binding, and reopening a bound-only task while an older task remains on the
/// target advances `folded` to the reopen event instead of reverting to the older task.
#[tokio::test]
async fn late_binding_without_run_and_bound_only_reopen_advance_folded() {
    let b = bench();

    // Part A: classified, closed task receives a late binding with no run.
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-88",
        stamp: "20261220T100000Z",
        about: about_repo("demo"),
        body: issue_labelled(88, &["complexity:simple"]),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "close-88",
        stamp: "20261220T100100Z",
        about: about_repo("demo"),
        body: issue_closed(88),
    })
    .await;
    let late = Worker {
        host: "host-a",
        role: "impl",
        repo: "demo",
        issue: 88,
        binding: 1,
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "b-late-88",
        stamp: "20261220T100500Z",
        about: None,
        body: bound(&late, Some("claude-a"), Some("claude-opus-5-5")),
    })
    .await;
    let model = b
        .model_doc("doc.usage.model.claude-a.claude-opus-5-5")
        .await
        .unwrap();
    assert_eq!(model["by"][0]["tasks"][0]["task"]["issue"], 88);
    assert_eq!(model["folded"]["id"], "b-late-88");
    let host_a = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host_a["folded"]["id"], "b-late-88");

    // Part B: bound-only task closed then reopened while an older task remains on host-b.
    let older = Worker {
        host: "host-b",
        role: "pin",
        repo: "demo",
        issue: 89,
        binding: 1,
    };
    let newer = Worker {
        host: "host-b",
        role: "impl",
        repo: "demo",
        issue: 90,
        binding: 1,
    };
    let account = Some("claude-b");
    let model = Some("model-b");
    for (id, body) in [
        ("b-89", bound(&older, None, None)),
        ("b-90", bound(&newer, account, model)),
    ] {
        b.give(Send {
            sender: "bridge.host-b",
            kind: "evt.bridge.seat",
            v: 1,
            id,
            stamp: "20261220T100000Z",
            about: None,
            body,
        })
        .await;
    }
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-89",
        stamp: "20261220T100100Z",
        about: about_repo("demo"),
        body: issue_labelled(89, &["complexity:simple"]),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "close-89",
        stamp: "20261220T100200Z",
        about: about_repo("demo"),
        body: issue_closed(89),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "lbl-90",
        stamp: "20261220T100300Z",
        about: about_repo("demo"),
        body: issue_labelled(90, &["complexity:simple"]),
    })
    .await;
    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "close-90",
        stamp: "20261220T100400Z",
        about: about_repo("demo"),
        body: issue_closed(90),
    })
    .await;
    let both = b.host_doc("doc.usage.host.host-b").await.unwrap();
    let groups = both["by"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    let mut closed_issues: Vec<_> = groups
        .iter()
        .flat_map(|group| group["tasks"].as_array().unwrap())
        .map(|row| row["task"]["issue"].as_u64().unwrap())
        .collect();
    closed_issues.sort_unstable();
    assert_eq!(closed_issues, [89, 90]);
    assert_eq!(both["folded"]["id"], "close-90");
    let closed_place = both["folded"]["place"].as_u64().unwrap();

    b.give(Send {
        sender: "forge",
        kind: "evt.forge.issue",
        v: 1,
        id: "reopen-90",
        stamp: "20261220T100600Z",
        about: about_repo("demo"),
        body: issue_opened(90),
    })
    .await;
    let after = b.host_doc("doc.usage.host.host-b").await.unwrap();
    let groups = after["by"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let tasks = groups[0]["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["task"]["issue"], 89);
    assert_eq!(after["folded"]["id"], "reopen-90");
    assert!(after["folded"]["place"].as_u64().unwrap() > closed_place);

    let rebound = Worker {
        binding: 2,
        ..newer
    };
    b.give(Send {
        sender: "bridge.host-b",
        kind: "evt.bridge.seat",
        v: 1,
        id: "rebind-90",
        stamp: "20261220T100700Z",
        about: None,
        body: bound(&rebound, account, model),
    })
    .await;

    assert_eq!(b.host_doc("doc.usage.host.host-b").await.unwrap(), after);
    let model = b
        .model_doc("doc.usage.model.claude-b.model-b")
        .await
        .unwrap();
    assert_eq!(model["folded"], after["folded"]);
    assert_eq!(model["by"], json!([]));
}

#[tokio::test]
async fn token_updates_reuse_an_unchanged_completed_leaf() {
    let b = bench();
    let done = Worker {
        host: "host-a",
        role: "pin",
        repo: "demo",
        issue: 41,
        binding: 1,
    };
    let active = Worker {
        role: "impl",
        issue: 12,
        ..done
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "done-seat",
        stamp: "20261220T100000Z",
        about: None,
        body: bound(&done, None, None),
    })
    .await;
    for (id, body) in [
        ("label", issue_labelled(41, &["complexity:simple"])),
        ("close", issue_closed(41)),
    ] {
        b.give(Send {
            sender: "forge",
            kind: "evt.forge.issue",
            v: 1,
            id,
            stamp: "20261220T101000Z",
            about: about_repo("demo"),
            body,
        })
        .await;
    }
    let leaves = b
        .ctx
        .hub
        .doc_keys("doc.usage.record-hleaf.host-a.")
        .await
        .unwrap();
    let [completed] = leaves.as_slice() else {
        panic!("expected one completed leaf: {leaves:?}")
    };
    b.give(Send {
        sender: "bridge.host-a",
        kind: "evt.bridge.seat",
        v: 1,
        id: "active-seat",
        stamp: "20261220T101500Z",
        about: None,
        body: bound(&active, Some("claude-a"), Some("model-a")),
    })
    .await;
    let run = |id| Send {
        sender: "bridge.host-a",
        kind: "evt.roles.run",
        v: 2,
        id,
        stamp: "20261220T102000Z",
        about: None,
        body: task_run(&active, json!(100), json!(5)),
    };
    b.give(run("warm")).await;
    let gate = b.bus.gate(&format!("get:{completed}"));
    tokio::select! {
        () = gate.reached() => panic!("reread the completed leaf"),
        _ = b.give(run("more")) => {}
    }
    gate.open();
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host["by"][0]["tasks"][0]["task"]["issue"], 41);
    assert_eq!(host["cost"]["input_tokens"], 200);

    // A second instance advances the completed branch. The warm instance must
    // pick up the new class without reusing rows from the previous revision.
    let change = b
        .publish(Send {
            sender: "forge",
            kind: "evt.forge.issue",
            v: 1,
            id: "new-class",
            stamp: "20261220T103000Z",
            about: about_repo("demo"),
            body: issue_labelled(41, &["complexity:complex"]),
        })
        .await;
    assert_eq!(
        UsageService::default().handle(&b.ctx, &change).await,
        Handled::Done
    );
    b.give(run("after-change")).await;
    let host = b.host_doc("doc.usage.host.host-a").await.unwrap();
    assert_eq!(host["by"][0]["class"], "complex");
}
