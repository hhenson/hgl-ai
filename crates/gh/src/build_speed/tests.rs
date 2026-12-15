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
    include_gate(&mut samples, &mut coverage, run.clone(), &iteration);
    assert!(samples.is_empty());
    job.verdict = Some("macos".into());
    assert!(!matches_run(&build_job(&note(&job)).unwrap(), &run));
    job.verdict = Some("linux".into());
    let gate = build_job(&note(&job)).unwrap();
    assert!(matches_run(&gate, &run));
    include_gate(&mut samples, &mut coverage, run.clone(), &gate);
    assert_eq!(samples, [run]);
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
    include_gate(&mut runs, &mut coverage, run.clone(), &job);
    assert_eq!(coverage.pending_runs, 1);
    assert!(runs.is_empty());
    run.status = BuildStatus::Fail;
    include_gate(&mut runs, &mut Coverage::default(), run.clone(), &job);
    assert_eq!(runs, [run]);
}
