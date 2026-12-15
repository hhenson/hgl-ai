use hgl_ai_build_client::request;
use hgl_ai_bus::{ScriptedClock, TickClock};
use hgl_ai_proto::Seat;
use hgl_ai_proto::build::{BUILD_VERSION, reply_seat};
use serde_json::json;

use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";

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
        recorded_run(0, "hgl-compiler", "linux", "pass", "20261215T080000Z", 10),
        recorded_run(1, "hgl-compiler", "linux", "fail", "20261215T074200Z", 16),
        recorded_run(
            2,
            "hgl-compiler",
            "linux",
            "stopped",
            "20261215T075900Z",
            60,
        ),
        recorded_run(3, "hgl-compiler", "linux", "pass", "20261215T070000Z", 20),
        recorded_run(4, "hgl-compiler", "linux", "fail", "20261215T060000Z", 99),
        recorded_run(5, "hgl-compiler", "macos", "pass", "20261215T070001Z", 14),
        recorded_run(6, "hgl-ai", "macos", "fail", "20261215T075900Z", 30),
        recorded_run(7, "hgl-ai", "macos", "pass", "20261215T080001Z", 1),
        recorded_run(8, "hgl-ai", "windows", "pass", "20261215T075900Z", 1),
        recorded_run(9, "other", "linux", "pass", "20261215T075900Z", 1),
        recorded_run(
            10,
            "hgl-compiler",
            "macos",
            "not-run",
            "20261215T075900Z",
            60,
        ),
    ];
    let report = aggregate(windows, &runs);
    let linux = &report.rows[0];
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
    assert!(!aggregate(windows, &runs[..5]).freeze_lift());
    let mut at_target = runs[5].clone();
    at_target.wall_ms = TARGET_MS;
    assert!(!aggregate(windows, &[runs[0].clone(), at_target]).freeze_lift());
    assert!(report.markdown().contains("16.00 min (≥15)"));
    assert_eq!(
        serde_json::to_value(report).unwrap()["rows"][0]["current"]["median_ms"].as_f64(),
        Some(780_000.0)
    );
}

#[test]
fn requires_a_matching_gate_request_and_consumes_each_run_once() {
    let run = recorded_run(1, "hgl-compiler", "linux", "pass", "20261215T070001Z", 14);
    let mut candidates = HashMap::from([(run.id.clone(), run.clone())]);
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
    assert!(take_gate(&note(&job), &mut candidates).is_none());
    job.verdict = Some("macos".into());
    assert!(take_gate(&note(&job), &mut candidates).is_none());
    job.verdict = Some("linux".into());
    let gate = note(&job);
    assert_eq!(take_gate(&gate, &mut candidates), Some(run));
    assert!(take_gate(&gate, &mut candidates).is_none());
}
