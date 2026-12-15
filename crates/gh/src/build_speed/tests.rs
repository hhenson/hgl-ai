use hgl_ai_build_client::request;
use hgl_ai_bus::{ScriptedClock, TickClock};
use hgl_ai_proto::Seat;
use hgl_ai_proto::build::{BUILD_VERSION, reply_seat};
use serde_json::json;

use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const RELEASE_REPO: &str = "release-target";

fn recorded_run(
    i: usize,
    repo: &str,
    platform: &str,
    status: &str,
    ended: &str,
    minutes: u64,
) -> Summary {
    serde_json::from_value(json!({
        "v": 1, "id": format!("20261215-050000-{i:06x}"), "repo": repo, "head": HEAD,
        "base": BASE, "issue": 7, "builder_job": true, "executor": "local",
        "platform": platform, "host": format!("worker-{}", i % 2), "status": status,
        "started_at": "20261215T050000Z", "ended_at": ended, "wall_ms": minutes * 60_000,
        "steps": [], "log_dir": ""
    }))
    .unwrap()
}

#[test]
fn uses_completion_windows_and_reports_both_platforms() {
    let clock = ScriptedClock::new(parse_stamp("20261215T070000Z").unwrap().timestamp());
    clock.advance(3600);
    let windows = Windows::new(
        DateTime::from_timestamp(clock.now_secs(), 0).unwrap(),
        Duration::from_secs(3600),
    )
    .unwrap();
    let runs = [
        recorded_run(0, RELEASE_REPO, "linux", "pass", "20261215T080000Z", 10),
        recorded_run(1, RELEASE_REPO, "linux", "fail", "20261215T074200Z", 16),
        recorded_run(2, RELEASE_REPO, "linux", "stopped", "20261215T075900Z", 60),
        recorded_run(3, RELEASE_REPO, "linux", "pass", "20261215T070000Z", 20),
        recorded_run(4, RELEASE_REPO, "linux", "fail", "20261215T060000Z", 99),
        recorded_run(5, RELEASE_REPO, "macos", "pass", "20261215T070001Z", 14),
        recorded_run(6, LANDING_REPO, "macos", "fail", "20261215T075900Z", 30),
        recorded_run(7, LANDING_REPO, "macos", "pass", "20261215T080001Z", 1),
        recorded_run(8, LANDING_REPO, "windows", "pass", "20261215T075900Z", 1),
        recorded_run(9, "other", "linux", "pass", "20261215T075900Z", 1),
        recorded_run(10, RELEASE_REPO, "macos", "not-run", "20261215T075900Z", 60),
    ];
    let report = aggregate(windows, RELEASE_REPO, &runs);
    let linux = &report.rows[0];
    assert_eq!(linux.repo, RELEASE_REPO);
    assert_eq!(linux.current.count, 2);
    assert_eq!(linux.current.median_ms, Some(780_000.0));
    assert_eq!(linux.current.p90_ms, Some(960_000));
    assert_eq!(
        linux.current.hosts,
        BTreeSet::from(["worker-0".into(), "worker-1".into()])
    );
    assert_eq!(linux.previous.count, 1);
    assert_eq!(linux.previous.median_ms, Some(1_200_000.0));
    assert_eq!(report.rows[2].current.median_ms, None);
    assert_eq!(report.rows[3].current.count, 1);
    assert!(report.freeze_lift());
    assert!(!aggregate(windows, RELEASE_REPO, &runs[..5]).freeze_lift());
    let mut at_target = runs[5].clone();
    at_target.wall_ms = TARGET_MS;
    assert!(!aggregate(windows, RELEASE_REPO, &[runs[0].clone(), at_target]).freeze_lift());
    assert!(report.markdown().contains("16.00 min (≥15)"));
    assert_eq!(
        serde_json::to_value(report).unwrap()["rows"][0]["current"]["median_ms"].as_f64(),
        Some(780_000.0)
    );
}

#[test]
fn a_release_for_the_automation_repo_reports_it_once() {
    assert_eq!(repositories(LANDING_REPO), [LANDING_REPO]);
}

#[test]
fn a_matching_iteration_request_is_excluded_and_a_gate_request_is_counted() {
    let run = recorded_run(1, RELEASE_REPO, "linux", "pass", "20261215T070001Z", 14);
    let mut job: BuildJob = serde_json::from_value(json!({
        "v": BUILD_VERSION, "id": run.id, "repo": run.repo, "head": HEAD, "base": BASE,
        "issue": 7, "reply_to": reply_seat(&run.id).unwrap(), "requester": "controller"
    }))
    .unwrap();
    let note = |job: &BuildJob| {
        request::note_to(
            Seat::new("controller").unwrap(),
            Seat::new("builder-worker").unwrap(),
            job,
        )
        .unwrap()
    };
    let iteration = build_job(&note(&job)).unwrap();
    assert!(matches_run(&iteration, &run));
    let mut samples = Vec::new();
    let mut coverage = Coverage::default();
    include_gate(&mut samples, &mut coverage, run.clone(), &iteration, false);
    assert!(samples.is_empty());
    job.verdict = Some("macos".into());
    assert!(!matches_run(&build_job(&note(&job)).unwrap(), &run));
    job.verdict = Some("linux".into());
    let gate = build_job(&note(&job)).unwrap();
    assert!(matches_run(&gate, &run));
    include_gate(&mut samples, &mut coverage, run.clone(), &gate, false);
    assert_eq!(samples, [run]);
    assert_eq!(coverage.legacy_runs, 1);
}

#[test]
fn an_unpublished_gate_delays_the_hour_and_a_malformed_foreign_row_does_not() {
    let end = parse_stamp("20261215T080000Z").unwrap();
    let windows = Windows::new(end, Duration::from_secs(3600)).unwrap();
    let repos = [RELEASE_REPO, LANDING_REPO];
    assert!(!malformed_could_matter(
        br#"{"repo":"other"}"#,
        &repos,
        windows
    ));
    assert!(malformed_could_matter(
        br#"{"status":"broken"}"#,
        &repos,
        windows
    ));
    let mut run = recorded_run(1, RELEASE_REPO, "linux", "running", "20261215T075800Z", 14);
    let job: BuildJob = serde_json::from_value(json!({
        "v": BUILD_VERSION, "id": run.id, "repo": run.repo, "head": HEAD, "base": BASE,
        "issue": 7, "reply_to": reply_seat(&run.id).unwrap(), "requester": "controller", "verdict": "linux"
    })).unwrap();
    let mut coverage = Coverage::default();
    let mut runs = Vec::new();
    include_gate(&mut runs, &mut coverage, run.clone(), &job, false);
    assert_eq!(coverage.pending_runs, 1);
    assert!(runs.is_empty());
    run.status = BuildStatus::Stopped;
    run.reason = Some(store::RESTARTED.into());
    include_gate(&mut runs, &mut coverage, run.clone(), &job, false);
    assert_eq!(coverage.pending_runs, 2);
    run.status = BuildStatus::Fail;
    include_gate(&mut runs, &mut Coverage::default(), run.clone(), &job, true);
    assert_eq!(runs, [run]);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn an_in_window_gate_delivery_requires_a_usable_matching_run_row() {
    use hgl_ai_proto::build::run_key;

    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = crate::live_tests::bus(&hub).await;
    let now = Utc::now();
    let end = now + TimeDelta::minutes(1);
    let windows = Windows::new(end, Duration::from_secs(3600)).unwrap();
    let mut run = recorded_run(1, RELEASE_REPO, "linux", "not-run", &utc_stamp(now), 0);
    run.started_at = utc_stamp(now);
    run.id = format!("{}-000001", now.format("%Y%m%d-%H%M%S"));
    let job: BuildJob = serde_json::from_value(json!({
        "v": BUILD_VERSION, "id": run.id, "repo": run.repo, "head": HEAD, "base": BASE,
        "issue": 7, "reply_to": reply_seat(&run.id).unwrap(), "requester": "controller", "verdict": "linux"
    }))
    .unwrap();
    let note = request::note_to(
        Seat::new("controller").unwrap(),
        Seat::new("builder-worker").unwrap(),
        &job,
    )
    .unwrap();
    bus.send(&note).await.unwrap();

    let key = run_key(&run.id);
    let mut foreign = run.clone();
    foreign.repo = "other".into();
    let mut mismatched = run.clone();
    mismatched.head = Some(BASE.into());
    for row in [
        None,
        Some(br#"{"repo":"other"}"#.to_vec()),
        Some(serde_json::to_vec(&foreign).unwrap()),
        Some(serde_json::to_vec(&mismatched).unwrap()),
    ] {
        if let Some(row) = row {
            bus.build_put(&key, &row).await.unwrap();
        }
        let report = read(&bus, windows, end, RELEASE_REPO).await.unwrap();
        assert_eq!(report.coverage.missing_runs, 1);
        assert!(!report.coverage.complete);
        assert_eq!(report.freeze_lift, None);
        assert!(!report.awaiting_completions());
    }
    store::run_put(&bus, &run).await.unwrap();
    let report = read(&bus, windows, end, RELEASE_REPO).await.unwrap();
    assert!(report.coverage.complete);
    assert_eq!(report.coverage.missing_runs, 0);
    assert_eq!(report.rows[0].current.count, 0);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_gate_speed_rejects_unproved_samples_and_waits_for_an_orphan_before_trim() {
    use hgl_ai_proto::build::{BUILD_COMPLETION_VERSION, CompletionProvenance, run_key};

    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = crate::live_tests::bus(&hub).await;
    let now = Utc::now();
    let end = now - TimeDelta::minutes(1);
    let windows = Windows::new(end, Duration::from_secs(3600)).unwrap();
    let fixture = |platform: &str, started: i64, elapsed: u64| {
        let start = end - TimeDelta::minutes(started);
        let mut run = recorded_run(
            1,
            RELEASE_REPO,
            platform,
            "pass",
            &utc_stamp(end - TimeDelta::seconds(10)),
            elapsed,
        );
        run.id = format!("{}-000000", start.format("%Y%m%d-%H%M%S"));
        run.started_at = utc_stamp(start);
        let job: BuildJob = serde_json::from_value(json!({
            "v": BUILD_VERSION, "id": run.id, "repo": run.repo, "head": HEAD, "base": BASE,
            "issue": 7, "reply_to": reply_seat(&run.id).unwrap(), "requester": "controller", "verdict": platform
        })).unwrap();
        (run, job)
    };
    let submit = async |job: &BuildJob, delivery_id: &str| {
        let note = request::note_to(
            Seat::new("controller").unwrap(),
            Seat::new("builder-worker-1").unwrap(),
            job,
        )
        .unwrap();
        bus.send_with_id(&note, delivery_id).await.unwrap().seq
    };
    let prove = async |run: &Summary, job: &BuildJob, delivery| {
        let completion = BuildCompletion {
            v: BUILD_COMPLETION_VERSION,
            delivery,
            job: job.clone(),
            summary: run.clone(),
        };
        let bytes = serde_json::to_vec(&completion).unwrap();
        let revision = bus
            .build_put(&completion_delivery_key(delivery), &bytes)
            .await
            .unwrap();
        let record = RunRecord {
            summary: run.clone(),
            completion: Some(CompletionProvenance {
                delivery,
                completion_rev: revision,
                digest: completion_digest(&bytes),
            }),
            handoff: None,
        };
        bus.build_put(&run_key(&run.id), &serde_json::to_vec(&record).unwrap())
            .await
            .unwrap();
    };
    let (linux, linux_job) = fixture("linux", 11, 8);
    let (mac, mac_job) = fixture("macos", 10, 8);
    let linux_seq = submit(&linux_job, "linux-finish").await;
    let mac_seq = submit(&mac_job, "mac-finish").await;
    prove(&linux, &linux_job, linux_seq).await;
    store::run_put(&bus, &mac).await.unwrap();
    let report = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(report.coverage.legacy_runs, 1);
    assert_eq!(report.freeze_lift, None);
    prove(&mac, &mac_job, mac_seq).await;
    assert!(
        read(&bus, windows, now, RELEASE_REPO)
            .await
            .unwrap()
            .freeze_lift()
    );

    bus.state_put(&request::move_key(&mac.id), "{bad movement")
        .await
        .unwrap();
    let damaged = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(damaged.rows[1].current.count, 1);
    assert_eq!(damaged.coverage.unreadable_rows, 1);
    assert!(!damaged.coverage.complete);
    assert!(!damaged.awaiting_completions());
    assert_eq!(damaged.freeze_lift, None);

    bus.state_put(
        &request::move_key(&mac.id),
        &serde_json::to_string(&request::BuildMove {
            through: mac_seq,
            job: mac_job.clone(),
            to: Some("peer".into()),
            from: Some(mac.host.clone()),
        })
        .unwrap(),
    )
    .await
    .unwrap();
    let moved = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(moved.coverage.legacy_runs, 1);
    assert_eq!(moved.freeze_lift, None);
    bus.state_del(&request::move_key(&mac.id)).await.unwrap();

    let broker = async_nats::jetstream::new(async_nats::connect(bus.url()).await.unwrap());
    let notes = broker.get_stream(STREAM_NOTES).await.unwrap();

    let coverage_end = now + TimeDelta::minutes(1);
    let coverage_windows = Windows::new(coverage_end, Duration::from_secs(3600)).unwrap();
    let (mut outside, outside_job) = fixture("linux", 31, 40);
    outside.ended_at = Some(utc_stamp(coverage_end + TimeDelta::seconds(1)));
    let outside_seq = submit(&outside_job, "outside-window-completion").await;
    prove(&outside, &outside_job, outside_seq).await;
    store::run_put(&bus, &outside).await.unwrap();
    let report = read(&bus, coverage_windows, coverage_end, RELEASE_REPO)
        .await
        .unwrap();
    assert!(report.coverage.complete);
    assert!(report.freeze_lift());

    let unmatched = BuildJob {
        head: BASE.into(),
        ..outside_job.clone()
    };
    let unmatched_seq = submit(&unmatched, "different-head-same-build-id").await;
    let report = read(&bus, coverage_windows, coverage_end, RELEASE_REPO)
        .await
        .unwrap();
    assert_eq!(report.rows[0].current.count, 1);
    assert_eq!(report.rows[1].current.count, 1);
    assert_eq!(report.coverage.missing_runs, 1);
    assert!(!report.coverage.complete);
    assert_eq!(report.freeze_lift, None);
    assert!(!report.awaiting_completions());

    assert!(notes.delete_message(unmatched_seq).await.unwrap());
    outside.head = Some(BASE.into());
    store::run_put(&bus, &outside).await.unwrap();
    let report = read(&bus, coverage_windows, coverage_end, RELEASE_REPO)
        .await
        .unwrap();
    assert_eq!(report.coverage.missing_runs, 0);
    assert_eq!(report.coverage.unreadable_rows, 1);
    assert_eq!(report.freeze_lift, None);
    assert!(notes.delete_message(outside_seq).await.unwrap());
    bus.build_del(&run_key(&outside.id)).await.unwrap();

    let (mut inverted, inverted_job) = fixture("linux", 61, 40);
    inverted.started_at = utc_stamp(end + TimeDelta::minutes(1));
    let inverted_seq = submit(&inverted_job, "inverted-start").await;
    prove(&inverted, &inverted_job, inverted_seq).await;
    let report = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(report.rows[0].current.median_ms, Some(1_440_000.0));
    assert!(!report.coverage.complete);
    assert_eq!(report.freeze_lift, None);
    assert!(notes.delete_message(inverted_seq).await.unwrap());
    bus.build_del(&run_key(&inverted.id)).await.unwrap();

    let (mut slow, slow_job) = fixture("linux", 150, 40);
    let old_delivery = submit(&slow_job, "orphaned-delivery").await;
    slow.status = BuildStatus::Stopped;
    slow.reason = Some(store::RESTARTED.into());
    store::run_put(&bus, &slow).await.unwrap();
    assert!(notes.delete_message(old_delivery).await.unwrap());
    let unresolved = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(unresolved.coverage.missing_requests, 1);
    assert!(!unresolved.awaiting_completions());
    assert_eq!(unresolved.freeze_lift, None);
    let later = Windows::new(end + TimeDelta::hours(3), Duration::from_secs(3600)).unwrap();
    let later = read(&bus, later, now + TimeDelta::hours(3), RELEASE_REPO)
        .await
        .unwrap();
    assert!(later.coverage.complete);
    let slow_seq = submit(&slow_job, "recovered-delivery").await;
    assert!(slow_seq > old_delivery);
    bus.state_put(&request::move_key(&slow.id), "{bad movement")
        .await
        .unwrap();
    let damaged = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(damaged.coverage.unreadable_rows, 1);
    assert_eq!(damaged.coverage.missing_runs, 1);
    assert!(!damaged.awaiting_completions());
    assert_eq!(damaged.freeze_lift, None);
    bus.state_del(&request::move_key(&slow.id)).await.unwrap();
    let mut report = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    report.coverage.historical_gap = true;
    assert!(report.awaiting_completions());
    assert_eq!(report.freeze_lift, None);

    slow.status = BuildStatus::Fail;
    slow.reason = None;
    prove(&slow, &slow_job, slow_seq).await;
    let report = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(report.rows[0].current.median_ms, Some(1_440_000.0));
    assert_eq!(report.freeze_lift, Some(false));
    let key = run_key(&slow.id);
    let authenticated = bus.build_get(&key).await.unwrap().unwrap().value;
    for (field, value) in [
        ("ended_at", json!(utc_stamp(end + TimeDelta::minutes(1)))),
        ("status", json!("not-run")),
        (
            "reused",
            json!({"from": linux.id, "host": linux.host, "how": "pass"}),
        ),
        ("repo", json!("foreign")),
        ("started_at", json!(false)),
    ] {
        for has_reference in [true, false] {
            let mut row: serde_json::Value = serde_json::from_slice(&authenticated).unwrap();
            row[field] = value.clone();
            if !has_reference {
                row.as_object_mut().unwrap().remove("completion");
            }
            bus.build_put(&key, &serde_json::to_vec(&row).unwrap())
                .await
                .unwrap();
            let report = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
            let case = format!("{field}, reference present: {has_reference}");
            assert_eq!(report.rows[0].current.count, 2, "{case}");
            assert_eq!(
                report.rows[0].current.median_ms,
                Some(1_440_000.0),
                "{case}"
            );
            assert_eq!(report.rows[1].current.count, 1, "{case}");
            assert_eq!(report.coverage.unreadable_rows, 1, "{case}");
            assert_eq!(
                report.coverage.legacy_runs,
                usize::from(!has_reference),
                "{case}"
            );
            assert!(!report.coverage.complete, "{case}");
            assert_eq!(report.freeze_lift, None, "{case}");
        }
    }
    bus.build_put(&key, &authenticated).await.unwrap();
    assert_eq!(store::trim(&bus, 2).await.unwrap(), 1);
    let report = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert_eq!(report.rows[0].current.median_ms, Some(480_000.0));
    assert_eq!(report.coverage.missing_runs, 1);
    assert_eq!(report.freeze_lift, None);
    let outside_archive = read(&bus, windows, now + TimeDelta::days(10), RELEASE_REPO)
        .await
        .unwrap();
    assert_eq!(outside_archive.coverage.missing_runs, 0);
    assert!(outside_archive.coverage.historical_gap);
    assert_eq!(outside_archive.freeze_lift, None);

    let shard = bus.state_keys("build.flakes.").await.unwrap().remove(0);
    bus.state_put(&shard, "{bad archive").await.unwrap();
    let damaged = read(&bus, windows, now, RELEASE_REPO).await.unwrap();
    assert!(damaged.coverage.historical_gap);
    assert!(!damaged.coverage.complete);
    assert!(!damaged.awaiting_completions());
    assert_eq!(damaged.freeze_lift, None);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_running_gate_waits_beyond_the_grace_only_for_a_retained_delivery() {
    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = crate::live_tests::bus(&hub).await;
    let now = Utc::now();
    let end = now + TimeDelta::minutes(1);
    let windows = Windows::new(end, Duration::from_secs(3600)).unwrap();
    let after_grace = end + REQUEST_GRACE;
    let mut run = recorded_run(1, RELEASE_REPO, "linux", "running", &utc_stamp(now), 0);
    run.started_at = utc_stamp(now);
    run.ended_at = None;
    run.id = format!("{}-000001", now.format("%Y%m%d-%H%M%S"));
    store::run_put(&bus, &run).await.unwrap();

    let early = read(&bus, windows, end, RELEASE_REPO).await.unwrap();
    assert_eq!(early.coverage.pending_runs, 1);
    assert!(early.awaiting_completions());
    let missing = read(&bus, windows, after_grace, RELEASE_REPO)
        .await
        .unwrap();
    assert_eq!(missing.coverage.missing_requests, 1);
    assert!(!missing.awaiting_completions());
    assert_eq!(missing.freeze_lift, None);

    let job: BuildJob = serde_json::from_value(json!({
        "v": BUILD_VERSION, "id": run.id, "repo": run.repo, "head": HEAD, "base": BASE,
        "issue": 7, "reply_to": reply_seat(&run.id).unwrap(), "requester": "controller", "verdict": "linux"
    })).unwrap();
    let submit = async |job: &BuildJob| {
        let note = request::note_to(
            Seat::new("controller").unwrap(),
            Seat::new("builder-worker").unwrap(),
            job,
        )
        .unwrap();
        bus.send(&note).await.unwrap();
    };
    submit(&BuildJob {
        head: BASE.into(),
        ..job.clone()
    })
    .await;
    let mismatched = read(&bus, windows, after_grace, RELEASE_REPO)
        .await
        .unwrap();
    assert_eq!(mismatched.coverage.missing_requests, 1);
    assert!(!mismatched.awaiting_completions());

    submit(&job).await;
    let recoverable = read(&bus, windows, after_grace, RELEASE_REPO)
        .await
        .unwrap();
    assert_eq!(recoverable.coverage.pending_runs, 1);
    assert_eq!(recoverable.coverage.missing_requests, 0);
    assert!(recoverable.awaiting_completions());
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn settled_orphans_and_expired_active_runs_release_the_hourly_cursor() {
    use hgl_ai_proto::build::BUILD_COMPLETION_VERSION;

    let Some(hub) = crate::live_tests::hub() else {
        return;
    };
    let bus = crate::live_tests::bus(&hub).await;
    let now = Utc::now();
    let end = now + TimeDelta::minutes(1);
    let windows = Windows::new(end, Duration::from_secs(3600)).unwrap();
    let started = now - TimeDelta::minutes(15);
    let mut orphan = recorded_run(1, RELEASE_REPO, "linux", "stopped", &utc_stamp(now), 0);
    orphan.started_at = utc_stamp(started);
    orphan.id = format!("{}-000001", started.format("%Y%m%d-%H%M%S"));
    orphan.reason = Some(store::RESTARTED.into());
    orphan.host = "settled".into();
    let job: BuildJob = serde_json::from_value(json!({
        "v": BUILD_VERSION, "id": orphan.id, "repo": orphan.repo, "head": HEAD, "base": BASE,
        "issue": 7, "reply_to": reply_seat(&orphan.id).unwrap(), "requester": "controller", "verdict": "linux"
    })).unwrap();
    let recipient = Seat::new("builder-settled").unwrap();
    let mut inbox = bus.inbox(&recipient).await.unwrap();
    let note = |job: &BuildJob| {
        request::note_to(Seat::new("controller").unwrap(), recipient.clone(), job).unwrap()
    };
    let older_id = format!("{}-000003", started.format("%Y%m%d-%H%M%S"));
    let older_job = BuildJob {
        reply_to: reply_seat(&older_id).unwrap(),
        id: older_id,
        verdict: None,
        ..job.clone()
    };
    let older_seq = bus.send(&note(&older_job)).await.unwrap().seq;
    store::run_put(&bus, &orphan).await.unwrap();
    let seq = bus.send(&note(&job)).await.unwrap().seq;
    let older = inbox
        .fetch(1, Duration::from_secs(30))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(older.seq, older_seq);
    let delivery = inbox
        .fetch(1, Duration::from_secs(30))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(delivery.seq, seq);
    assert!(
        read(&bus, windows, end, RELEASE_REPO)
            .await
            .unwrap()
            .awaiting_completions()
    );
    delivery.ack().await.unwrap();
    assert!(bus.inbox_info(&recipient).await.unwrap().ack_floor < seq);
    let refused = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: seq,
        job,
        summary: Summary {
            status: BuildStatus::NotRun,
            ..orphan
        },
    };
    let write_refusal = async |key_seq, evidence: &BuildCompletion| {
        bus.build_put(
            &completion_delivery_key(key_seq),
            &serde_json::to_vec(evidence).unwrap(),
        )
        .await
        .unwrap();
    };
    write_refusal(older_seq, &refused).await;
    let report = read(&bus, windows, end, RELEASE_REPO).await.unwrap();
    assert!(report.awaiting_completions());

    write_refusal(seq, &refused).await;
    let report = read(&bus, windows, end, RELEASE_REPO).await.unwrap();
    assert!(!report.awaiting_completions());
    assert_eq!(report.coverage.missing_runs, 1);
    assert!(!report.coverage.complete);
    assert_eq!(report.freeze_lift, None);
    assert!(bus.inbox_info(&recipient).await.unwrap().ack_floor < seq);

    older.ack().await.unwrap();
    assert!(bus.inbox_info(&recipient).await.unwrap().ack_floor >= seq);
    let report = read(&bus, windows, end, RELEASE_REPO).await.unwrap();
    assert!(!report.awaiting_completions());
    assert!(!report.coverage.complete);

    let old_start = now - TimeDelta::days(20);
    let mut old = recorded_run(
        2,
        RELEASE_REPO,
        "macos",
        "running",
        &utc_stamp(old_start),
        0,
    );
    old.id = format!("{}-000002", old_start.format("%Y%m%d-%H%M%S"));
    old.started_at = utc_stamp(old_start);
    old.ended_at = None;
    store::run_put(&bus, &old).await.unwrap();

    let expired = Windows::new(
        old_start + hgl_ai_bus::NOTES_MAX_AGE,
        Duration::from_secs(3600),
    )
    .unwrap();
    let report = read(&bus, expired, end, RELEASE_REPO).await.unwrap();
    assert!(!report.awaiting_completions());
    assert_eq!(report.coverage.missing_requests, 1);
    assert!(!report.coverage.complete);
    let later = end + TimeDelta::hours(3);
    let recent = Windows::new(later, Duration::from_secs(3600)).unwrap();
    let report = read(&bus, recent, later, RELEASE_REPO).await.unwrap();
    assert!(!report.awaiting_completions());
    assert!(report.coverage.complete);
}
