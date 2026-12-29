//! Real JetStream and the in-memory Forgejo transport. All periods are scripted.
use super::*;
use crate::coord::fleet_health::{BusHub, KEY_FLEET_HEALTH, check_now};
use crate::live_tests::{bus, hub};
use crate::testutil::forgejo::Fixture;
use hgl_ai_bus::scheduler::{BusSchedulerBackend, SchedulerEngine};
use hgl_ai_bus::timers::TimerStore;
use hgl_ai_config::Fleet;
use hgl_ai_proto::build::{ReceiptGeneration, StepStatus, StepSummary};
use hgl_ai_proto::timer::secs_to_stamp;

const DUE: i64 = 20_833 * DAY + 22 * 3600;
const RECIPE: &str = "repo = 'hgl-ai'
[[step]]
name = 'integration'
on = ['nightly']
run = 'true'
[[step]]
name = 'v3-integration'
on = ['nightly']
run = 'true'
";

async fn setup(b: &Bus) -> (Fixture, u64, [BuilderRecord; 2]) {
    setup_repos(b, &[REPO]).await
}

async fn setup_repos(b: &Bus, repos: &[&str]) -> (Fixture, u64, [BuilderRecord; 2]) {
    let mut fx = Fixture::new(repos);
    fx.api.set(|r| {
        r.main = "1".repeat(40);
        for (path, text) in [
            ("recipes/hgl-ai.toml", RECIPE),
            ("units/cap/Cargo.toml", ""),
            (
                "units/cap/src/lib.rs",
                "mod a {\n    #[test]\n    fn one() {}\n}\n",
            ),
        ] {
            r.file(&"1".repeat(40), path, text);
        }
    });
    let (_, rev) = store::recipe_put(b, RECIPE, None).await.unwrap();
    let lanes = PLATFORMS.map(|platform| {
        serde_json::from_value(serde_json::json!({
            "label": platform.as_str(), "inbox": format!("builder-{platform}"),
            "platform": platform, "executor": "local", "reachable": true, "state": "active",
            "slots": 1, "busy": 0, "updated_at": "20990101T000000Z"
        }))
        .unwrap()
    });
    for lane in &lanes {
        b.builder_put(lane).await.unwrap();
    }
    let config: hgl_ai_config::Config = toml::from_str(concat!(
        "host = 'fixture'\n",
        include_str!("../../../../../examples/hgl-fleet.toml")
    ))
    .unwrap();
    fx.s.nightly_repos = config.fleet.nightly_repos;
    let desired = config
        .scheduler
        .desired_schedules()
        .unwrap()
        .into_iter()
        .find(|entry| entry.name.as_str() == SCHEDULE_NIGHTLY)
        .unwrap();
    let store = TimerStore::try_acquire(b, "nightly-test:1").await.unwrap();
    let mut backend = BusSchedulerBackend::new(b, store);
    let mut engine = SchedulerEngine::new("nightly-test:1", vec![desired]);
    engine.step(&mut backend, DUE - 1).await.unwrap();
    assert_eq!(
        engine
            .step(&mut backend, DUE)
            .await
            .unwrap()
            .ticks_published,
        1
    );
    (fx, rev, lanes)
}

async fn check(b: &Bus, fx: &Fixture, at: i64) -> Vec<String> {
    let hub = BusHub {
        bus: b,
        settings: &fx.s,
        fleet: &Fleet::default(),
        turn_timeout: Duration::ZERO,
    };
    fx.run(check_now(&hub, at)).await.unwrap();
    b.read_page(std::slice::from_ref(&fx.s.controller), 1, 50)
        .await
        .unwrap()
        .0
        .into_iter()
        .map(|n| n.note.body)
        .collect()
}

#[tokio::test]
async fn nightly_restart_replays_only_the_unsent_request_and_pins_once() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, rev, lanes) = setup(&b).await;
    let batch = fx
        .run(async {
            Batch::pin(&b, &fx.s, REPO, DUE, Guard::new(Some(&b), None))
                .await
                .unwrap()
        })
        .await;
    assert_eq!(batch.recipe_rev, Some(rev));
    assert_eq!(batch.head, "1".repeat(40));
    batch.save(&b, 0).await.unwrap();
    assert!(batch.save(&b, 0).await.is_err());
    // Stop between the first publish and its checkpoint. Main, the recipe
    // and the advertised lanes all change before redelivery.
    let first = &batch.requests[0].job;
    let note = request::note(fx.s.coord_seat.clone(), &lanes[0], first).unwrap();
    let sent = b
        .send_with_id(&note, &format!("nightly-{}", first.id))
        .await
        .unwrap();
    fx.api.set(|r| r.main = "2".repeat(40));
    store::recipe_put(&b, &format!("{RECIPE}# changed"), None)
        .await
        .unwrap();
    b.builder_del(&lanes[1].label).await.unwrap();
    let restarted = bus(&h).await;
    let mut ticks = TickSubscriber::durable(&restarted, SCHEDULE_NIGHTLY, [SCHEDULE_NIGHTLY])
        .await
        .unwrap()
        .with_clock(hgl_ai_bus::ScriptedClock::new(DUE));
    fx.run(consume(&restarted, &fx.s, &mut ticks))
        .await
        .unwrap();
    assert!(
        Batch::load(&b, REPO, DUE)
            .await
            .unwrap()
            .unwrap()
            .0
            .requests[1]
            .delivery
            .is_some()
    );
    fx.run(round(&restarted, &fx.s, DUE + 60)).await.unwrap();
    let (saved, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    assert_eq!(saved.requests[0].delivery, Some(sent.seq));
    for (i, lane) in lanes.iter().enumerate() {
        let r = &saved.requests[i];
        assert_eq!(r.job, batch.requests[i].job);
        assert_eq!(r.job.recipe_rev, Some(rev));
        assert_eq!(r.job.head, batch.head);
        assert_eq!(r.job.worktree_trigger, Some(Trigger::Nightly));
        assert!(r.job.verdict_key(rev).is_none());
        let notes = b
            .read_page(std::slice::from_ref(&lane.inbox), 1, 10)
            .await
            .unwrap()
            .0;
        assert_eq!(notes.len(), 1);
        assert_eq!(r.delivery, Some(notes[0].seq));
        r.job.check(&notes[0].note).unwrap();
    }
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|c| c.path.ends_with("branches/main"))
            .count(),
        1
    );
}

#[tokio::test]
async fn nightly_failure_and_missing_result_each_alert_once() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, rev, lanes) = setup(&b).await;
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    let (batch, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    for (r, lane) in batch.requests.iter().zip(&lanes) {
        let mut run = request::queued(&r.job, lane);
        run.status = BuildStatus::Running;
        run.started_at = secs_to_stamp(DUE + 1);
        run.recipe_rev = Some(rev);
        store::run_put(&b, &run).await.unwrap();
        if lane.platform == Platform::Linux {
            run.status = BuildStatus::Fail;
            run.ended_at = Some(secs_to_stamp(DUE + 2));
            store::publish_job_receipt(
                &b,
                &lane.inbox,
                &r.job.reply_to,
                &run,
                &r.job,
                r.delivery.unwrap(),
            )
            .await
            .unwrap();
        }
    }
    let notes = check(&b, &fx, DUE + 3).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("linux: failed"));
    let (saved, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    assert_eq!(saved.requests[0].status, BuildStatus::Fail);
    assert_eq!(saved.requests[1].started_at, Some(secs_to_stamp(DUE + 1)));
    let notes = check(&b, &fx, DUE + DAY).await;
    assert_eq!(notes.len(), 2);
    assert!(notes[1].contains("macos: missing result"));
    assert_eq!(check(&b, &fx, DUE + DAY + 1).await, notes);

    let r = &batch.requests[1];
    let mut late = store::run_get(&b, &r.job.id).await.unwrap().unwrap();
    late.status = BuildStatus::Fail;
    late.ended_at = Some(secs_to_stamp(DUE + DAY + 2));
    store::publish_job_receipt(
        &b,
        &lanes[1].inbox,
        &r.job.reply_to,
        &late,
        &r.job,
        r.delivery.unwrap(),
    )
    .await
    .unwrap();
    let notes = check(&b, &fx, DUE + DAY + 3).await;
    assert_eq!(notes.len(), 3, "{notes:?}");
    assert!(notes[2].contains("macos: failed"));
    assert_eq!(check(&b, &fx, DUE + DAY + 4).await, notes);
}

#[tokio::test]
async fn a_pass_needs_its_own_delivery_and_a_queued_job_has_no_start() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, rev, lanes) = setup(&b).await;
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    let (batch, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    for (r, lane) in batch.requests.iter().zip(&lanes) {
        let mut run = request::queued(&r.job, lane);
        store::run_put(&b, &run).await.unwrap();
        run.recipe_rev = Some(rev);
        run.status = BuildStatus::Pass;
        run.started_at = secs_to_stamp(DUE + 1);
        run.ended_at = Some(secs_to_stamp(DUE + 2));
        // Only the first job owns this generation.
        store::publish_job_receipt(
            &b,
            &lane.inbox,
            &r.job.reply_to,
            &run,
            &r.job,
            batch.requests[0].delivery.unwrap(),
        )
        .await
        .unwrap();
    }
    let notes = check(&b, &fx, DUE + DAY).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("Priority: fleet-health fault"));
    assert!(notes[0].contains("macos: missing start"));
    let (saved, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    assert_eq!(saved.requests[0].status, BuildStatus::Pass);
    assert_eq!(saved.requests[1].status, BuildStatus::Queued);
    let r = &saved.requests[1];
    let mut late = request::queued(&r.job, &lanes[1]);
    late.status = BuildStatus::NotRun;
    store::publish_job_receipt(
        &b,
        &lanes[1].inbox,
        &r.job.reply_to,
        &late,
        &r.job,
        r.delivery.unwrap(),
    )
    .await
    .unwrap();
    let notes = check(&b, &fx, DUE + DAY + 1).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[1].contains("macos: not-run"));
    assert_eq!(check(&b, &fx, DUE + DAY + 2).await, notes);
}

#[tokio::test]
async fn nightly_ignores_ordinary_replies_and_reads_past_invalid_protected_replies() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, rev, lanes) = setup(&b).await;
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    let (batch, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    for (r, lane) in batch.requests.iter().zip(&lanes) {
        let mut run = request::queued(&r.job, lane);
        run.status = BuildStatus::Fail;
        run.recipe_rev = Some(rev);
        let to = &r.job.reply_to;
        let seq = r.delivery.unwrap();
        if lane.platform == Platform::Linux {
            store::publish_receipt(
                &b,
                &lane.inbox,
                to,
                &run,
                0,
                Some(ReceiptGeneration::Delivery(seq)),
            )
            .await
            .unwrap();
        } else {
            let mut note = hgl_ai_proto::Note::new(
                lane.inbox.clone(),
                to.clone(),
                hgl_ai_proto::Kind::Receipt,
                store::receipt_body(&run),
            );
            note.repo = Some(r.job.repo.clone());
            note.head = Some(r.job.head.clone());
            for i in 0..32 {
                b.send_builder_receipt(&note, &format!("invalid-{i}"))
                    .await
                    .unwrap();
            }
            store::publish_job_receipt(&b, &lane.inbox, to, &run, &r.job, seq)
                .await
                .unwrap();
        }
    }
    let notes = check(&b, &fx, DUE + 1).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("macos: failed"));
    let (saved, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    assert_eq!(saved.requests[0].status, BuildStatus::Queued);
}

#[tokio::test]
async fn nightly_skips_unwatched_repositories_and_rejects_cross_subject_duplicates() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (mut fx, _, lanes) = setup(&b).await;
    let batch = fx
        .run(async {
            Batch::pin(&b, &fx.s, REPO, DUE, Guard::new(Some(&b), None))
                .await
                .unwrap()
        })
        .await;
    batch.save(&b, 0).await.unwrap();
    fx.s.repos.clear();
    assert!(check(&b, &fx, DUE + 1).await.is_empty());
    assert!(check(&b, &fx, DUE + DAY).await.is_empty());
    assert_eq!(Batch::load(&b, REPO, DUE).await.unwrap().unwrap().0, batch);
    fx.s.repos.push(REPO.into());
    let job = &batch.requests[0].job;
    let other = request::note(fx.s.coord_seat.clone(), &lanes[1], job).unwrap();
    b.send_with_id(&other, &format!("nightly-{}", job.id))
        .await
        .unwrap();
    let err = fx.run(round(&b, &fx.s, DUE)).await.unwrap_err();
    assert!(err.to_string().contains("reconciliation"), "{err}");
    assert_eq!(Batch::load(&b, REPO, DUE).await.unwrap().unwrap().0, batch);
}

#[tokio::test]
async fn a_missing_nightly_lane_does_not_block_the_other_platform() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, _, lanes) = setup(&b).await;
    b.builder_del(&lanes[0].label).await.unwrap();
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    let (batch, _) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    assert_eq!(batch.requests[0].status, BuildStatus::NotRun);
    assert!(batch.requests[1].delivery.is_some());
    let notes = check(&b, &fx, DUE).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("linux: not-run"));
    assert!(notes[0].contains("no eligible builder"));
    assert_eq!(check(&b, &fx, DUE + 1).await, notes);
}

#[tokio::test]
async fn nightly_recipe_drift_is_not_run_and_missed_ticks_need_no_batch() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, _, lanes) = setup(&b).await;
    store::recipe_put(&b, &format!("{RECIPE}# drift"), None)
        .await
        .unwrap();
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    for lane in lanes {
        assert!(
            b.read_page(&[lane.inbox], 1, 10)
                .await
                .unwrap()
                .0
                .is_empty()
        );
    }
    let notes = check(&b, &fx, DUE).await;
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|n| n.contains("not-run")));
    // No scheduled ticks for two days and no intervening health check.
    let notes = check(&b, &fx, DUE + 3 * DAY).await;
    assert_eq!(notes.len(), 6, "{notes:?}");
    assert!(notes[2..].iter().all(|n| n.contains("missing start")));
    assert_eq!(check(&b, &fx, DUE + 3 * DAY + 1).await, notes);
}

#[tokio::test]
async fn adding_a_nightly_repo_skips_old_gaps_but_reports_its_first_missed_tick() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let repo = "hgl-compiler";
    let (mut fx, _, _) = setup_repos(&b, &[REPO, repo]).await;
    fx.s.nightly_repos.clear();
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    // The farm's queued jobs keep the original slot open. Enable the
    // compiler at noon a day later, after another farm-only slot.
    assert!(check(&b, &fx, DUE).await.is_empty());
    fx.s.nightly_repos.insert(repo.into());
    let noon = DUE + DAY + 10 * 3600;
    let notes = check(&b, &fx, noon).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes.iter().all(|n| n.contains(REPO)));

    // No compiler dispatch or intervening check. Its first expected slot
    // still goes overdue across a restart.
    let restarted = bus(&h).await;
    let notes = check(&restarted, &fx, DUE + 3 * DAY).await;
    let compiler: Vec<_> = notes.iter().filter(|n| n.contains(repo)).collect();
    assert_eq!(compiler.len(), 2, "{notes:?}");
    for platform in PLATFORMS {
        let slot = secs_to_stamp(DUE + 2 * DAY);
        assert!(
            compiler
                .iter()
                .any(|n| n.contains(&format!("{slot} {platform}: missing start")))
        );
    }
    assert_eq!(check(&restarted, &fx, DUE + 3 * DAY + 1).await, notes);
}

#[tokio::test]
async fn upgrading_preserves_announced_and_pending_farm_alerts() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, _, _) = setup(&b).await;
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    let (mut batch, revision) = Batch::load(&b, REPO, DUE).await.unwrap().unwrap();
    for request in &mut batch.requests {
        request.status = BuildStatus::Fail;
    }
    batch.save(&b, revision).await.unwrap();
    let old = serde_json::json!({
        "next": 2, "active": {
            format!("nightly:{DUE}:linux:failed"): {
                "note_id": "sent", "since": secs_to_stamp(DUE), "notified": true
            },
            format!("nightly:{DUE}:macos:failed"): {
                "note_id": "pending", "since": secs_to_stamp(DUE), "notified": false
            }
        }
    });
    b.state_put(KEY_FLEET_HEALTH, &old.to_string())
        .await
        .unwrap();
    let notes = check(&b, &fx, DUE + 1).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("macos: failed"));
    let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    let ledger: serde_json::Value = serde_json::from_str(&state.value).unwrap();
    assert_eq!(ledger["next"], 2);
    for (platform, id) in [("linux", "sent"), ("macos", "pending")] {
        let fault = &ledger["active"][format!("nightly:{REPO}:{DUE}:{platform}:failed")];
        assert_eq!(fault["note_id"], id);
        assert_eq!(fault["notified"], true);
    }
    assert_eq!(check(&b, &fx, DUE + 2).await, notes);
}

#[tokio::test]
async fn nightly_pins_each_watched_main_against_the_central_recipe_and_alerts_per_repo() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let repo = "hgl-compiler";
    let (fx, rev, lanes) = setup_repos(&b, &[REPO, repo]).await;
    let recipe = include_str!("../../../../../recipes/hgl-compiler.toml");
    let (_, other_rev) = store::recipe_put(&b, recipe, None).await.unwrap();
    fx.api.set(|r| {
        r.file(&"1".repeat(40), &format!("recipes/{repo}.toml"), recipe);
    });
    fx.api.repo(&fx.s.full(repo)).main = "2".repeat(40);
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    fx.api.repo(&fx.s.full(repo)).main = "3".repeat(40);
    fx.run(round(&b, &fx.s, DUE)).await.unwrap();
    for (name, head, revision) in [(REPO, "1", rev), (repo, "2", other_rev)] {
        let (batch, _) = Batch::load(&b, name, DUE).await.unwrap().unwrap();
        for (r, lane) in batch.requests.iter().zip(&lanes) {
            assert_eq!(r.job.repo, name);
            assert_eq!(r.job.head, head.repeat(40));
            assert_eq!(r.job.recipe_rev, Some(revision));
            assert_eq!(r.job.worktree_trigger, Some(Trigger::Nightly));
            let notes = b
                .read_page(std::slice::from_ref(&lane.inbox), 1, 10)
                .await
                .unwrap()
                .0;
            assert_eq!(notes.len(), 2);
            let delivery = notes.iter().find(|n| Some(n.seq) == r.delivery).unwrap();
            r.job.check(&delivery.note).unwrap();
        }
    }
    let notes = check(&b, &fx, DUE + DAY).await;
    assert_eq!(notes.len(), 4, "{notes:?}");
    for name in [REPO, repo] {
        for platform in PLATFORMS {
            assert!(
                notes
                    .iter()
                    .any(|n| n.contains(name) && n.contains(&format!("{platform}: missing start")))
            );
        }
    }
    assert_eq!(check(&b, &fx, DUE + DAY + 1).await, notes);
}

/// A made-up credential that the red build's tests printed.
const PRINTED: &str = "synthetic-credential";

/// A batch of one slot whose Linux build failed one test of a unit and whose macOS build
/// passed. The test printed lines that look like the gate's own.
async fn red(b: &Bus, fx: &Fixture, due: i64, rev: u64, lanes: &[BuilderRecord; 2]) -> String {
    fx.run(dispatch(b, &fx.s, due, std::iter::once(REPO)))
        .await
        .unwrap();
    let (batch, _) = Batch::load(b, REPO, due).await.unwrap().unwrap();
    for (r, lane) in batch.requests.iter().zip(lanes) {
        let mut run = request::queued(&r.job, lane);
        run.recipe_rev = Some(rev);
        run.started_at = secs_to_stamp(due + 1);
        run.ended_at = Some(secs_to_stamp(due + 2));
        run.status = BuildStatus::Pass;
        if lane.platform == Platform::Linux {
            run.status = BuildStatus::Fail;
            run.steps = vec![StepSummary::new("v3-integration", StepStatus::Fail)];
            run.errors = [
                "units/cap: test a::one".to_owned(),
                format!("password={PRINTED}"),
                format!("units/cap: test {PRINTED}"),
            ]
            .map(|message| {
                serde_json::from_value(serde_json::json!({
                    "step": "v3-integration", "message": message, "start": 0, "end": 1
                }))
                .unwrap()
            })
            .into();
            run.errors_total = 3;
        }
        let (to, seq) = (&r.job.reply_to, r.delivery.unwrap());
        store::publish_job_receipt(b, &lane.inbox, to, &run, &r.job, seq)
            .await
            .unwrap();
    }
    batch.requests[0].job.id.clone()
}

#[tokio::test]
async fn a_red_nightly_opens_one_issue_and_the_next_one_adds_to_it() {
    let h = hub().unwrap();
    let b = bus(&h).await;
    let (fx, rev, lanes) = setup(&b).await;
    let issues = || fx.api.set(|r| r.issues.keys().copied().collect::<Vec<_>>());
    let first = red(&b, &fx, DUE, rev, &lanes).await;
    // The forge is on hold: the alert goes out, and the issue waits for a later check.
    b.state_put("hold", "test").await.unwrap();
    assert_eq!(check(&b, &fx, DUE + 3).await.len(), 1);
    assert!(issues().is_empty());
    b.state_del("hold").await.unwrap();
    for at in [4, 5] {
        check(&b, &fx, DUE + at).await;
        assert_eq!(issues().len(), 1);
    }
    let n = issues()[0];
    fx.api.set(|r| {
        let issue = r.issue(n);
        assert!(issue.body.contains(&first), "{}", issue.body);
        assert!(
            issue
                .body
                .contains("- `v3-integration`: `units/cap: test a::one`"),
            "{}",
            issue.body
        );
        assert!(issue.body.contains("- and 2 more in the logs\n"));
        assert!(!issue.body.contains(PRINTED), "{}", issue.body);
        assert!(issue.comments.is_empty());
    });
    // The next red nightly: one comment. A write whose record was lost adds none.
    let second = red(&b, &fx, DUE + DAY, rev, &lanes).await;
    check(&b, &fx, DUE + DAY + 3).await;
    let (mut batch, revision) = Batch::load(&b, REPO, DUE + DAY).await.unwrap().unwrap();
    assert!(batch.requests[0].on_issue && !batch.requests[1].on_issue);
    batch.requests[0].on_issue = false;
    batch.save(&b, revision).await.unwrap();
    check(&b, &fx, DUE + DAY + 4).await;
    fx.api.set(|r| {
        assert_eq!(r.issue(n).comments.len(), 1);
        let body = r.issue(n).comments[0]["body"].as_str().unwrap().to_owned();
        assert!(body.contains(&second), "{body}");
        assert!(body.contains("- `v3-integration`: `units/cap: test a::one`"));
        assert!(!body.contains(PRINTED), "{body}");
        r.issue(n).closed = true;
    });
    // A closed issue is left alone.
    red(&b, &fx, DUE + 2 * DAY, rev, &lanes).await;
    check(&b, &fx, DUE + 2 * DAY + 3).await;
    assert_eq!(issues().len(), 2);
    fx.api.set(|r| assert_eq!(r.issue(n).comments.len(), 1));
}
