//! CLI command tests for `usage show` filters, `usage seats [SEAT]`, `usage task REPO#N`,
//! `usage pr REPO#PR`, and `usage costs [--repo REPO] [--limit N]` on `MemoryHub` and
//! `ScriptedClock` (hgl-ai#5447, hgl-ai#5501).

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::command::{self as kit_cmd, EXIT_FAIL, EXIT_USAGE, WithValue, exit_code_for};
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::{Hub, ScriptedClock, Seat};
use hgl_ai_usage::task::{Bound, Change, Task, TaskUsage, Tokens};
use hgl_ai_usage::{Runtime, command, cost, program, schema, usage_doc_name};
use serde_json::{Value, json};

use super::tasks::inputs;
use super::{reading, record_from};

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn contract_json(path: &str) -> Value {
    serde_json::from_str(&inputs::CONTRACTS[path]).unwrap()
}

struct UsageCmd {
    hub: Arc<dyn Hub>,
}

impl kit_cmd::Command for UsageCmd {
    fn unit(&self) -> &str {
        "usage"
    }

    fn version(&self) -> &str {
        "test"
    }

    fn run(&self, ctx: &kit_cmd::Ctx) -> anyhow::Result<kit_cmd::Done> {
        let _ = command::serves(&ctx.args)?;
        tokio::runtime::Builder::new_current_thread()
            .build()?
            .block_on(command::run(&*self.hub, &ctx.args))
    }
}

async fn invoke_cli(hub: Arc<dyn Hub>, line: &str) -> (i32, String, String) {
    let args = words(line);
    tokio::task::spawn_blocking(move || {
        let cmd = UsageCmd { hub };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = kit_cmd::run(&cmd, &args, &mut io::empty(), &mut out, &mut err);
        let text = |b| String::from_utf8(b).unwrap();
        (code, text(out), text(err))
    })
    .await
    .unwrap()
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

    // Valid control seat (with days + cost), underscore seat (key_token), direct fallback,
    // and a sparse record with neither turns nor outcomes.
    let deputy = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy-days.json");
    hub.doc_create("doc.usage.seat.control.deputy", deputy.clone())
        .await
        .unwrap();
    // Stale fallback doc for deputy must be shadowed by doc.usage.seat.control.deputy in list.
    let deputy_fallback = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy.json");
    hub.doc_create("doc.usage.seat.deputy", deputy_fallback)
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
    let sparse = json!({
        "seat": "sparse",
        "folded": {"place": 11, "id": "evt-sparse"}
    });
    hub.doc_create("doc.usage.seat.control.sparse", sparse.clone())
        .await
        .unwrap();

    // List all seats: control.deputy shadows direct deputy, so only one deputy row appears.
    let listed = run("seats").await.unwrap();
    let items = listed.value["seats"].as_array().unwrap();
    let names: Vec<_> = items
        .iter()
        .map(|item| item["seat"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["deputy", "impl-1", "seat_a", "sparse"]);
    assert_eq!(items[0], deputy);
    assert!(listed.text.contains("DAYS_COST"), "{}", listed.text);
    assert!(
        listed
            .text
            .contains("1.84 USD (partial, 2026-12-23..2026-12-24)"),
        "{}",
        listed.text
    );
    assert!(listed.text.contains("20261223T164500Z"), "{}", listed.text);
    assert!(listed.text.contains("15m"), "{}", listed.text);
    assert!(!listed.text.contains("DAY "), "{}", listed.text);
    let sparse_line = listed
        .text
        .lines()
        .find(|line| line.starts_with("sparse"))
        .unwrap();
    let sparse_cols: Vec<_> = sparse_line.split_whitespace().collect();
    assert_eq!(sparse_cols, ["sparse", "-", "-", "-", "-", "-", "-", "-"]);

    // Named seat includes daily breakdown and exact JSON document.
    let one = run("usage seats deputy").await.unwrap();
    assert_eq!(one.value, json!({ "seats": [deputy] }));
    assert!(one.text.contains("DAY "), "{}", one.text);
    assert!(one.text.contains("claude-opus-5-5"), "{}", one.text);
    assert!(one.text.contains("UNKNOWN"), "{}", one.text);

    // Underscore seat resolves via key_token and direct key resolves via fallback.
    let by_token = run("seats seat_a").await.unwrap();
    assert_eq!(by_token.value, json!({ "seats": [seat_a] }));
    let by_direct = run("seats impl-1").await.unwrap();
    assert_eq!(by_direct.value, json!({ "seats": [direct] }));

    // Unreadable, mis-keyed, mismatched last.seat, and overflowing-outcomes seat records.
    hub.doc_create("doc.usage.seat.control.broken", json!("junk"))
        .await
        .unwrap();
    let mut miskeyed = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy.json");
    miskeyed["seat"] = json!("other");
    hub.doc_create("doc.usage.seat.control.miskeyed", miskeyed)
        .await
        .unwrap();
    let mut wrong_last = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy.json");
    wrong_last["seat"] = json!("wronglast");
    wrong_last["last"]["seat"] = json!("designer");
    hub.doc_create("doc.usage.seat.control.wronglast", wrong_last)
        .await
        .unwrap();
    let overflow = json!({
        "seat": "overflow",
        "outcomes": {"clean": u64::MAX, "failed": 1},
        "folded": {"place": 12, "id": "evt-overflow"}
    });
    hub.doc_create("doc.usage.seat.control.overflow", overflow)
        .await
        .unwrap();

    let with_bad = run("seats").await.unwrap();
    assert_eq!(with_bad.value["seats"].as_array().unwrap().len(), 4);
    assert_eq!(
        with_bad.value["unreadable"],
        json!([
            "control.broken",
            "control.miskeyed",
            "control.overflow",
            "control.wronglast"
        ])
    );

    for bad_seat in ["broken", "miskeyed", "overflow", "wronglast"] {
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

    // Leading-hyphen repo names are valid in is_repo and evt.usage.cost.v1.
    let dash_task = Task {
        repo: "-demo".into(),
        issue: 12,
    };
    let mut dash_usage = TaskUsage::default();
    dash_usage
        .apply(&Change::Bound {
            role: "impl".into(),
            number: 1,
            bound: Bound {
                host: "host-a".into(),
                account: Some("claude-a".into()),
                model: Some("claude-opus-5-5".into()),
                effort: None,
            },
        })
        .unwrap();
    dash_usage
        .apply(&Change::Run {
            seat: Seat::Worker {
                role: "impl".into(),
                repo: "-demo".into(),
                issue: 12,
            },
            binding: 1,
            event: "r-dash".into(),
            tokens: Tokens(Some(10), Some(5)),
        })
        .unwrap();
    hub.doc_create(
        &dash_task.doc_name().unwrap(),
        serde_json::to_value(&dash_usage).unwrap(),
    )
    .await
    .unwrap();
    let dash_shown = run("task -demo#12").await.unwrap();
    assert_eq!(
        dash_shown.value["task"],
        json!({ "repo": "-demo", "issue": 12 })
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

    // Unreadable and contract-invalid task records return exit 1 with structured JSON.
    for (issue, junk) in [
        (77u64, json!("junk")),
        (78, json!({ "not": "a task" })),
        (79, json!({ "workers": "bad" })),
        (
            80,
            json!({
                "workers": {
                    "impl": {
                        "0": {
                            "bound": { "host": "host-a" },
                            "runs": { "r": [1, 2] }
                        }
                    }
                }
            }),
        ),
        (
            81,
            json!({
                "workers": {
                    "impl": {
                        "1": {
                            "bound": { "host": "host-a", "account": "a", "model": "m" },
                            "run": { "r": [1, 2] }
                        }
                    }
                }
            }),
        ),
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
        "task .bad#1",
        "task bad/repo#1",
        "task --unknown",
        "task demo#1#2",
    ] {
        let err = run(bad).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 2, "{bad}: {err:#}");
    }
}

#[tokio::test]
async fn usage_cli_json_flag_and_structured_errors_through_kit() {
    let clock = Arc::new(ScriptedClock::new(parse_stamp("20261218T170000Z").unwrap()));
    let bus = MemoryHub::new(clock);
    let hub: Arc<dyn Hub> = Arc::new(bus.connect("usage"));

    // Filtered show with --all and --json through kit::command::run.
    let mut claude_stale = reading("host-2", "claude-json", "20261218T100000Z");
    claude_stale.runtime = Runtime::Claude;
    let claude_rec = record_from(&claude_stale, 1);
    hub.doc_create(
        &claude_rec.doc_name(),
        serde_json::to_value(&claude_rec).unwrap(),
    )
    .await
    .unwrap();
    let codex_rec = record_from(&reading("host-1", "codex-json", "20261218T163000Z"), 2);
    hub.doc_create(
        &codex_rec.doc_name(),
        serde_json::to_value(&codex_rec).unwrap(),
    )
    .await
    .unwrap();

    let (code, out, err) = invoke_cli(
        hub.clone(),
        "usage show --runtime claude --host host-2 --all --json",
    )
    .await;
    assert_eq!((code, err.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let recs = parsed["records"].as_array().unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0]["account"], claude_rec.account);
    assert_eq!(recs[0]["state"], "not seen");

    // Usage error with --json exits 2 and writes no stdout.
    let (code, out, err) = invoke_cli(hub.clone(), "usage show --unknown --json").await;
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.starts_with("usage: "), "{err}");

    // Seats --json output and structured missing-seat error.
    let deputy = contract_json("usage/doc.usage.seat.v1.examples/ok/deputy.json");
    hub.doc_create("doc.usage.seat.control.deputy", deputy.clone())
        .await
        .unwrap();
    let (code, out, err) = invoke_cli(hub.clone(), "usage seats deputy --json").await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({ "seats": [deputy] })
    );

    let (code, out, err) = invoke_cli(hub.clone(), "usage seats absent --json").await;
    assert_eq!(code, 1);
    assert!(err.contains("no seat usage record for absent"), "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({ "seat": "absent", "error": "no seat usage record for absent" })
    );

    // Task --json output and structured missing/unreadable errors.
    let task = Task {
        repo: "demo".into(),
        issue: 7,
    };
    let mut usage = TaskUsage::default();
    usage
        .apply(&Change::Bound {
            role: "impl".into(),
            number: 1,
            bound: Bound {
                host: "host-a".into(),
                account: Some("claude-a".into()),
                model: Some("claude-opus-5-5".into()),
                effort: None,
            },
        })
        .unwrap();
    usage
        .apply(&Change::Run {
            seat: Seat::Worker {
                role: "impl".into(),
                repo: "demo".into(),
                issue: 7,
            },
            binding: 1,
            event: "r-json".into(),
            tokens: Tokens(Some(500), Some(100)),
        })
        .unwrap();
    hub.doc_create(
        &task.doc_name().unwrap(),
        serde_json::to_value(&usage).unwrap(),
    )
    .await
    .unwrap();

    let (code, out, err) = invoke_cli(hub.clone(), "usage task demo#7 --json").await;
    assert_eq!((code, err.as_str()), (0, ""));
    let task_json: Value = serde_json::from_str(&out).unwrap();
    assert!(schema::accepts("evt.usage.cost.v1", &task_json));
    assert_eq!(
        task_json["cost"],
        json!({ "input_tokens": 500, "output_tokens": 100 })
    );

    let (code, out, err) = invoke_cli(hub.clone(), "usage task demo#404 --json").await;
    assert_eq!(code, 1);
    assert!(err.contains("no usage record for task demo#404"), "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "task": { "repo": "demo", "issue": 404 },
            "error": "no usage record for task demo#404"
        })
    );

    hub.doc_create("doc.usage.task.demo.405", json!("junk"))
        .await
        .unwrap();
    let (code, out, err) = invoke_cli(hub, "usage task demo#405 --json").await;
    assert_eq!(code, 1);
    assert!(err.contains("cannot be read"), "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "task": { "repo": "demo", "issue": 405 },
            "unreadable": ["doc.usage.task.demo.405"],
            "error": "doc.usage.task.demo.405 cannot be read"
        })
    );
}

#[tokio::test]
async fn usage_pr_reads_valid_missing_unreadable_and_rejects_bad_args() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let run = async |line: &str| command::run(&hub, &words(line)).await;

    // Missing PR cost record returns exit 1 with structured JSON.
    let missing = run("pr demo#12").await.unwrap_err();
    assert_eq!(exit_code_for(&missing), 1);
    let why = missing.to_string();
    assert!(
        why.contains("no cost record for pull request demo#12"),
        "{why}"
    );
    assert_eq!(
        missing.downcast_ref::<WithValue>().unwrap().value,
        json!({ "repo": "demo", "pr": 12 })
    );

    // Valid contract example at canonical cost_doc_name key.
    let in_review = contract_json("usage/doc.usage.cost.v1.examples/ok/in-review.json");
    let key = cost::cost_doc_name("hgl-ai", 2410).unwrap();
    assert_eq!(key, "doc.usage.cost.hgl-ai.2410");
    hub.doc_create(&key, in_review.clone()).await.unwrap();

    let shown = run("usage pr hgl-ai#2410").await.unwrap();
    assert_eq!(shown.value, in_review);
    assert!(schema::accepts("doc.usage.cost.v1", &shown.value));
    assert!(shown.text.contains("PR:            hgl-ai#2410"));
    assert!(shown.text.contains("Task:          hgl-ai#2385"));
    assert!(shown.text.contains("Status:        not landed"));
    assert!(shown.text.contains("Review rounds: 1"));
    assert!(shown.text.contains("Escaped:       0"));
    assert!(shown.text.contains("Turns:         2"));
    assert!(shown.text.contains("1800000 in, 95000 out (1 unknown)"));
    assert!(shown.text.contains("implementor"));
    assert!(shown.text.contains("model-a"));
    assert!(shown.text.contains("reviewer"));
    assert!(shown.text.contains("UNKNOWN"));

    // Dotted and leading-hyphen repo names resolve via key_token; landed status + escaped shown.
    let landed_doc = json!({
        "repo": "my.repo",
        "pr": 42,
        "task": { "repo": "my.repo", "issue": 10 },
        "turns": [
            {
                "id": "20261218T163400Z-impl-1-1",
                "seat": "impl-1",
                "role": "implementor",
                "model": "claude-opus-5-5",
                "outcome": "clean",
                "input_tokens": 100_000,
                "output_tokens": 5_000
            },
            {
                "id": "20261218T170000Z-impl-1-2",
                "seat": "impl-1",
                "role": "implementor",
                "model": "claude-opus-5-5",
                "outcome": "clean",
                "input_tokens": 25_000,
                "output_tokens": 1_500
            },
            {
                "id": "20261218T180000Z-rev-1-1",
                "seat": "rev-1",
                "role": "reviewer",
                "model": "gpt-6.2-sol",
                "outcome": "clean",
                "input_tokens": 40_000,
                "output_tokens": 2_000
            }
        ],
        "review_rounds": 2,
        "escaped": 1,
        "landed": {
            "merge_commit": "0123456789abcdef0123456789abcdef01234567",
            "at": "20261224T120000Z"
        },
        "folded": { "place": 90_000, "id": "evt-pr-42" }
    });
    let dot_key = cost::cost_doc_name("my.repo", 42).unwrap();
    assert_eq!(dot_key, "doc.usage.cost.my_2erepo.42");
    hub.doc_create(&dot_key, landed_doc.clone()).await.unwrap();

    let dot_shown = run("pr my.repo#42").await.unwrap();
    assert_eq!(dot_shown.value, landed_doc);
    assert!(
        dot_shown
            .text
            .contains("landed (20261224T120000Z, 0123456789abcdef")
    );
    assert!(dot_shown.text.contains("Review rounds: 2"));
    assert!(dot_shown.text.contains("Escaped:       1"));
    assert!(dot_shown.text.contains("165000 in, 8500 out"));
    assert!(dot_shown.text.contains("125000"));
    assert!(dot_shown.text.contains("gpt-6.2-sol"));
    assert!(!dot_shown.text.contains("UNKNOWN"));

    let dash_doc = json!({
        "repo": "-demo",
        "pr": 5,
        "turns": [],
        "folded": { "place": 91_000, "id": "evt-dash-5" }
    });
    let dash_key = cost::cost_doc_name("-demo", 5).unwrap();
    hub.doc_create(&dash_key, dash_doc.clone()).await.unwrap();
    let dash_shown = run("pr -demo#5").await.unwrap();
    assert_eq!(dash_shown.value, dash_doc);
    assert!(dash_shown.text.contains("Turns:         0"));
    assert!(dash_shown.text.contains("Tokens:        0 in, 0 out"));

    // Unreadable, schema-invalid, miskeyed, and token-overflowing records return exit 1.
    hub.doc_create("doc.usage.cost.demo.70", json!("junk"))
        .await
        .unwrap();
    let mut miskeyed = in_review.clone();
    miskeyed["repo"] = json!("other");
    hub.doc_create("doc.usage.cost.demo.71", miskeyed)
        .await
        .unwrap();
    let overflow = json!({
        "repo": "demo",
        "pr": 72,
        "turns": [
            {
                "id": "20261218T163400Z-impl-1-1",
                "seat": "impl-1",
                "outcome": "clean",
                "input_tokens": u64::MAX,
                "output_tokens": 0
            },
            {
                "id": "20261218T170000Z-impl-1-2",
                "seat": "impl-1",
                "outcome": "clean",
                "input_tokens": 1,
                "output_tokens": 0
            }
        ],
        "folded": { "place": 92_000, "id": "evt-overflow" }
    });
    hub.doc_create("doc.usage.cost.demo.72", overflow)
        .await
        .unwrap();

    for pr_num in [70u64, 71, 72] {
        let cmd = format!("pr demo#{pr_num}");
        let err = run(&cmd).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 1, "{pr_num}: {err:#}");
        assert!(err.to_string().contains("cannot be read"), "{err:#}");
        assert_eq!(
            err.downcast_ref::<WithValue>().unwrap().value["unreadable"],
            json!([format!("demo.{pr_num}")])
        );
    }

    // Malformed targets are rejected with Usage (exit 2) before connecting to any hub.
    for bad in [
        "pr",
        "pr demo#1 extra",
        "pr demo",
        "pr #1",
        "pr demo#0",
        "pr demo#01",
        "pr demo#abc",
        "pr demo#-1",
        "pr demo#+1",
        "pr .bad#1",
        "pr bad/repo#1",
        "pr --unknown",
        "pr demo#1#2",
    ] {
        let parse_err = command::parse(&words(bad)).unwrap_err();
        assert_eq!(exit_code_for(&parse_err), 2, "parse {bad}: {parse_err:#}");
        let run_err = run(bad).await.unwrap_err();
        assert_eq!(exit_code_for(&run_err), 2, "run {bad}: {run_err:#}");
    }
}

#[tokio::test]
async fn usage_costs_lists_filters_limits_and_skips_unreadable() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let run = async |line: &str| command::run(&hub, &words(line)).await;

    // Empty hub (unfiltered and filtered).
    let none = run("costs").await.unwrap();
    assert_eq!(none.text, "no cost records\n");
    assert_eq!(none.value, json!({ "costs": [] }));

    let none_repo = run("costs --repo demo").await.unwrap();
    assert_eq!(none_repo.text, "no matching cost records\n");
    assert_eq!(none_repo.value, json!({ "costs": [] }));

    // Private doc.usage.cost-* documents must never appear in `usage costs`.
    hub.doc_create("doc.usage.cost-pr.demo.1", json!({"private": true}))
        .await
        .unwrap();
    hub.doc_create("doc.usage.cost-task.demo.1", json!({"private": true}))
        .await
        .unwrap();
    hub.doc_create("doc.usage.cost-history", json!({"done": true}))
        .await
        .unwrap();
    assert_eq!(run("costs").await.unwrap().value, json!({ "costs": [] }));

    let make_doc = |repo: &str, pr: u64, place: u64, landed: Option<&str>, unknown: bool| {
        let mut doc = json!({
            "repo": repo,
            "pr": pr,
            "turns": [{
                "id": "20261218T163400Z-impl-1-1",
                "seat": "impl-1",
                "role": "implementor",
                "outcome": "clean",
                "input_tokens": if unknown { Value::Null } else { json!(10_000 * pr) },
                "output_tokens": if unknown { Value::Null } else { json!(500 * pr) }
            }],
            "review_rounds": 1,
            "folded": { "place": place, "id": format!("evt-{pr}") }
        });
        if let Some(at) = landed {
            doc["landed"] = json!({
                "merge_commit": "0123456789abcdef0123456789abcdef01234567",
                "at": at
            });
        }
        doc
    };

    let d1 = make_doc("demo", 2, 100, Some("20261224T100000Z"), false);
    let d2 = make_doc("demo", 10, 300, None, false);
    let d3 = make_doc("my.repo", 7, 200, Some("20261224T110000Z"), true);
    let d4 = make_doc("alpha", 3, 200, None, false);
    for (repo, pr, doc) in [
        ("demo", 2u64, &d1),
        ("demo", 10, &d2),
        ("my.repo", 7, &d3),
        ("alpha", 3, &d4),
    ] {
        let key = cost::cost_doc_name(repo, pr).unwrap();
        hub.doc_create(&key, doc.clone()).await.unwrap();
    }

    let ids = |val: &Value| -> Vec<String> {
        val["costs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| format!("{}#{}", c["repo"].as_str().unwrap(), c["pr"]))
            .collect()
    };

    // Ordered by folded.place descending, tie-breaking by repo ascending, pr descending.
    let all = run("usage costs").await.unwrap();
    assert_eq!(
        ids(&all.value),
        ["demo#10", "alpha#3", "my.repo#7", "demo#2"]
    );
    assert!(all.text.contains("PR "));
    assert!(all.text.contains("UNKNOWN"));
    assert!(all.text.contains("demo#10"));
    assert!(all.text.contains("not landed"));
    assert!(all.text.contains("my.repo#7"));
    assert!(all.text.contains("20261224T110000Z"));

    // --limit caps results after recency sorting.
    let top2 = run("costs --limit 2").await.unwrap();
    assert_eq!(ids(&top2.value), ["demo#10", "alpha#3"]);
    assert!(!top2.text.contains("UNKNOWN"));

    let top1 = run("costs --limit=1").await.unwrap();
    assert_eq!(ids(&top1.value), ["demo#10"]);

    // --repo filters by canonical key_token prefix (including dotted repo names).
    let only_dot = run("costs --repo my.repo").await.unwrap();
    assert_eq!(ids(&only_dot.value), ["my.repo#7"]);
    assert!(only_dot.text.contains("UNKNOWN"));

    // Combined --repo and --limit in either order.
    let combined_a = run("costs --repo demo --limit 1").await.unwrap();
    let combined_b = run("costs --limit=1 --repo=demo").await.unwrap();
    assert_eq!(ids(&combined_a.value), ["demo#10"]);
    assert_eq!(combined_a.value, combined_b.value);

    // Unreadable and miskeyed entries are skipped with a warning line and scoped by --repo.
    hub.doc_create("doc.usage.cost.demo.99", json!("junk"))
        .await
        .unwrap();
    let mut wrong_pr = d1.clone();
    wrong_pr["pr"] = json!(999);
    hub.doc_create("doc.usage.cost.my_2erepo.98", wrong_pr)
        .await
        .unwrap();

    let with_bad = run("costs").await.unwrap();
    assert_eq!(with_bad.value["costs"].as_array().unwrap().len(), 4);
    assert_eq!(
        with_bad.value["unreadable"],
        json!(["demo.99", "my_2erepo.98"])
    );
    let bad_text = &with_bad.text;
    assert!(
        bad_text.contains("demo.99: its record cannot be read\n"),
        "{bad_text}"
    );
    assert!(
        bad_text.contains("my_2erepo.98: its record cannot be read\n"),
        "{bad_text}"
    );

    let scoped_bad = run("costs --repo demo").await.unwrap();
    assert_eq!(ids(&scoped_bad.value), ["demo#10", "demo#2"]);
    assert_eq!(scoped_bad.value["unreadable"], json!(["demo.99"]));
    assert!(!scoped_bad.text.contains("my_2erepo.98"));

    // Invalid flags and values are rejected with Usage (exit 2) before connecting.
    for bad in [
        "costs extra",
        "costs --unknown",
        "costs --repo",
        "costs --repo=",
        "costs --repo .bad",
        "costs --repo bad/repo",
        "costs --repo a --repo b",
        "costs --limit",
        "costs --limit=",
        "costs --limit 0",
        "costs --limit=0",
        "costs --limit -1",
        "costs --limit +1",
        "costs --limit abc",
        "costs --limit 1.5",
        "costs --limit 99999999999999999999999999999",
        "costs --limit 1 --limit 2",
    ] {
        let parse_err = command::parse(&words(bad)).unwrap_err();
        assert_eq!(exit_code_for(&parse_err), 2, "parse {bad}: {parse_err:#}");
        let run_err = run(bad).await.unwrap_err();
        assert_eq!(exit_code_for(&run_err), 2, "run {bad}: {run_err:#}");
    }
}

#[tokio::test]
async fn usage_pr_and_costs_json_and_errors_through_kit() {
    let (bus, _) = MemoryHub::scripted();
    let hub: Arc<dyn Hub> = Arc::new(bus.connect("usage"));

    let in_review = contract_json("usage/doc.usage.cost.v1.examples/ok/in-review.json");
    let key = cost::cost_doc_name("hgl-ai", 2410).unwrap();
    hub.doc_create(&key, in_review.clone()).await.unwrap();
    hub.doc_create("doc.usage.cost.hgl-ai.9999", json!("junk"))
        .await
        .unwrap();

    // `usage pr --json` returns the raw doc.usage.cost.v1 document.
    let (code, out, err) = invoke_cli(hub.clone(), "usage pr hgl-ai#2410 --json").await;
    assert_eq!((code, err.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed, in_review);

    // `usage pr` missing returns exit 1 with structured error JSON.
    let (code, out, err) = invoke_cli(hub.clone(), "usage pr demo#404 --json").await;
    assert_eq!(code, 1);
    assert!(
        err.contains("no cost record for pull request demo#404"),
        "{err}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "repo": "demo",
            "pr": 404,
            "error": "no cost record for pull request demo#404"
        })
    );

    // `usage pr` unreadable returns exit 1 with unreadable key in JSON.
    let (code, out, err) = invoke_cli(hub.clone(), "usage pr hgl-ai#9999 --json").await;
    assert_eq!(code, 1);
    assert!(err.contains("cannot be read"), "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "repo": "hgl-ai",
            "pr": 9999,
            "unreadable": ["hgl-ai.9999"],
            "error": "doc.usage.cost.hgl-ai.9999 cannot be read"
        })
    );

    // `usage pr` malformed exits 2 with empty stdout.
    let (code, out, err) = invoke_cli(hub.clone(), "usage pr bad --json").await;
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.starts_with("usage: "), "{err}");

    // `usage costs --repo --limit --json` returns structured JSON with costs and unreadable.
    let cmd = "usage costs --repo hgl-ai --limit 1 --json";
    let (code, out, err) = invoke_cli(hub.clone(), cmd).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "costs": [in_review],
            "unreadable": ["hgl-ai.9999"]
        })
    );

    // `usage costs` invalid --limit exits 2 with empty stdout.
    let (code, out, err) = invoke_cli(hub, "usage costs --limit 0 --json").await;
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.starts_with("usage: "), "{err}");
}

fn run_usage_health(host_file: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let host_str = host_file.to_str().unwrap().to_owned();
    let mut argv = vec!["--host-file".to_owned(), host_str];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = kit_cmd::run(
        &program::Usage,
        &argv,
        &mut stdin.as_bytes(),
        &mut out,
        &mut err,
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn usage_health_reports_healthy_config_plain_and_json() {
    let dir = OwnedDir::new("usage-health-ok").unwrap();
    let cred = dir.path().join("usage.nk");
    fs::write(&cred, "SUAA-placeholder").unwrap();
    let host = dir.path().join("host.toml");
    fs::write(
        &host,
        format!(
            "[usage]\nseat_days = 92\n[usage.hub]\nurl = \"nats://127.0.0.1:1\"\n\
             credential = {cred:?}\n"
        ),
    )
    .unwrap();

    let (code_a, out_a, err_a) = run_usage_health(&host, &["health"], "");
    let (code_b, out_b, err_b) = run_usage_health(&host, &["usage", "health"], "");
    assert_eq!((code_a, err_a.as_str()), (0, ""), "{out_a}");
    assert_eq!((code_b, err_b.as_str()), (0, ""), "{out_b}");
    assert_eq!(out_a, out_b);
    let lines: Vec<&str> = out_a.lines().collect();
    assert_eq!(lines.len(), 4, "{out_a}");
    assert_eq!(lines[0], format!("usage {}", env!("CARGO_PKG_VERSION")));
    assert_eq!(lines[1], "ok   settings: seat_days = 92");
    assert_eq!(lines[2], "ok   credential: readable");
    assert!(lines[3].starts_with("ok   schemas: "), "{out_a}");
    assert!(!out_a.contains("SUAA-placeholder"));

    fn check_name(c: &Value) -> &str {
        c["name"].as_str().unwrap()
    }

    let mut json_outputs = Vec::new();
    for args in [
        &["health", "--json"][..],
        &["usage", "health", "--json"][..],
    ] {
        let (code, out, err) = run_usage_health(&host, args, "");
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}: {out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["unit"], "usage");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        let checks = v["checks"].as_array().unwrap();
        let names: Vec<&str> = checks.iter().map(check_name).collect();
        assert_eq!(names, ["settings", "credential", "schemas"]);
        assert!(checks.iter().all(|c| c["level"] == "ok"), "{v}");
        json_outputs.push(v);
    }
    assert_eq!(json_outputs[0], json_outputs[1]);

    // Default seat_days and boundary values 1 and 366 all pass.
    let cases = [
        ("", 92usize),
        ("seat_days = 1\n", 1),
        ("seat_days = 366\n", 366),
    ];
    for (setting, expected) in cases {
        fs::write(
            &host,
            format!(
                "[usage]\n{setting}[usage.hub]\nurl = \"nats://127.0.0.1:1\"\n\
                 credential = {cred:?}\n"
            ),
        )
        .unwrap();
        let (code, out, err) = run_usage_health(&host, &["usage", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{expected}: {out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][0]["level"], "ok");
        assert_eq!(v["checks"][0]["detail"], format!("seat_days = {expected}"));
    }
}

#[test]
fn usage_health_detects_bad_settings_seat_days_credential_and_usage_errors() {
    let dir = OwnedDir::new("usage-health-bad").unwrap();
    let cred = dir.path().join("usage.nk");
    fs::write(&cred, "SUAA-placeholder").unwrap();
    let host = dir.path().join("host.toml");

    // Out-of-range seat_days (0 and 367) fail settings while still reporting credential & schemas.
    for bad_days in [0usize, 367] {
        fs::write(
            &host,
            format!(
                "[usage]\nseat_days = {bad_days}\n[usage.hub]\nurl = \"nats://127.0.0.1:1\"\n\
                 credential = {cred:?}\n"
            ),
        )
        .unwrap();
        for args in [
            &["health", "--json"][..],
            &["usage", "health", "--json"][..],
        ] {
            let (code, out, err) = run_usage_health(&host, args, "");
            assert_eq!(code, EXIT_FAIL, "{bad_days} {args:?}: {out}");
            assert!(err.contains("a check failed"), "{err}");
            let v: Value = serde_json::from_str(&out).unwrap();
            let checks = v["checks"].as_array().unwrap();
            assert_eq!(checks.len(), 3, "{v}");
            assert_eq!(checks[0]["name"], "settings");
            assert_eq!(checks[0]["level"], "fail");
            assert!(checks[0]["detail"].as_str().unwrap().contains("1..=366"));
            assert_eq!(checks[1]["name"], "credential");
            assert_eq!(checks[1]["level"], "ok");
            assert_eq!(checks[2]["name"], "schemas");
            assert_eq!(checks[2]["level"], "ok");
        }
        let (code, out, err) = run_usage_health(&host, &["usage", "health"], "");
        assert_eq!(code, EXIT_FAIL);
        assert!(out.contains("FAIL settings:"), "{out}");
        assert!(out.contains("ok   credential: readable"), "{out}");
        assert!(out.contains("ok   schemas:"), "{out}");
        assert!(err.contains("a check failed"), "{err}");
    }

    // Missing credential fails credential while settings and schemas pass.
    let missing_cred = dir.path().join("missing.nk");
    fs::write(
        &host,
        format!(
            "[usage]\nseat_days = 30\n[usage.hub]\nurl = \"nats://127.0.0.1:1\"\n\
             credential = {missing_cred:?}\n"
        ),
    )
    .unwrap();
    for args in [
        &["health", "--json"][..],
        &["usage", "health", "--json"][..],
    ] {
        let (code, out, _) = run_usage_health(&host, args, "");
        assert_eq!(code, EXIT_FAIL, "{args:?}: {out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let checks = v["checks"].as_array().unwrap();
        assert_eq!(checks[0]["name"], "settings");
        assert_eq!(checks[0]["level"], "ok");
        assert_eq!(checks[1]["name"], "credential");
        assert_eq!(checks[1]["level"], "fail");
        assert!(checks[1]["fix"].as_str().is_some());
        assert_eq!(checks[2]["name"], "schemas");
        assert_eq!(checks[2]["level"], "ok");
    }

    // Directory as credential fails credential cleanly.
    let cred_dir = dir.path().join("cred-dir");
    fs::create_dir(&cred_dir).unwrap();
    let dir_cfg = format!("[usage.hub]\nurl = \"nats://127.0.0.1:1\"\ncredential = {cred_dir:?}\n");
    fs::write(&host, dir_cfg).unwrap();
    let (code, out, _) = run_usage_health(&host, &["usage", "health", "--json"], "");
    assert_eq!(code, EXIT_FAIL);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["checks"][1]["name"], "credential");
    assert_eq!(v["checks"][1]["level"], "fail");
    assert!(
        v["checks"][1]["detail"]
            .as_str()
            .unwrap()
            .contains("not a regular file")
    );

    // On Linux, a regular file that opens cleanly but fails on read must fail credential.
    #[cfg(target_os = "linux")]
    {
        let proc_mem = Path::new("/proc/self/mem");
        if std::fs::File::open(proc_mem).is_ok() {
            let mem_cfg = format!(
                "[usage.hub]\nurl = \"nats://127.0.0.1:1\"\ncredential = {proc_mem:?}\n"
            );
            fs::write(&host, mem_cfg).unwrap();
            let (code, out, _) = run_usage_health(&host, &["usage", "health", "--json"], "");
            assert_eq!(code, EXIT_FAIL);
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["checks"][1]["name"], "credential");
            assert_eq!(v["checks"][1]["level"], "fail");
        }
    }

    // Missing host file and missing [usage.hub] fail settings while still reporting schemas.
    let missing_host = dir.path().join("absent.toml");
    let (code, out, _) = run_usage_health(&missing_host, &["usage", "health", "--json"], "");
    assert_eq!(code, EXIT_FAIL);
    let v: Value = serde_json::from_str(&out).unwrap();
    let checks = v["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2, "{v}");
    assert_eq!(checks[0]["name"], "settings");
    assert_eq!(checks[0]["level"], "fail");
    assert_eq!(checks[1]["name"], "schemas");
    assert_eq!(checks[1]["level"], "ok");

    fs::write(&host, "[usage]\nseat_days = 10\n").unwrap();
    let (code, out, _) = run_usage_health(&host, &["usage", "health", "--json"], "");
    assert_eq!(code, EXIT_FAIL);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["checks"][0]["name"], "settings");
    assert_eq!(v["checks"][0]["level"], "fail");
    assert_eq!(v["checks"][1]["name"], "schemas");
    assert_eq!(v["checks"][1]["level"], "ok");

    // Extra positional argument and --request return EXIT_USAGE (2) without reading payload.
    let (code, out, err) = run_usage_health(&host, &["usage", "health", "unexpected"], "");
    assert_eq!((code, out.as_str()), (EXIT_USAGE, ""));
    assert!(err.contains("usage: hgl-ai usage health [--json]"), "{err}");

    let (code, out, err) = run_usage_health(&host, &["usage", "health", "--request", "-"], "{}");
    assert_eq!((code, out.as_str()), (EXIT_USAGE, ""));
    assert!(err.contains("usage: hgl-ai usage health [--json]"), "{err}");

    let h = host.to_str().unwrap();
    for raw in [
        &["--host-file", h, "health", "unexpected"][..],
        &["--host-file", h, "health", "--request", "-"][..],
        &["--host-file", h, "usage", "health", "unexpected"][..],
        &["--host-file", h, "usage", "health", "--request", "-"][..],
    ] {
        let raw_args: Vec<String> = raw.iter().map(|s| (*s).to_owned()).collect();
        let mut bad_json = b"{not valid json".as_slice();
        let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
        let code = program::run_args(
            &raw_args,
            kit_cmd::parse,
            &mut bad_json,
            &mut out_buf,
            &mut err_buf,
        );
        assert_eq!(code, EXIT_USAGE, "{raw:?}");
        assert!(out_buf.is_empty(), "{raw:?}");
        let err = String::from_utf8(err_buf).unwrap();
        assert!(
            err.contains("usage: hgl-ai usage health [--json]"),
            "{raw:?}: {err}"
        );
    }
}
