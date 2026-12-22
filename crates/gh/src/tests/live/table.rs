use super::*;

/// One round over three repositories, the first capped and read in full.
#[cfg(feature = "integration-tests")]
fn capped_round() -> (crate::Settings, impl crate::exec::Gh, CoordOpts) {
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    s.open_pr_caps.insert("alpha".into(), 5);
    let mut batch: serde_json::Value = serde_json::from_str(&fixture("coord-batch.json")).unwrap();
    batch["data"]["r0"]["pullRequests"]["pageInfo"] = serde_json::json!({"hasNextPage": false});
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &batch.to_string());
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    (s, gh, opts)
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn coordinator_runs_train_hook_once_and_never_under_hold() {
    use hgl_ai_proto::capacity::{KEY, Snapshot};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let (s, gh, opts) = capped_round();
    let calls = AtomicUsize::new(0);
    Box::pin(coord::run_with_hook(
        &gh,
        &s,
        Some(&b),
        &opts,
        &mut Vec::new(),
        &(),
        || async {
            calls.fetch_add(1, Ordering::SeqCst);
            let row = b.state_get(KEY).await.unwrap();
            assert!(row.is_some(), "the capacity row waits for no train");
        },
    ))
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let caps = b.state_get(KEY).await.unwrap().unwrap();
    let published: Snapshot = serde_json::from_str(&caps.value).unwrap();
    let current = Snapshot::read(&caps.value, published.observed + 22 * 60).unwrap();
    let alpha = &current.repos["alpha"];
    assert_eq!(alpha.cap, Some(5));
    assert_eq!(alpha.count, 4);
    assert!(alpha.available());

    Box::pin(coord::run_with_hook(
        &gh,
        &s,
        Some(&b),
        &opts,
        &mut Vec::new(),
        &(),
        || async {
            calls.fetch_add(1, Ordering::SeqCst);
            b.state_put(state::KEY_HOLD, "2100-01-01T00:00:00Z")
                .await
                .unwrap();
        },
    ))
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // This round's row precedes the hold its train set. None follows under it.
    let before = caps.revision;
    let caps = b.state_get(KEY).await.unwrap().unwrap();
    assert!(caps.revision > before);

    Box::pin(coord::run_with_hook(
        &gh,
        &s,
        Some(&b),
        &opts,
        &mut Vec::new(),
        &(),
        || async {
            calls.fetch_add(1, Ordering::SeqCst);
        },
    ))
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        b.state_get(KEY).await.unwrap().unwrap().revision,
        caps.revision
    );

    // The broker must also reject a write if the hold arrives after its final read.
    b.state_del(state::KEY_HOLD).await.unwrap();
    let before_commit = b.pause_write_fixture("commit:caps", 0);
    let mut out = Vec::new();
    let mut round = Box::pin(coord::run(&gh, &s, Some(&b), &opts, &mut out));
    tokio::select! {
        result = &mut round => panic!("round completed before the capacity write: {result:?}"),
        _ = before_commit.wait() => {}
    }
    b.state_put(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let (result, _) = tokio::join!(round, before_commit.wait());
    result.unwrap();
    assert_eq!(
        b.state_get(KEY).await.unwrap().unwrap().revision,
        caps.revision
    );

    b.state_del(state::KEY_HOLD).await.unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
    let before_train = std::cell::Cell::new(0);
    let result = Box::pin(coord::run_with_hook(
        &gh,
        &s,
        Some(&b),
        &opts,
        &mut Vec::new(),
        &(),
        || async {
            let row = b.state_get(KEY).await.unwrap().unwrap();
            before_train.set(row.revision);
            kv.put(state::KEY_HOLD, vec![0xff].into()).await.unwrap();
        },
    ))
    .await;
    assert!(matches!(result, Err(Error::Bus(_))));
    assert_eq!(
        b.state_get(KEY).await.unwrap().unwrap().revision,
        before_train.get()
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn invalid_train_order_does_not_stop_coordinator_table() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    s.gates.entry("alpha".into()).or_default().train = true;
    b.state_put("train.order.alpha", "invalid").await.unwrap();
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    let value = b.state_get(state::KEY_PRS).await.unwrap().unwrap().value;
    assert_eq!(Table::parse(&value).rows.len(), 6);
    assert!(!value.contains("# train\talpha"));
}

#[tokio::test]
async fn poll_counts_conflicts_across_open_pr_pages() {
    use serde_json::json;

    let Some(hub) = hub() else { return };
    let bus = self::bus(&hub).await;
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| super::git(dir.path(), args);
    let commit = |file: &str, contents: &str| {
        std::fs::write(dir.path().join(file), contents).unwrap();
        git(&["add", file]);
        git(&["commit", "-qm", "change"]);
        git(&["rev-parse", "HEAD"])
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    let base = commit("shared", "base\n");
    git(&["switch", "-qc", "car"]);
    let conflicting = commit("shared", "car\n");
    git(&["switch", "-qc", "clean", &base]);
    let clean = commit("other", "clean\n");
    git(&["switch", "-q", "main"]);
    let main = commit("shared", "main\n");

    let mut settings = settings();
    settings.repos = vec!["alpha".into()];
    settings.clone_url = dir.path().to_str().unwrap().to_owned();
    let batch = |main: &str| {
        json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1001, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"main": {"target": {"oid": main}}, "pullRequests": {
                "totalCount": 3,
                "pageInfo": {"hasNextPage": true, "endCursor": "pr-page-one"},
                "nodes": [{"number": 1, "headRefOid": clean, "baseRefName": "main"}]
            }}
        }})
        .to_string()
    };
    let more = json!([
        {"number": 1, "head":{"sha":clean}}, {"number": 2,"head":{"sha":conflicting}},
        {"number": 3,"head":{"sha":base}}
    ])
    .to_string();
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    for (main, expected) in [(&main, (1, 3)), (&base, (0, 3))] {
        let gh = FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &empty_intake(1).to_string())
            .on("pulls?state=open&per_page=100", &more)
            .on("graphql", &batch(main));
        coord::run(&gh, &settings, Some(&bus), &opts, &mut Vec::new())
            .await
            .unwrap();
        let table = bus.state_get(state::KEY_PRS).await.unwrap().unwrap();
        assert_eq!(Table::parse(&table.value).conflicts, Some(expected));
        assert!(gh.calls().iter().all(|call| !call.contains("-X POST")));
    }
    // The full coordinator observation, including a repo with no open PRs, drives the timer.
    settings.gates.entry("alpha".into()).or_default().train = true;
    let idle = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(1).to_string())
        .on("query CoordinatorScan", r#"{"data":{"rateLimit":{"cost":1,"remaining":4998},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}"#);
    coord::run(&idle, &settings, Some(&bus), &opts, &mut Vec::new())
        .await
        .unwrap();
    let timer = FakeGh::default();
    let pass = Box::pin(crate::train::step(
        &timer, &settings, &bus, "alpha", "", false, None,
    ))
    .await
    .unwrap();
    assert!(pass.lines.is_empty() && pass.front.is_none());
    assert!(
        timer.calls().is_empty(),
        "an idle timer must make zero GitHub requests"
    );
}

#[tokio::test]
async fn compare_and_set_writers() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let r1 = store::put_latest(&b, "hold", "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let r2 = store::put_latest(&b, "hold", "2100-01-01T01:00:00Z")
        .await
        .unwrap();
    assert!(r2 > r1);
    assert!(
        !store::clear_if(&b, "hold", "2100-01-01T00:00:00Z")
            .await
            .unwrap(),
        "renewed by another writer"
    );
    assert!(
        store::clear_if(&b, "hold", "2100-01-01T01:00:00Z")
            .await
            .unwrap()
    );
    assert!(b.state_get("hold").await.unwrap().is_none());
    for i in 0..5 {
        store::append_bounded(&b, "landed.log", &format!("line {i}"), 3)
            .await
            .unwrap();
    }
    assert_eq!(
        b.state_get("landed.log").await.unwrap().unwrap().value,
        "line 2\nline 3\nline 4\n"
    );
}

#[tokio::test]
async fn a_round_writes_the_table_alerts_and_hold() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    store::put_latest(&b, state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    let controller = Seat::new("controller").unwrap();
    let mut inbox = b.inbox(&controller).await.unwrap();

    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    let t = Table::parse(&b.state_get(state::KEY_PRS).await.unwrap().unwrap().value);
    assert_eq!(t.rows.len(), 6);
    assert_eq!(t.rate.as_ref().map(|r| r.remaining), Some(4945));
    assert!(b.state_get(state::KEY_HOLD).await.unwrap().is_none());
    let got = inbox.fetch(10, Duration::from_secs(5)).await.unwrap();
    let firsts: Vec<String> = got
        .iter()
        .map(|d| d.note.body.lines().next().unwrap_or("").to_string())
        .collect();
    assert_eq!(got.len(), 2, "{firsts:?}");
    assert!(
        got.iter()
            .all(|d| d.note.kind == Kind::Note && d.note.sender.as_str() == "coord")
    );
    assert!(
        firsts[0].starts_with("[coord] Alert: alpha#11"),
        "{firsts:?}"
    );
    for d in &got {
        d.ack().await.unwrap();
    }

    // The allowance runs low: the round writes `hold`; the backlog round and the next round
    // do not run.
    let low = fixture("coord-batch.json")
        .replace("\"remaining\": 4945", "\"remaining\": 1000")
        .replace("2026-01-05T12:55:49Z", "2100-01-01T00:00:00Z");
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &low);
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        b.state_get(state::KEY_HOLD).await.unwrap().unwrap().value,
        "2100-01-01T00:00:00Z"
    );
    let budget_alert = inbox.fetch(1, Duration::from_secs(2)).await.unwrap();
    assert_eq!(budget_alert.len(), 1);
    assert!(budget_alert[0].note.body.contains("1000 of 5000"));
    budget_alert[0].ack().await.unwrap();
    assert!(!gh.calls().iter().any(|c| c.contains("query Backlog")));
    assert!(
        b.state_get(state::KEY_BACKLOG).await.unwrap().is_some(),
        "from the first run"
    );
    let before_held = gh.calls().len();
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert!(
        !gh.calls()[before_held..]
            .iter()
            .any(|c| c.contains("graphql")),
        "no round under a hold"
    );
}

/// GitHub alone meters the batch and uses a separate conflict listing
/// when the GraphQL page is incomplete.
#[tokio::test]
async fn github_rate_limit_sets_hold_even_when_controller_delivery_fails() {
    use serde_json::json;
    enum Limit {
        Conflicts,
        Batch,
        Pagination,
    }
    for limit in [Limit::Conflicts, Limit::Batch, Limit::Pagination] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        b.state_put(state::KEY_PRS, &fixture("coord-prev.prs"))
            .await
            .unwrap();
        super::operator::refuse_delivery(&h);
        let reset = "2100-01-01T00:00:00Z";
        let mut prs = crate::testutil::json("coord-batch.json");
        prs["data"]["rateLimit"]["resetAt"] = json!(reset);
        if matches!(limit, Limit::Conflicts) {
            prs["data"]["r0"]["main"] = json!({"target":{"oid":HEAD}});
        } else {
            prs["data"]["rateLimit"]["remaining"] = json!(1);
        }
        if !matches!(limit, Limit::Batch) {
            prs["data"]["r0"]["pullRequests"]["pageInfo"] =
                json!({"hasNextPage":true,"endCursor":"more"});
        }
        if matches!(limit, Limit::Pagination) {
            s.gates.entry("alpha".into()).or_default().train = true;
        }
        let gh = FakeGh::default()
            .on("auth status", "")
            .on("graphql", &prs.to_string())
            .fail(
                "pulls?state=open&per_page=100",
                "gh: API rate limit exceeded (HTTP 403)",
            )
            .on(
                "rate_limit",
                r#"{"resources":{"graphql":{"reset":4102444800}}}"#,
            );
        let o = CoordOpts {
            once: true,
            dry_run: false,
            interval: coord::MIN_INTERVAL,
        };
        let mut out = Vec::new();
        let run = coord::run(&gh, &s, Some(&b), &o, &mut out);
        match limit {
            Limit::Conflicts => assert!(matches!(run.await, Err(Error::RateLimited(_)))),
            Limit::Batch => assert!(matches!(run.await, Err(Error::Bus(_)))),
            Limit::Pagination => {
                // Lose the operator CAS before delivery of the reserve alert fails.
                let key = coord::operator::KEY;
                let pause = b.pause_write_fixture(key, 0);
                let (result, ()) = tokio::join!(run, async {
                    pause.wait().await;
                    b.state_put(key, "{}").await.unwrap();
                    pause.wait().await;
                });
                assert!(matches!(
                    result,
                    Err(Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
                ));
                assert_eq!(
                    b.state_get(state::KEY_PRS).await.unwrap().unwrap().value,
                    fixture("coord-prev.prs"),
                    "the incomplete scan must not publish a partial table"
                );
            }
        }
        assert_eq!(
            b.state_get(state::KEY_HOLD).await.unwrap().unwrap().value,
            reset
        );
        assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_some());
        assert!(!gh.calls().iter().any(|c| c.contains("query Backlog")));
    }
}

/// A backlog round writes `backlog` and one `HGL_METRICS` sample per repository for the day;
/// the next round rewrites the same keys.
#[tokio::test]
async fn a_backlog_round_writes_the_queue_and_the_day() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let both = || {
        FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &empty_intake(3).to_string())
            .on("graphql", &fixture("coord-batch.json"))
    };
    coord::run(&both(), &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    let text = b
        .state_get(state::KEY_BACKLOG)
        .await
        .unwrap()
        .unwrap()
        .value;
    let got = Backlog::parse(&text);
    let want = Backlog::parse(&fixture("backlog-batch.backlog"));
    assert_eq!(got.queue, want.queue);
    assert_eq!((&got.open, &got.labels), (&want.open, &want.labels));
    let day = chrono::Utc::now().format("%Y%m%d").to_string();
    let m = b.metrics().await.unwrap();
    let keys: Vec<String> = m.iter().map(|m| m.key()).collect();
    assert_eq!(
        keys,
        ["alpha", "beta", "gamma"].map(|r| format!("{r}.{day}"))
    );
    assert_eq!((m[0].open, m[0].opened, m[0].closed), (9, 2, 1));
    assert_eq!(m[0].labels.get("good first issue"), Some(&2));
    assert_eq!(m[0].taken_at, got.read);

    // The next round rewrites the day's samples.
    let more = fixture("backlog-batch.json").replace("\"totalCount\": 9", "\"totalCount\": 10");
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &more)
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    let m = b.metrics().await.unwrap();
    assert_eq!(m.len(), 3);
    assert_eq!(m[0].open, 10);
    let text = b
        .state_get(state::KEY_BACKLOG)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(text.contains("# open alpha 10\n"), "{text}");

    // Under a hold neither round runs.
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = both();
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert!(!gh.calls().iter().any(|c| c.contains("graphql")));
}

#[tokio::test]
async fn ready_watcher_keeps_one_recovery_when_the_read_error_arrives_late() {
    use futures::FutureExt;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut idx = crate::tasks::NotesIndex::default();
    let mut written = None;
    let notes_read = tokio::sync::Notify::new();
    // Both refreshes finish while the watcher's read is still in flight.
    for _ in 0..2 {
        crate::tasks::keep(&b, &mut idx, &mut written, &notes_read)
            .await
            .unwrap();
    }
    // The watcher only registers for recovery after seeing the read error.
    assert!(notes_read.notified().now_or_never().is_some());
    assert!(notes_read.notified().now_or_never().is_none());
}

/// `tasks` with no task is never written empty (an empty create fails every round), and
/// a text left from a task that is gone is cleared.
#[tokio::test]
async fn tasks_without_a_task_write_nothing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut idx = crate::tasks::NotesIndex::default();
    let mut written = None;
    let notes_read = tokio::sync::Notify::new();
    for _ in 0..2 {
        // A reader waiting for recovery is woken even on the unchanged pass.
        let recovery = notes_read.notified();
        tokio::pin!(recovery);
        assert!(!recovery.as_mut().enable());
        crate::tasks::keep(&b, &mut idx, &mut written, &notes_read)
            .await
            .unwrap();
        assert!(futures::FutureExt::now_or_never(recovery).is_some());
    }
    assert!(b.state_get(state::KEY_TASKS).await.unwrap().is_none());

    let mut n = hgl_ai_proto::Note::new(
        Seat::new("controller").unwrap(),
        Seat::new("w1").unwrap(),
        Kind::Assign,
        "x",
    );
    n.repo = Some("alpha".into());
    n.issue = 7;
    b.send(&n).await.unwrap();
    let tree: hgl_ai_proto::TreeRecord = serde_json::from_value(serde_json::json!({
        "host": "lab1", "seat": "w1", "task": {"repo": "alpha", "issue": 7},
        "path": "/w", "created_at": "20261128T000000Z",
    }))
    .unwrap();
    b.tree_put(&tree).await.unwrap();
    crate::tasks::keep(&b, &mut idx, &mut written, &notes_read)
        .await
        .unwrap();
    let held = b.state_get(state::KEY_TASKS).await.unwrap().unwrap().value;
    assert!(
        held.starts_with("alpha\t7\tassign\tcontroller\tw1\t"),
        "{held}"
    );

    b.tree_del(&tree.key()).await.unwrap();
    crate::tasks::keep(&b, &mut idx, &mut written, &notes_read)
        .await
        .unwrap();
    assert!(b.state_get(state::KEY_TASKS).await.unwrap().is_none());
    // A new run (nothing written yet) finds nothing to clear.
    let mut written = None;
    crate::tasks::keep(&b, &mut idx, &mut written, &notes_read)
        .await
        .unwrap();
    assert!(b.state_get(state::KEY_TASKS).await.unwrap().is_none());
}

/// hgl-ai#3047: routing took 16 minutes, and a cap change waited for it.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn the_capacity_row_is_published_before_routing_even_when_routing_fails() {
    use hgl_ai_proto::capacity::{KEY, Snapshot};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let (s, gh, opts) = capped_round();
    // The routing pass cannot get past this pull request's authors.
    let ledger = crate::authors::key("alpha", 11);
    b.state_put(&ledger, "unreadable").await.unwrap();
    let error = Box::pin(coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains(&ledger), "{error}");
    let row = b.state_get(KEY).await.unwrap().expect("a capacity row");
    let row: Snapshot = serde_json::from_str(&row.value).unwrap();
    assert_eq!(row.repos["alpha"].cap, Some(5));
}

/// Only a capped repository's idle intake reads the count made after the train.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn an_uncapped_round_counts_no_work_after_the_train() {
    use hgl_ai_proto::capacity::KEY;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
    for capped in [false, true] {
        let (mut s, gh, opts) = capped_round();
        if !capped {
            s.open_pr_caps.clear();
        }
        b.state_del(state::KEY_HOLD).await.unwrap();
        let before = b.state_get(KEY).await.unwrap().map(|row| row.revision);
        let round = Box::pin(coord::run_with_hook(
            &gh,
            &s,
            Some(&b),
            &opts,
            &mut Vec::new(),
            &(),
            // A count would fail the one-shot round on this.
            || async {
                kv.put(state::KEY_HOLD, vec![0xff].into()).await.unwrap();
            },
        ))
        .await;
        assert_eq!(round.is_err(), capped, "{round:?}");
        let row = b.state_get(KEY).await.unwrap().map(|row| row.revision);
        assert!(row > before, "the row is published either way");
    }
}
