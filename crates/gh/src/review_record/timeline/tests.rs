//! Scripted records and scripted times (hgl-ai#305).

use chrono::{NaiveDate, TimeZone};
use serde_json::{Value, json};

use super::*;
use crate::testutil::settings;

const HEAD: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "2222222222222222222222222222222222222222";
const BUILD: &str = "20261201-100800-abcdef";

/// Minute `m` after 2026-12-01 10:00 UTC.
fn at(m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap() + chrono::Duration::minutes(m.into())
}

fn stamp(m: u32) -> String {
    hgl_ai_proto::utc_stamp(at(m))
}

struct Sent<'a> {
    kind: &'a str,
    from: &'a str,
    to: &'a str,
    issue: u64,
    head: Option<&'a str>,
    body: String,
}

fn note(seq: u64, minute: u32, sent: Sent<'_>) -> StreamNote {
    let note: Note = serde_json::from_value(json!({
        "v": 1, "created_at": stamp(minute), "sender": sent.from, "recipient": sent.to,
        "repo": "alpha", "issue": sent.issue, "kind": sent.kind, "head": sent.head,
        "body": sent.body,
    }))
    .unwrap();
    StreamNote::new(seq, note)
}

fn sent<'a>(
    kind: &'a str,
    from: &'a str,
    to: &'a str,
    issue: u64,
    head: Option<&'a str>,
    body: &str,
) -> Sent<'a> {
    Sent {
        kind,
        from,
        to,
        issue,
        head,
        body: body.to_owned(),
    }
}

fn receipt(head: &str, reviewer: &str, verdict: &str) -> String {
    json!({"repo": "alpha", "pr": 7, "head": head, "main": OLD, "reviewer": reviewer,
        "family": "gpt", "model": "m", "verdict": verdict, "evidence": "e"})
    .to_string()
}

fn job(id: &str, issue: u64, base: Value) -> String {
    json!({"v": 1, "id": id, "repo": "alpha", "head": HEAD, "base": base, "issue": issue,
        "reply_to": format!("r-{id}"), "requester": "controller"})
    .to_string()
}

/// A record of a build that ran its one step in full.
fn summary(status: &str, started: u32, ended: Option<u32>) -> Summary {
    serde_json::from_value(json!({
        "v": 1, "id": BUILD, "repo": "alpha", "host": "h", "platform": "linux",
        "executor": "local", "status": status, "started_at": stamp(started),
        "ended_at": ended.map(stamp), "log_dir": "",
        "steps": [{"name": "test", "status": "pass", "selection": "full"}],
    }))
    .unwrap()
}

fn turn(role: &str, seat: &str, issue: u64, review: bool, seq: u64, minute: u32) -> TurnRecord {
    serde_json::from_value(json!({
        "v": 1, "id": format!("{}-h-{seat}-1-1", stamp(minute)), "host": "h", "seat": seat,
        "role": role, "runtime": "codex", "family": "gpt", "model": "m",
        "target": {"kind": "tree", "repo": "alpha", "issue": issue, "review": review},
        "started_at": stamp(minute), "ended_at": stamp(minute), "duration_ms": 0,
        "outcome": "clean",
        "trigger": [{"seq": seq, "delivery": 1, "kind": "assign", "from": "controller",
            "to": seat, "at": stamp(minute), "preview": ""}],
    }))
    .unwrap()
}

fn pull() -> Pull {
    Pull {
        repo: "alpha".into(),
        number: 7,
        head: HEAD.into(),
        task: Some(5),
        task_opened: Some(at(0)),
        opened: Some(at(3)),
        merged: Some(at(30)),
        changed_lines: Some(12),
        signoff_required: false,
    }
}

/// One round with findings, a second that is clean, a gate and a Land ask.
fn records() -> Records {
    let notes = [
        note(
            1,
            1,
            sent("assign", "controller", "w1", 5, None, "Take alpha#5"),
        ),
        note(
            2,
            4,
            sent(
                "ready",
                "w1",
                "controller",
                5,
                Some(OLD),
                "[claude] Ready: alpha#5",
            ),
        ),
        note(
            3,
            5,
            sent(
                "note",
                "controller",
                "r1",
                7,
                Some(OLD),
                "Review request: alpha#7",
            ),
        ),
        note(
            4,
            6,
            sent(
                "receipt",
                "r1",
                "controller",
                7,
                Some(OLD),
                &receipt(OLD, "r1", "findings"),
            ),
        ),
        // The forge-era Ready, then the typed one at the same head: one line.
        note(
            5,
            7,
            sent(
                "note",
                "w1",
                "controller",
                5,
                Some(HEAD),
                &format!("Ready: alpha#7 head {HEAD} (task #5)"),
            ),
        ),
        note(
            6,
            8,
            sent("ready", "w1", "controller", 5, Some(HEAD), "Ready: alpha#7"),
        ),
        note(
            7,
            8,
            sent(
                "build",
                "controller",
                "builder-h",
                7,
                Some(HEAD),
                &job(BUILD, 7, json!("main")),
            ),
        ),
        // The implementor's own build of its task, and a build with nothing to merge onto.
        note(
            8,
            8,
            sent(
                "build",
                "w1",
                "builder-h",
                5,
                Some(HEAD),
                &job("20261201-100800-000001", 5, Value::Null),
            ),
        ),
        note(
            9,
            8,
            sent(
                "build",
                "r1",
                "builder-h",
                7,
                Some(HEAD),
                &job("20261201-100800-000002", 7, Value::Null),
            ),
        ),
        note(
            10,
            9,
            sent("review", "controller", "r1", 7, Some(HEAD), "Review"),
        ),
        note(
            11,
            12,
            sent(
                "receipt",
                "r1",
                "coord",
                7,
                Some(HEAD),
                &receipt(HEAD, "r1", "clean"),
            ),
        ),
        // The coordinator's forwarded copy keeps the time.
        note(
            12,
            12,
            sent(
                "receipt",
                "r1",
                "controller",
                7,
                Some(HEAD),
                &receipt(HEAD, "r1", "clean"),
            ),
        ),
        note(
            13,
            25,
            sent(
                "note",
                "controller",
                "operator",
                7,
                Some(HEAD),
                &format!("Land: alpha#7 head {HEAD}, clean"),
            ),
        ),
        // Only the controller asks to land.
        note(
            14,
            26,
            sent(
                "note",
                "w1",
                "operator",
                7,
                Some(HEAD),
                &format!("Land: alpha#7 head {HEAD}"),
            ),
        ),
        // Written after the merge.
        note(15, 31, sent("assign", "controller", "w1", 5, None, "again")),
    ];
    Records {
        notes: notes.into_iter().collect(),
        turns: vec![
            turn("implementor", "w1", 5, false, 1, 2),
            turn("reviewer", "r1", 7, true, 10, 10),
        ],
        runs: [(BUILD.to_owned(), summary("pass", 10, Some(20)))].into(),
        ..Records::default()
    }
}

fn shown(timeline: &Timeline) -> Vec<(Stage, Option<DateTime<Utc>>, Option<i64>)> {
    timeline
        .stages
        .iter()
        .map(|line| (line.stage, line.at, line.gap_s.map(|s| s / 60)))
        .collect()
}

#[test]
fn every_stage_and_round_has_a_line_with_its_record_and_gap() {
    use Stage::*;
    let found = assemble(&settings(), &pull(), &records());
    let line = |stage, minute: u32, gap| (stage, Some(at(minute)), Some(gap));
    assert_eq!(
        shown(&found),
        [
            (IssueOpened, Some(at(0)), None),
            line(Assigned, 1, 1),
            line(ImplementorTurnStarted, 2, 1),
            line(PullRequestOpened, 3, 1),
            line(Ready, 4, 1),
            line(ReviewAsked, 5, 1),
            // The first review woke no recorded turn.
            (ReviewTurnStarted, None, None),
            line(Receipt, 6, 1),
            line(Ready, 7, 1),
            line(GateQueued, 8, 1),
            line(ReviewAsked, 9, 1),
            line(ReviewTurnStarted, 10, 1),
            line(GateStarted, 10, 0),
            line(Receipt, 12, 2),
            line(GateEnded, 20, 8),
            line(LandAsked, 25, 5),
            line(Merged, 30, 5),
        ]
    );
    let record = |stage| {
        let line = found.stages.iter().find(|l| l.stage == stage).unwrap();
        line.record.as_str()
    };
    assert_eq!(record(Assigned), "note 1 (to w1)");
    assert_eq!(record(Receipt), "note 4 (r1 findings)");
    assert_eq!(
        record(GateEnded),
        format!("build {BUILD} run record (pass)")
    );
    assert_eq!(record(Merged), "forge pull #7 merged_at");
    assert!(
        found
            .render()
            .starts_with("alpha#7 (task #5), changed lines: 12\n")
    );
}

#[test]
fn a_stage_with_no_record_is_unknown_and_nothing_is_estimated() {
    let pull = Pull {
        task_opened: None,
        signoff_required: true,
        ..pull()
    };
    let bare = Records {
        turns_unread: true,
        ..Records::default()
    };
    let found = assemble(&settings(), &pull, &bare);
    let known: Vec<_> = found.stages.iter().filter(|l| l.at.is_some()).collect();
    assert_eq!(
        known.iter().map(|l| l.stage).collect::<Vec<_>>(),
        [Stage::PullRequestOpened, Stage::Merged]
    );
    let stages: Vec<_> = found.stages.iter().map(|l| l.stage).collect();
    assert_eq!(stages, Stage::ALL);
    assert!(found.render().contains("sign-off                  unknown"));
    // A repository without a sign-off has no line for one.
    let none = assemble(&settings(), &self::pull(), &Records::default());
    assert!(none.stages.iter().all(|l| l.stage != Stage::SignOff));
}

#[test]
fn sign_offs_count_only_from_an_architect() {
    let mut records = records();
    for (seq, from) in [(20, "w1"), (21, "architect")] {
        records.notes.push(note(
            seq,
            14,
            sent(
                "note",
                from,
                "controller",
                7,
                Some(HEAD),
                &format!("[claude] (architect) Signoff: alpha#7 at {HEAD}"),
            ),
        ));
    }
    records.architects.insert(Seat::new("architect").unwrap());
    let found = assemble(&settings(), &pull(), &records);
    let signed: Vec<_> = found
        .stages
        .iter()
        .filter(|l| l.stage == Stage::SignOff)
        .map(|l| l.record.as_str())
        .collect();
    assert_eq!(signed, ["note 21 (architect)"]);
}

#[test]
fn a_trimmed_run_record_falls_back_to_the_builders_receipt() {
    let mut records = records();
    records.runs.clear();
    let lines = |records: &Records| {
        let found = assemble(&settings(), &pull(), records);
        found
            .stages
            .into_iter()
            .filter(|l| matches!(l.stage, Stage::GateStarted | Stage::GateEnded))
            .map(|l| (l.at, l.record))
            .collect::<Vec<_>>()
    };
    assert!(lines(&records).iter().all(|(at, _)| at.is_none()));
    records.notes.push(note(
        30,
        21,
        sent(
            "receipt",
            "builder-h",
            "controller",
            7,
            Some(HEAD),
            &serde_json::to_string(&summary("fail", 11, Some(21))).unwrap(),
        ),
    ));
    let from = format!("build {BUILD} receipt note 30 (fail)");
    assert_eq!(
        lines(&records),
        [(Some(at(11)), from.clone()), (Some(at(21)), from)]
    );
    // A queued run has not started, whatever stamp it carries.
    records
        .runs
        .insert(BUILD.into(), summary("queued", 8, None));
    assert!(lines(&records).iter().all(|(at, _)| at.is_none()));
}

/// A based job's summary: one step, chosen by path, that picked its tests from `paths`
/// changed paths (hgl-ai#1698), or one that ran in full.
fn run_of(id: &str, narrowed: bool) -> Summary {
    let mut run = summary("pass", 12, Some(14));
    run.id = id.to_owned();
    let mut step =
        hgl_ai_proto::build::StepSummary::new("test", hgl_ai_proto::build::StepStatus::Pass);
    if narrowed {
        step.selection = Some(hgl_ai_proto::build::StepSelection::Matched);
        step.changed_paths = Some(3);
    } else {
        step.selection = Some(hgl_ai_proto::build::StepSelection::Full);
    }
    run.steps = vec![step];
    run
}

/// A `build` note to the builder for job `id`, based on main; `extra` holds more job fields.
fn build_note(seq: u64, id: &str, extra: Value) -> StreamNote {
    let mut body: Value = serde_json::from_str(&job(id, 7, json!("main"))).unwrap();
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    note(
        seq,
        9,
        sent("build", "w1", "builder-h", 7, Some(HEAD), &body.to_string()),
    )
}

/// A record of a build that ran every step of its recipe, each in full.
fn every_step(id: &str) -> Summary {
    let mut run = run_of(id, false);
    let mut clippy =
        hgl_ai_proto::build::StepSummary::new("clippy", hgl_ai_proto::build::StepStatus::Pass);
    clippy.selection = Some(hgl_ai_proto::build::StepSelection::Full);
    run.steps.push(clippy);
    run
}

#[test]
fn an_interrupted_attempt_does_not_end_the_gate() {
    let mut records = Records::default();
    records
        .notes
        .push(build_note(40, BUILD, json!({"full": true})));
    records
        .runs
        .insert(BUILD.into(), summary("running", 10, Some(20)));
    let found = assemble(&settings(), &pull(), &records);
    let stamp = |stage| found.stages.iter().find(|l| l.stage == stage).unwrap().at;
    assert_eq!(stamp(Stage::GateStarted), Some(at(10)));
    assert_eq!(stamp(Stage::GateEnded), None);
}

fn gate_records(found: &Timeline) -> Vec<String> {
    found
        .stages
        .iter()
        .filter(|l| {
            matches!(
                l.stage,
                Stage::GateQueued | Stage::GateStarted | Stage::GateEnded
            )
        })
        .map(|l| l.record.clone())
        .collect()
}

#[test]
fn a_based_iteration_run_is_not_a_gate_beside_a_genuine_one() {
    const ITER: &str = "20261201-100900-000003";
    const SUBSET: &str = "20261201-100900-000006";
    let genuine = gate_records(&assemble(&settings(), &pull(), &records()));
    let mut records = records();
    records.notes.push(build_note(40, ITER, json!({})));
    records.runs.insert(ITER.into(), run_of(ITER, true));
    // A passed `--steps` subset ran each step it named in full, yet is no gate.
    records
        .notes
        .push(build_note(41, SUBSET, json!({"steps": ["test"]})));
    records.runs.insert(SUBSET.into(), run_of(SUBSET, false));
    let found = assemble(&settings(), &pull(), &records);
    let with = gate_records(&found);
    for id in [ITER, SUBSET] {
        assert!(with.iter().all(|r| !r.contains(id)), "{id}: {with:?}");
    }
    // The genuine gate still has its three lines, unchanged by the other runs.
    assert_eq!(with, genuine);
    assert!(with.iter().any(|r| r.contains(BUILD)), "{with:?}");
}

#[test]
fn a_pull_request_with_only_an_iteration_run_has_no_gate_stages() {
    const ITER: &str = "20261201-100900-000003";
    let mut records = Records::default();
    records.notes.push(build_note(40, ITER, json!({})));
    records.runs.insert(ITER.into(), run_of(ITER, true));
    let found = assemble(&settings(), &pull(), &records);
    for line in found.stages.iter().filter(|l| {
        matches!(
            l.stage,
            Stage::GateQueued | Stage::GateStarted | Stage::GateEnded
        )
    }) {
        assert!(line.at.is_none(), "{line:?}");
        assert!(!line.record.contains(ITER), "{line:?}");
    }
    // Trimmed away entirely, a based job with no verdict has nothing to show it was a gate.
    records.runs.clear();
    let found = assemble(&settings(), &pull(), &records);
    assert!(gate_records(&found).iter().all(|r| !r.contains(ITER)));
}

#[test]
fn a_record_that_ran_nothing_is_not_a_gate_beside_a_genuine_one() {
    const EMPTY_RUNNING: &str = "20261201-100900-000008";
    const EMPTY_NOT_RUN: &str = "20261201-100900-000009";
    const RUNNING: &str = "20261201-100900-00000a";
    let genuine = gate_records(&assemble(&settings(), &pull(), &records()));
    let mut records = records();
    // A build still running with no step listed, a checkout that failed before any step, and
    // one still running with a step started: each a job naming no steps, none a gate.
    let mut empty_running = summary("running", 12, None);
    empty_running.steps.clear();
    let mut empty_not_run = summary("not-run", 12, Some(12));
    empty_not_run.steps.clear();
    let running = summary("running", 12, None);
    for (seq, id, run) in [
        (40, EMPTY_RUNNING, empty_running),
        (41, EMPTY_NOT_RUN, empty_not_run),
        (42, RUNNING, running),
    ] {
        records.notes.push(build_note(seq, id, json!({})));
        records.runs.insert(
            id.into(),
            Summary {
                id: id.into(),
                ..run
            },
        );
    }
    let with = gate_records(&assemble(&settings(), &pull(), &records));
    for id in [EMPTY_RUNNING, EMPTY_NOT_RUN, RUNNING] {
        assert!(with.iter().all(|r| !r.contains(id)), "{id}: {with:?}");
    }
    assert_eq!(with, genuine);
}

#[test]
fn a_verdict_job_a_full_job_or_a_record_of_every_step_is_a_gate() {
    const VERDICT: &str = "20261201-100900-000004";
    const FULL: &str = "20261201-100900-000005";
    const EVERY: &str = "20261201-100900-000007";
    let mut records = Records::default();
    records
        .notes
        .push(build_note(40, VERDICT, json!({"verdict": "linux"})));
    records
        .notes
        .push(build_note(41, FULL, json!({"full": true})));
    records.notes.push(build_note(42, EVERY, json!({})));
    // The first two count whatever their record; the last, a based job naming no steps, by
    // its record of every step.
    records.runs.insert(VERDICT.into(), run_of(VERDICT, true));
    records.runs.insert(FULL.into(), run_of(FULL, true));
    records.runs.insert(EVERY.into(), every_step(EVERY));
    let found = assemble(&settings(), &pull(), &records);
    let shown = gate_records(&found);
    for id in [VERDICT, FULL, EVERY] {
        assert!(shown.iter().any(|r| r.contains(id)), "{id}: {shown:?}");
    }
}

#[test]
fn a_quiet_day_still_names_flaky_steps() {
    let mut report = day::report(at(0).date_naive(), "UTC", &[], vec![]);
    report.flaky_steps.push(hgl_ai_build_client::flakes::Rate {
        repo: "demo".into(),
        platform: hgl_ai_proto::build::Platform::Linux,
        step: "unit".into(),
        flakes: 2,
        runs: 20,
        move_to_integration: true,
    });
    assert!(
        report
            .render()
            .contains("demo linux `unit` 2/20 (10.00%) — move to the integration tier")
    );
    report.flake_notice = Some("Step flake rates unavailable.");
    let rendered = report.render();
    assert!(rendered.contains("Merged pull requests"));
    assert!(rendered.contains("Step flake rates unavailable."));
    assert!(!rendered.contains("move to the integration tier"));
}

#[test]
fn the_day_table_groups_by_size_and_names_the_slowest() {
    let timeline = |pr, lines, merged: u32| {
        let pull = Pull {
            number: pr,
            changed_lines: lines,
            merged: Some(at(merged)),
            ..pull()
        };
        assemble(&settings(), &pull, &Records::default())
    };
    let timelines = [
        timeline(1, Some(40), 13),
        timeline(2, Some(1), 23),
        timeline(3, Some(0), 63),
        timeline(4, Some(41), 603),
        timeline(5, None, 5),
    ];
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let report = day::report(day, "UTC", &timelines, vec!["alpha#9".into()]);
    assert_eq!((report.small, report.rest, report.unsized_pulls), (3, 1, 1));
    let row = |name: &str| report.rows.iter().find(|r| r.gap == name).unwrap();
    // Pull requests open at minute 3.
    let open = row("pull request open to merged");
    assert_eq!(
        (open.small.n, open.small.median_s, open.small.p90_s),
        (3, Some(20 * 60), Some(60 * 60))
    );
    assert_eq!(open.rest.median_s, Some(600 * 60));
    assert_eq!(row("Ready").small.n, 0);
    assert_eq!(
        report.slowest.iter().map(|s| s.pr).collect::<Vec<_>>(),
        [4, 3, 2]
    );
    let text = report.render();
    assert!(text.starts_with("### Landing times · 2026-12-01 (UTC)\n"));
    assert!(text.contains("Builder admission metrics unavailable."));
    assert!(text.contains("Without a line count: 1. Not readable: alpha#9."));
    assert!(text.contains("| pull request open to merged | 3 | 20m | 1.0h | 1 | 10.0h | 10.0h |"));
    assert!(text.contains("| Ready | 0 | unknown | unknown | 0 | unknown | unknown |"));
}

#[test]
fn the_task_comes_from_the_branch_and_the_day_from_the_landed_log() {
    assert_eq!(read::task_of_branch("codex/", "codex/q5-fix-it"), Some(5));
    assert_eq!(read::task_of_branch("codex/", "codex/829-test"), Some(829));
    assert_eq!(read::task_of_branch("codex/", "pins-compiler-1234"), None);
    assert_eq!(task_of_ready(&records().notes, "alpha", 7), Some(5));
    let body = "Does not close #1. Fixes other/repo#2.\nCloses #5.";
    assert_eq!(read::task_of_body("o/alpha", body), Some(5));
    assert_eq!(read::task_of_body("o/alpha", "Part of #5."), None);
    let log = "20261130T235959Z alpha #1 aa\n\
               20261201T120000Z Alpha #2 bb\t{}\n\
               20261201T120000Z alpha #2 bb\n\
               20261203T000000Z alpha #3 cc\n\
               20261201T120000Z unconfigured #4 dd\n";
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let near = read::landed_near(log, &["alpha".into()], day, |at| at.date_naive());
    assert_eq!(near, [("alpha".to_owned(), 1), ("alpha".to_owned(), 2)]);
}

#[test]
fn only_the_controllers_table_for_that_day_counts_as_carried() {
    let controller = settings().controller;
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let table = day::report(day, "UTC", &[], Vec::new()).render();
    let report = |sender: &Seat, body: &str| {
        let status =
            serde_json::from_value(json!({"v": 1, "sender": sender, "at": stamp(0), "body": body}));
        [(1, status.unwrap())]
    };
    let body = format!("Landed: one.\n\n{table}");
    assert!(read::carried(&report(&controller, &body), &controller, day));
    let other = Seat::new("coord").unwrap();
    assert!(!read::carried(&report(&other, &body), &controller, day));
    assert!(!read::carried(
        &report(&controller, &body),
        &controller,
        day.succ_opt().unwrap()
    ));
    assert!(!read::carried(
        &report(&controller, "Landed: one."),
        &controller,
        day
    ));
}

#[test]
fn daily_count_includes_host_oom_even_without_a_merged_pull() {
    let mut oom = summary("not-run", 1, Some(2));
    oom.builder_job = true;
    oom.reason = Some(hgl_ai_proto::build::HOST_OOM.into());
    oom.steps[0].admission_wait_ms = Some(25);
    let mut previous = oom.clone();
    previous.ended_at = Some("20261130T200000Z".into());
    let mut cap = summary("fail", 3, Some(4));
    cap.builder_job = true;
    cap.steps[0].admission_wait_ms = Some(75);
    let date = at(1).date_naive();
    let mut reused = oom.clone();
    reused.reused = Some(hgl_ai_proto::build::Reused {
        from: BUILD.into(),
        host: "h".into(),
        how: hgl_ai_proto::build::ReuseKind::Attached,
    });
    let mut samples = hgl_ai_build_client::store::AdmissionSamples::default();
    for run in [oom, previous, cap, reused] {
        samples.record(&run, |t| t.date_naive() == date);
    }
    let stats = samples.finish();
    assert_eq!(stats.host_oom, 1);
    assert_eq!(stats.median_admission_wait_ms, Some(50));
    let mut report = day::report(date, "UTC", &[], Vec::new());
    report.admission = Some(stats);
    let text = report.render();
    assert!(text.contains("host out of memory"));
    assert!(text.contains("Builder admission metrics are incomplete"));
    assert_eq!(
        serde_json::to_value(&report).unwrap()["admission"]["incomplete"],
        true
    );

    report.admission = Some(hgl_ai_build_client::store::AdmissionSamples::default().finish());
    assert!(
        report
            .render()
            .contains("Builder admission metrics are incomplete")
    );
}
