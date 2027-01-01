//! The change log (`rules log`): its lines, its filters and its JSON.
use super::*;
use hgl_ai_kit::command::{self as cli, Command, Done, EXIT_OK, Usage};

async fn log(ctx: &Ctx, args: &[&str]) -> anyhow::Result<Done> {
    let args: Vec<_> = ["rules", "log"]
        .iter()
        .chain(args)
        .map(|a| (*a).to_owned())
        .collect();
    command::run(ctx.hub.as_ref(), &args, None).await
}

async fn change(ctx: &Ctx, id: &str, key: &str, value: Value) -> u64 {
    ok(ctx, &set(id, key, value)).await["revision"]
        .as_u64()
        .unwrap()
}

async fn put(ctx: &Ctx, id: &str, key: &str, value: Value, by: &str) -> u64 {
    let req = message(
        "operator",
        id,
        json!({"key": key, "value": value, "by": by, "reason": "adjust"}),
    );
    ok(ctx, &req).await["revision"].as_u64().unwrap()
}

fn revisions(done: &Done) -> Vec<u64> {
    let events = done.value.as_array().unwrap();
    events
        .iter()
        .map(|e| e["revision"].as_u64().unwrap())
        .collect()
}

/// Four changes: a number, the whole `ways`, one way, a number again.
async fn four() -> (Ctx, [u64; 4]) {
    let (_, ctx) = fixture();
    let way = json!({"text": "Short.", "roles": ["all"]});
    let other = json!({"text": "Other.", "roles": ["all"]});
    let revs = [
        change(&ctx, "one", "tasks_in_hand", json!(1)).await,
        change(&ctx, "two", "ways", json!({"short": way})).await,
        change(&ctx, "three", "ways.other", other).await,
        change(&ctx, "four", "tasks_in_hand", json!(4)).await,
    ];
    (ctx, revs)
}

#[tokio::test]
async fn each_change_is_one_line_and_the_value_keeps_every_event() {
    let (ctx, revs) = four().await;
    let done = log(&ctx, &[]).await.unwrap();
    let stored = store::log(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(done.value, json!(stored));
    assert_eq!(revisions(&done), revs);
    let keys = ["tasks_in_hand", "ways", "ways.other", "tasks_in_hand"];
    let want: Vec<_> = stored
        .iter()
        .zip(revs)
        .zip(keys)
        .map(|((event, rev), key)| {
            let stamp = event["stamp"].as_str().unwrap();
            format!("r{rev} {stamp} by op [{key}]: adjust")
        })
        .collect();
    assert_eq!(done.text, want.join("\n"));
}

#[tokio::test]
async fn filters_select_by_key_revision_and_count() {
    let (ctx, [a, b, c, d]) = four().await;
    let (from, to) = (b.to_string(), c.to_string());
    let cases: [(&[&str], &[u64]); 12] = [
        (&["--limit", "1"], &[d]),
        (&["--limit", "2"], &[c, d]),
        (&["--limit", "9"], &[a, b, c, d]),
        (&["--key", "tasks_in_hand"], &[a, d]),
        // A section takes in its keys, a key does not take in its section.
        (&["--key", "ways"], &[b, c]),
        (&["--key", "ways.other"], &[c]),
        (&["--from", &from], &[b, c, d]),
        (&["--to", &to], &[a, b, c]),
        (&["--from", &from, "--to", &to], &[b, c]),
        (&["--from", &from, "--to", &from], &[b]),
        // The limit counts what the other filters leave.
        (&["--key", "tasks_in_hand", "--limit", "1"], &[d]),
        (
            &["--key", "tasks_in_hand", "--to", &to, "--limit", "1"],
            &[a],
        ),
    ];
    for (args, want) in cases {
        let done = log(&ctx, args).await.unwrap();
        assert_eq!(revisions(&done), want, "{args:?}");
        assert_eq!(done.text.lines().count(), want.len(), "{args:?}");
    }
}

#[tokio::test]
async fn no_change_to_show_is_said_in_words() {
    let (_, empty) = fixture();
    let unfiltered: [&[&str]; 2] = [&[], &["--limit", "3"]];
    for args in unfiltered {
        let done = log(&empty, args).await.unwrap();
        assert_eq!(done.text, "no rules changes", "{args:?}");
        assert_eq!(done.value, json!([]), "{args:?}");
    }
    let (ctx, revs) = four().await;
    let after = (revs[3] + 1).to_string();
    // A part of a name is no match.
    for args in [["--key", "way"], ["--key", "repos"], ["--from", &after]] {
        let done = log(&ctx, &args).await.unwrap();
        assert_eq!(done.text, "no matching rules changes", "{args:?}");
        assert_eq!(done.value, json!([]), "{args:?}");
    }
}

#[tokio::test]
async fn filters_by_actor_and_combines_with_key_limit_and_bounds() {
    let (_, empty) = fixture();
    let done = log(&empty, &["--by", "owner"]).await.unwrap();
    assert_eq!(done.text, "no matching rules changes");
    assert_eq!(done.value, json!([]));

    let (_, ctx) = fixture();
    let way = json!({"text": "Short.", "roles": ["all"]});
    let ways = json!({"short": way});
    let other = json!({"text": "Other.", "roles": ["all"]});
    let a = put(&ctx, "1", "tasks_in_hand", json!(1), "owner").await;
    let b = put(&ctx, "2", "ways", ways, "operator").await;
    let c = put(&ctx, "3", "ways.other", other, "owner").await;
    let d = put(&ctx, "4", "tasks_in_hand", json!(4), "deputy").await;
    // An older archived event without a `by` field.
    let missing = d + 1;
    let legacy = json!({
        "document": {},
        "event": {
            "revision": missing,
            "keys": ["tasks_in_hand"],
            "stamp": "20261218T160100Z",
            "reason": "legacy"
        }
    });
    let key = runbook::revision_key(missing);
    ctx.hub.doc_create(&key, legacy).await.unwrap();

    let all = log(&ctx, &[]).await.unwrap();
    assert_eq!(revisions(&all), [a, b, c, d, missing]);

    let from_b = b.to_string();
    let cases: [(&[&str], &[u64]); 9] = [
        (&["--by", "owner"], &[a, c]),
        (&["--by", "operator"], &[b]),
        (&["--by", "deputy"], &[d]),
        (&["--by", "owner", "--key", "ways"], &[c]),
        (&["--by", "owner", "--key", "tasks_in_hand"], &[a]),
        (&["--by", "owner", "--limit", "1"], &[c]),
        (&["--by", "owner", "--limit", "2"], &[a, c]),
        (&["--by", "owner", "--from", &from_b], &[c]),
        (&["--by", "owner", "--to", &from_b], &[a]),
    ];
    for (args, want) in cases {
        let done = log(&ctx, args).await.unwrap();
        assert_eq!(revisions(&done), want, "{args:?}");
        assert_eq!(done.text.lines().count(), want.len(), "{args:?}");
    }

    // Non-matching actors, prefix-only names, missing-`by` placeholder, and disjoint filters.
    let no_matches: [&[&str]; 4] = [
        &["--by", "nobody"],
        &["--by", "op"],
        &["--by", "-"],
        &["--by", "deputy", "--key", "ways"],
    ];
    for args in no_matches {
        let done = log(&ctx, args).await.unwrap();
        assert_eq!(done.text, "no matching rules changes", "{args:?}");
        assert_eq!(done.value, json!([]), "{args:?}");
    }
}

#[tokio::test]
async fn invalid_flags_are_a_usage_error() {
    let (_, ctx) = fixture();
    let cases: [&[&str]; 8] = [
        &["--limit", "0"],
        &["--limit", "-1"],
        &["--limit", "many"],
        &["--key", ""],
        &["--by", ""],
        &["--from", "x"],
        &["--from", "3", "--to", "2"],
        &["--since", "2"],
    ];
    for args in cases {
        let refused = log(&ctx, args).await.unwrap_err();
        assert!(refused.is::<Usage>(), "{args:?}: {refused:#}");
    }
}

#[test]
fn a_line_is_redacted_escaped_and_bounded() {
    let home = ["/", "home", "/alice/notes"].concat();
    let sections: Vec<_> = (0..10).map(|n| format!("s{n}")).collect();
    let events = [
        json!({"revision":7,"stamp":"20261218T160000Z","by":"token=bysecret",
            "keys":["ways.token=keysecret"],
            "reason":format!("see {home}\npassword=whysecret \x1b[2J")}),
        // An older event can lack its author.
        json!({"revision":9,"stamp":"20261218T160100Z","keys":sections,
            "reason":"é".repeat(200)}),
    ];
    let text = view::log_lines(&events, false, &Value::Null);
    for leak in ["alice", "bysecret", "keysecret", "whysecret", "\x1b"] {
        assert!(!text.contains(leak), "leaked {leak:?}: {text}");
    }
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].starts_with("r7 20261218T160000Z by [redacted] [ways.[redacted]]: see "),
        "{text}"
    );
    let head = "r9 20261218T160100Z by - [s0, s1, s2, s3, s4, s5, s6, s7, +2 more]: é";
    assert!(lines[1].starts_with(head), "{text}");
    assert!(lines[1].ends_with('…'), "{text}");
}

#[test]
fn the_json_flag_prints_the_selected_events() {
    struct RulesCmd(Ctx);
    impl Command for RulesCmd {
        fn unit(&self) -> &str {
            "rules"
        }
        fn version(&self) -> &str {
            "0.1.0"
        }
        fn run(&self, ctx: &cli::Ctx) -> anyhow::Result<Done> {
            let hub = self.0.hub.as_ref();
            runtime().block_on(command::run(hub, &ctx.args, ctx.request.as_ref()))
        }
    }
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    let (ctx, stored) = runtime().block_on(async {
        let (ctx, _) = four().await;
        let stored = store::log(ctx.hub.as_ref()).await.unwrap();
        (ctx, stored)
    });
    let cmd = RulesCmd(ctx);
    let cases: [(&[&str], Value); 5] = [
        (&["rules", "log", "--json"], json!(stored)),
        (
            &["rules", "log", "--key", "ways", "--limit", "1", "--json"],
            json!([stored[2]]),
        ),
        (&["rules", "log", "--key", "repos", "--json"], json!([])),
        (
            &["rules", "log", "--by", "op", "--limit", "1", "--json"],
            json!([stored[3]]),
        ),
        (&["rules", "log", "--by", "owner", "--json"], json!([])),
    ];
    for (args, want) in cases {
        let args: Vec<_> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cli::run(&cmd, &args, &mut std::io::empty(), &mut out, &mut err);
        assert_eq!(code, EXIT_OK, "{}", String::from_utf8_lossy(&err));
        let printed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(printed, want, "{args:?}");
    }
}

#[tokio::test]
async fn the_log_uses_the_current_key_limit_for_historical_events() {
    let (_, ctx) = fixture();
    let base = change(&ctx, "base", "tasks_in_hand", json!(1)).await;
    change(&ctx, "queue", "queue_priority", json!(["demo"])).await;
    change(&ctx, "more-tasks", "tasks_in_hand", json!(2)).await;
    let revert = message(
        "operator",
        "undo",
        json!({"revert":base,"by":"op","reason":"restore"}),
    );
    let revision = ok(&ctx, &revert).await["revision"].to_string();
    let filters = ["--from", &revision, "--to", &revision];
    let original = log(&ctx, &filters).await.unwrap();
    assert!(original.text.contains("[queue_priority, tasks_in_hand]"));

    change(&ctx, "log-limit", "rules.max_log_keys", json!(1)).await;
    let limited = log(&ctx, &filters).await.unwrap();
    assert!(limited.text.contains("[queue_priority, +1 more]"));
    assert_eq!(limited.value, original.value);

    change(&ctx, "clear-limit", "rules.max_log_keys", Value::Null).await;
    assert_eq!(log(&ctx, &filters).await.unwrap().text, original.text);
}
