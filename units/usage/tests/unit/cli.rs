//! CLI command tests for `usage show` filters, `usage seats [SEAT]`, and `usage task REPO#N`
//! on `MemoryHub` and `ScriptedClock` (hgl-ai#5447).

use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::command::{WithValue, exit_code_for};
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Hub, ScriptedClock, Seat};
use hgl_ai_usage::task::{Bound, Change, Task, TaskUsage, Tokens};
use hgl_ai_usage::{Runtime, command, schema, usage_doc_name};
use serde_json::{Value, json};

use super::tasks::inputs;
use super::{reading, record_from};

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn contract_json(path: &str) -> Value {
    serde_json::from_str(&inputs::CONTRACTS[path]).unwrap()
}

#[tokio::test]
async fn usage_show_filters_by_runtime_host_and_all() {
    let clock = Arc::new(ScriptedClock::new(parse_stamp("20261218T170000Z").unwrap()));
    let bus = MemoryHub::new(clock);
    let hub = bus.connect("usage");
    let run = async |line: &str| command::run(&hub, &words(line)).await;

    let mut claude_h1 = reading("host-1", "claude-h1", "20261218T163000Z");
    claude_h1.runtime = Runtime::Claude;
    let claude_h1_rec = record_from(&claude_h1, 1);

    let codex_h1 = reading("host-1", "codex-h1", "20261218T163000Z");
    let codex_h1_rec = record_from(&codex_h1, 2);

    let codex_h2 = reading("host-2", "codex-h2", "20261218T163000Z");
    let codex_h2_rec = record_from(&codex_h2, 3);

    // Older than its 5h window: stale ("not seen").
    let mut claude_stale = reading("host-2", "claude-stale", "20261218T100000Z");
    claude_stale.runtime = Runtime::Claude;
    let claude_stale_rec = record_from(&claude_stale, 4);

    // Replaced on host-1.
    let mut agy_replaced = reading("host-1", "agy-old", "20261218T163000Z");
    agy_replaced.runtime = Runtime::Agy;
    let mut agy_replaced_rec = record_from(&agy_replaced, 5);
    agy_replaced_rec.replaced_by = Some(claude_h1_rec.account.clone());

    for rec in [
        &claude_h1_rec,
        &codex_h1_rec,
        &codex_h2_rec,
        &claude_stale_rec,
        &agy_replaced_rec,
    ] {
        hub.doc_create(&rec.doc_name(), serde_json::to_value(rec).unwrap())
            .await
            .unwrap();
    }

    // --runtime alone hides stale claude record.
    let only_claude = run("show --runtime claude").await.unwrap();
    let claude_recs = only_claude.value["records"].as_array().unwrap();
    assert_eq!(claude_recs.len(), 1);
    assert_eq!(claude_recs[0]["account"], claude_h1_rec.account);
    assert!(only_claude.text.contains(&claude_h1_rec.account));
    assert!(!only_claude.text.contains(&codex_h1_rec.account));
    assert!(!only_claude.text.contains("STATE"));

    // --runtime + --all includes stale claude record with state.
    let all_claude = run("show --all --runtime=claude").await.unwrap();
    let all_claude_recs = all_claude.value["records"].as_array().unwrap();
    assert_eq!(all_claude_recs.len(), 2);
    assert!(all_claude.text.contains("STATE"));
    assert!(all_claude.text.contains("not seen"));
    assert!(
        all_claude_recs
            .iter()
            .any(|r| r["account"] == claude_stale_rec.account && r["state"] == "not seen")
    );

    // --host filters across runtimes; --all brings back replaced record.
    let host1 = run("show --host host-1").await.unwrap();
    assert_eq!(host1.value["records"].as_array().unwrap().len(), 2);
    assert!(!host1.text.contains(&agy_replaced_rec.account));
    let host1_all = run("show --host=host-1 --all").await.unwrap();
    assert_eq!(host1_all.value["records"].as_array().unwrap().len(), 3);
    assert!(host1_all.text.contains("replaced"));

    // Combined --runtime and --host in either order.
    let combined = run("usage show --host host-2 --runtime codex")
        .await
        .unwrap();
    let combined_recs = combined.value["records"].as_array().unwrap();
    assert_eq!(combined_recs.len(), 1);
    assert_eq!(combined_recs[0]["account"], codex_h2_rec.account);

    // Matching records exist, but all are stale.
    let all_stale = run("show --runtime claude --host host-2").await.unwrap();
    assert_eq!(all_stale.value["records"], json!([]));
    assert!(
        all_stale
            .text
            .contains("every matching usage record is replaced or not seen"),
        "{}",
        all_stale.text
    );

    // No records match the filter at all.
    let empty = run("show --runtime kimi").await.unwrap();
    assert_eq!(empty.value["records"], json!([]));
    assert_eq!(empty.text, "no matching usage records\n");

    // Unreadable records are filtered by --runtime prefix, but kept under --host alone.
    let bad_claude = usage_doc_name(Runtime::Claude, "aaaaaaaaaaaa");
    let bad_codex = usage_doc_name(Runtime::Codex, "bbbbbbbbbbbb");
    hub.doc_create(&bad_claude, json!("junk")).await.unwrap();
    hub.doc_create(&bad_codex, json!("junk")).await.unwrap();

    let claude_unreadable = run("show --runtime claude").await.unwrap();
    assert_eq!(
        claude_unreadable.value["unreadable"],
        json!(["claude.aaaaaaaaaaaa"])
    );
    assert!(claude_unreadable.text.contains("claude.aaaaaaaaaaaa"));
    assert!(!claude_unreadable.text.contains("codex.bbbbbbbbbbbb"));

    let host_unreadable = run("show --host host-1").await.unwrap();
    let listed = host_unreadable.value["unreadable"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
}

#[tokio::test]
async fn usage_show_rejects_bad_flags_and_values() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let run = async |line: &str| command::run(&hub, &words(line)).await;

    for bad in [
        "show --unknown",
        "show --runtime",
        "show --runtime bogus",
        "show --runtime=",
        "show --host",
        "show --host BAD_HOST",
        "show --host=",
        "show --all=true",
        "show --all --all",
        "show --runtime claude --runtime codex",
        "show --host host-1 --host host-2",
        "show extra",
    ] {
        let err = run(bad).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 2, "{bad}: {err:#}");
    }
}

#[tokio::test]
async fn usage_seats_lists_reads_named_and_handles_missing_and_unreadable() {
    let clock = Arc::new(ScriptedClock::new(parse_stamp("20261223T170000Z").unwrap()));
    let bus = MemoryHub::new(clock);
    let hub = bus.connect("usage");
    let run = async |line: &str| command::run(&hub, &words(line)).await;

    // Empty hub.
    let none = run("seats").await.unwrap();
    assert_eq!(none.text, "no seat usage records\n");
    assert_eq!(none.value, json!({ "seats": [] }));

    let missing = run("seats deputy").await.unwrap_err();
    assert_eq!(exit_code_for(&missing), 1);
    assert!(missing.to_string().contains("no seat usage record"));
    assert_eq!(
        missing.downcast_ref::<WithValue>().unwrap().value,
        json!({ "seat": "deputy" })
    );

    // Valid control seat (with days + cost), underscore seat (key_token), and direct key.
    let deputy = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy-days.json");
    hub.doc_create("doc.usage.seat.control.deputy", deputy.clone())
        .await
        .unwrap();
    let seat_a = json!({
        "seat": "seat_a",
        "turns": 4,
        "outcomes": {"clean": 3, "failed": 1},
        "input_tokens": 50_000,
        "output_tokens": 1_200,
        "last": {
            "id": "20261223T163000Z-host-a-seat_a-1-1",
            "seat": "seat_a",
            "outcome": "failed",
            "ended_at": "20261223T164500Z"
        },
        "folded": {"place": 10, "id": "evt-seat-a"}
    });
    hub.doc_create("doc.usage.seat.control.seat_5fa", seat_a.clone())
        .await
        .unwrap();
    let direct = contract_json("usage/doc.usage.seat.v1.examples/ok/busy.json");
    hub.doc_create("doc.usage.seat.impl-1", direct.clone())
        .await
        .unwrap();

    // List all seats.
    let listed = run("seats").await.unwrap();
    let items = listed.value["seats"].as_array().unwrap();
    let names: Vec<_> = items
        .iter()
        .map(|item| item["seat"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["deputy", "impl-1", "seat_a"]);
    assert!(listed.text.contains("SEAT"), "{}", listed.text);
    assert!(listed.text.contains("1.84 USD"), "{}", listed.text);
    assert!(listed.text.contains("20261223T164500Z"), "{}", listed.text);
    assert!(listed.text.contains("15m"), "{}", listed.text);
    assert!(!listed.text.contains("DAY"), "{}", listed.text);

    // Named seat includes daily breakdown and exact JSON document.
    let one = run("usage seats deputy").await.unwrap();
    assert_eq!(one.value, json!({ "seats": [deputy] }));
    assert!(one.text.contains("DAY"), "{}", one.text);
    assert!(one.text.contains("claude-opus-5-5"), "{}", one.text);
    assert!(one.text.contains("UNKNOWN"), "{}", one.text);

    // Underscore seat resolves via key_token and direct key resolves via fallback.
    let by_token = run("seats seat_a").await.unwrap();
    assert_eq!(by_token.value, json!({ "seats": [seat_a] }));
    let by_direct = run("seats impl-1").await.unwrap();
    assert_eq!(by_direct.value, json!({ "seats": [direct] }));

    // Unreadable and mis-keyed seat records.
    hub.doc_create("doc.usage.seat.control.broken", json!("junk"))
        .await
        .unwrap();
    let mut miskeyed = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy.json");
    miskeyed["seat"] = json!("other");
    hub.doc_create("doc.usage.seat.control.miskeyed", miskeyed)
        .await
        .unwrap();

    let with_bad = run("seats").await.unwrap();
    assert_eq!(with_bad.value["seats"].as_array().unwrap().len(), 3);
    assert_eq!(
        with_bad.value["unreadable"],
        json!(["control.broken", "control.miskeyed"])
    );
    assert!(
        with_bad
            .text
            .contains("control.broken: its record cannot be read")
    );
    assert!(
        with_bad
            .text
            .contains("control.miskeyed: its record cannot be read")
    );

    for bad_seat in ["broken", "miskeyed"] {
        let cmd = format!("seats {bad_seat}");
        let err = run(&cmd).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 1, "{bad_seat}: {err:#}");
        assert!(err.to_string().contains("cannot be read"), "{err:#}");
        assert_eq!(
            err.downcast_ref::<WithValue>().unwrap().value["unreadable"],
            json!([format!("control.{bad_seat}")])
        );
    }

    // Invalid seat arguments fail with Usage (exit 2).
    for bad in ["seats --unknown", "seats BAD!", "seats deputy extra"] {
        let err = run(bad).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 2, "{bad}: {err:#}");
    }
}

#[tokio::test]
async fn usage_task_reads_valid_empty_missing_and_unreadable_records() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let run = async |line: &str| command::run(&hub, &words(line)).await;

    // Missing task record returns exit 1 with structured JSON.
    let missing = run("task demo#12").await.unwrap_err();
    assert_eq!(exit_code_for(&missing), 1);
    let why = missing.to_string();
    assert!(why.contains("no usage record for task demo#12"), "{why}");
    assert_eq!(
        missing.downcast_ref::<WithValue>().unwrap().value,
        json!({ "task": { "repo": "demo", "issue": 12 } })
    );

    // Valid task with key_token repo name, multiple bindings, effort, pin, and control topic.
    let task = Task {
        repo: "my.repo".into(),
        issue: 42,
    };
    let mut usage = TaskUsage::default();
    let changes = [
        Change::Bound {
            role: "impl".into(),
            number: 1,
            bound: Bound {
                host: "host-a".into(),
                account: Some("claude-a".into()),
                model: Some("claude-opus-5-5".into()),
                effort: Some("high".into()),
            },
        },
        Change::Run {
            seat: Seat::Worker {
                role: "impl".into(),
                repo: "my.repo".into(),
                issue: 42,
            },
            binding: 1,
            event: "r1".into(),
            tokens: Tokens(Some(100_000), Some(5_000)),
        },
        Change::Bound {
            role: "impl".into(),
            number: 2,
            bound: Bound {
                host: "host-b".into(),
                account: Some("claude-b".into()),
                model: Some("claude-opus-5-5".into()),
                effort: None,
            },
        },
        Change::Run {
            seat: Seat::Worker {
                role: "impl".into(),
                repo: "my.repo".into(),
                issue: 42,
            },
            binding: 2,
            event: "r2".into(),
            tokens: Tokens(Some(25_000), Some(1_500)),
        },
        Change::Bound {
            role: "pin".into(),
            number: 1,
            bound: Bound {
                host: "host-a".into(),
                account: None,
                model: None,
                effort: None,
            },
        },
        Change::Run {
            seat: Seat::Worker {
                role: "pin".into(),
                repo: "my.repo".into(),
                issue: 42,
            },
            binding: 1,
            event: "r3".into(),
            tokens: Tokens(Some(0), Some(0)),
        },
        Change::Run {
            seat: Seat::Topic {
                name: "designer".into(),
                repo: "my.repo".into(),
                issue: 42,
            },
            binding: 1,
            event: "r4".into(),
            tokens: Tokens(Some(9_000), Some(600)),
        },
    ];
    for change in &changes {
        assert!(usage.apply(change).unwrap());
    }
    let doc_name = task.doc_name().unwrap();
    assert_eq!(doc_name, "doc.usage.task.my_2erepo.42");
    hub.doc_create(&doc_name, serde_json::to_value(&usage).unwrap())
        .await
        .unwrap();

    let shown = run("usage task my.repo#42").await.unwrap();
    assert!(
        schema::accepts("evt.usage.cost.v1", &shown.value),
        "{}",
        shown.value
    );
    assert_eq!(
        shown.value["cost"],
        json!({ "input_tokens": 134_000, "output_tokens": 7_100 })
    );
    assert!(shown.text.contains("EFFORT"), "{}", shown.text);
    assert!(shown.text.contains("high"), "{}", shown.text);
    assert!(shown.text.contains("125000"), "{}", shown.text);
    assert!(shown.text.contains("control:designer"), "{}", shown.text);
    assert!(shown.text.contains("134000"), "{}", shown.text);

    // Valid task record with only unbound runs has no counted totals yet.
    let pending_task = Task {
        repo: "demo".into(),
        issue: 99,
    };
    let mut pending = TaskUsage::default();
    pending
        .apply(&Change::Run {
            seat: Seat::Worker {
                role: "impl".into(),
                repo: "demo".into(),
                issue: 99,
            },
            binding: 1,
            event: "r-pending".into(),
            tokens: Tokens(Some(100), Some(10)),
        })
        .unwrap();
    hub.doc_create(
        &pending_task.doc_name().unwrap(),
        serde_json::to_value(&pending).unwrap(),
    )
    .await
    .unwrap();
    let uncounted = run("task demo#99").await.unwrap();
    assert_eq!(uncounted.text, "no counted usage for task demo#99\n");
    assert_eq!(
        uncounted.value,
        json!({
            "task": { "repo": "demo", "issue": 99 },
            "cost": null,
            "workers": []
        })
    );

    // Unreadable task records return exit 1 with structured JSON.
    for (issue, junk) in [
        (77u64, json!("junk")),
        (78, json!({ "not": "a task" })),
        (79, json!({ "workers": "bad" })),
    ] {
        let name = format!("doc.usage.task.demo.{issue}");
        hub.doc_create(&name, junk).await.unwrap();
        let cmd = format!("task demo#{issue}");
        let err = run(&cmd).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 1, "{issue}: {err:#}");
        assert!(err.to_string().contains("cannot be read"), "{err:#}");
        assert_eq!(
            err.downcast_ref::<WithValue>().unwrap().value["unreadable"],
            json!([name])
        );
    }

    // Invalid task arguments return Usage (exit 2).
    for bad in [
        "task",
        "task demo#12 extra",
        "task demo",
        "task #12",
        "task demo#0",
        "task demo#01",
        "task demo#abc",
        "task -bad#1",
        "task demo#1#2",
    ] {
        let err = run(bad).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 2, "{bad}: {err:#}");
    }
}
