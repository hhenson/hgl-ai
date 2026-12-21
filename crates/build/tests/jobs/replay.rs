use super::*;
use hgl_ai_proto::build::{StepStatus, StepSummary, Summary};

fn save_requeued(r: &Rig, job: &BuildJob, first: &Summary, seq: u64) {
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(job).unwrap()).unwrap();
    std::fs::write(dir.join("requeued"), []).unwrap();
    let mut local = serde_json::to_value(first).unwrap();
    local["delivery"] = seq.into();
    std::fs::write(dir.join("status.json"), local.to_string()).unwrap();
}

async fn interrupted_failure(r: &Rig, job: &BuildJob) -> hgl_ai_bus::Delivery {
    r.send(job).await;
    let delivery = take_as_former(r, &job.id).await;
    let mut first = hgl_ai_build::request::queued(job, &r.lane.record());
    first.status = BuildStatus::Running;
    first.attempt = Some(1);
    first
        .steps
        .push(StepSummary::new("earlier", StepStatus::Fail));
    save_requeued(r, job, &first, delivery.seq);
    delivery
}

fn assert_new_attempt(result: &Summary) {
    assert_eq!(result.attempt, Some(2));
    assert!(result.steps.is_empty());
    assert_eq!(
        result.previous_attempts[0].steps[0].status,
        StepStatus::Fail
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_redelivered_follower_keeps_prior_failures_out_of_its_result() {
    redelivered_follower(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requeuing_a_redelivered_follower_keeps_the_new_claim() {
    redelivered_follower(false).await;
}

async fn redelivered_follower(cancel: bool) {
    let Some(mut r) = Rig::start_with(Opts {
        dedupe: true,
        concurrency: Some(1),
        ..Opts::default()
    })
    .await
    else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let leader = step_job(&r, "20261219-090002-cccccc", "long");
    r.send(&leader).await;
    let earlier = take_as_former(&r, &leader.id).await;
    let follower = step_job(&r, "20261219-090003-dddddd", "long");
    let delivery = interrupted_failure(&r, &follower).await;

    let mut builder = r
        .watch_current(
            hgl_ai_proto::KV_HOSTS,
            &hgl_ai_proto::build::builder_key("lab1"),
        )
        .await;
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    builder
        .builder("the lane's tools are probed", |b| {
            b.toolchains.contains_key("git").then_some(())
        })
        .await;
    earlier.nak(Duration::ZERO).await.unwrap();
    delivery.nak(Duration::ZERO).await.unwrap();
    r.started("go", &leader).await;
    // Admission has published the new claim but checkout has not yet replaced status.json.
    r.watch_run(&follower.id)
        .await
        .run("the repeat attaches", |s| {
            (s.reason.as_ref() == Some(&format!("attached to build {} on lab1", leader.id)))
                .then_some(())
        })
        .await;
    if cancel {
        store::cancel(&r.bus, &follower.id, Some("cancelled by w1"), |_| true)
            .await
            .unwrap();
        let result = r.receipt(&follower.id).await;
        r.release("go");
        assert_eq!(r.receipt(&leader.id).await.status, BuildStatus::Pass);
        r.halt().await;
        assert_eq!(result.status, BuildStatus::Stopped);
        assert_new_attempt(&result);
    } else {
        r.halt().await;
        let queued = store::run_get(&r.bus, &follower.id).await.unwrap().unwrap();
        assert_eq!(queued.status, BuildStatus::Queued);
        assert_eq!(queued.reason.as_deref(), Some("waiting for readmission"));
        assert_new_attempt(&queued);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn returning_to_the_first_builder_keeps_its_log_outside_the_hub_window() {
    use hgl_ai_build::request;
    let Some(mut r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let job = step_job(&r, "20261219-090009-abcdef", "quick");
    let here = r.lane.record();
    let mut first = request::queued(&job, &here);
    first.status = BuildStatus::Running;
    first.attempt = Some(1);
    let dir = r.lane.logs.join(&job.id);
    let mut failed = StepSummary::new("quick", StepStatus::Fail);
    failed.log = Some(dir.join("quick.log").display().to_string());
    first.steps.push(failed);
    r.send_to(&job, "builder-lab2").await;
    let through = r.last_seq("builder-lab2").await.unwrap();
    save_requeued(&r, &job, &first, through);
    std::fs::write(dir.join("quick.log"), b"original").unwrap();
    let mut away = here.clone();
    away.label = "lab2".into();
    let mut second = request::handoff(&job, &away, &first);
    second.status = BuildStatus::Running;
    let mut third = request::handoff(&job, &away, &second);
    third.status = BuildStatus::Running;
    let returned = request::handoff(&job, &here, &third);
    assert_eq!(returned.previous_attempts[0].number, 2);
    let movement = request::BuildMove {
        through,
        job: job.clone(),
        from: Some(away.label),
        to: Some(here.label),
    };
    r.bus
        .state_put(
            &request::move_key(&job.id),
            &serde_json::to_string(&movement).unwrap(),
        )
        .await
        .unwrap();
    store::run_put(&r.bus, &returned).await.unwrap();
    r.send(&job).await;
    let result = r.receipt(&job.id).await;
    assert_eq!(result.attempt, Some(4));
    assert_eq!(result.status, BuildStatus::Pass);
    assert_eq!(result.previous_attempts[0].number, 2);
    assert_eq!(
        log_read(&r, &result, "attempt-1/quick", None)
            .await
            .unwrap(),
        b"original"
    );
    r.halt().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn source_log_server_prefers_the_matching_drained_checkpoint_after_handoff() {
    use hgl_ai_build::request;
    let Some(r) = Rig::start().await else {
        return;
    };
    let job = step_job(&r, "20261219-090010-abcdef", "quick");
    let dir = r.lane.logs.join(&job.id);
    let mut empty = request::queued(&job, &r.lane.record());
    empty.status = BuildStatus::Running;
    empty.attempt = Some(1);
    save_requeued(&r, &job, &empty, 7);
    let mut drained = empty.clone();
    drained.ended_at = Some("20261219T090100Z".into());
    let mut step = StepSummary::new("quick", StepStatus::Stopped);
    step.log = Some(dir.join("quick.log").display().to_string());
    drained.steps.push(step);
    std::fs::write(dir.join("quick.log"), b"drained").unwrap();
    let mut checkpoint = serde_json::to_value(&drained).unwrap();
    checkpoint["delivery"] = 7.into();
    std::fs::write(dir.join("interrupted.json"), checkpoint.to_string()).unwrap();
    let mut peer = r.lane.record();
    peer.label = "lab2".into();
    let moved = request::handoff(&job, &peer, &drained);
    store::run_put(&r.bus, &moved).await.unwrap();
    assert_eq!(
        log_read(&r, &moved, "attempt-1/quick", None).await.unwrap(),
        b"drained"
    );
    save_requeued(&r, &job, &empty, 8);
    assert!(log_read(&r, &moved, "quick", None).await.is_err());
    empty.attempt = Some(2);
    save_requeued(&r, &job, &empty, 7);
    assert!(log_read(&r, &moved, "quick", None).await.is_err());
    empty.attempt = Some(1);
    empty.status = BuildStatus::Pass;
    save_requeued(&r, &job, &empty, 7);
    assert!(log_read(&r, &moved, "quick", None).await.is_err());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_moved_job_keeps_log_ownership_without_inheriting_a_failure() {
    use hgl_ai_build::{log, request};
    let Some(mut r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let job = step_job(&r, "20261219-090008-abcdef", "quick");
    r.send_to(&job, "builder-lab2").await;
    let movement = request::BuildMove {
        through: r.last_seq("builder-lab2").await.unwrap(),
        job: job.clone(),
        from: Some("lab2".into()),
        to: Some(r.lane.label.clone()),
    };
    r.bus
        .state_put(
            &request::move_key(&job.id),
            &serde_json::to_string(&movement).unwrap(),
        )
        .await
        .unwrap();
    let dest = r.lane.record();
    let mut source = request::queued(&job, &dest);
    source.host = "lab2".into();
    source.status = BuildStatus::Running;
    source.attempt = Some(1);
    source
        .steps
        .push(StepSummary::new("prior", StepStatus::Fail));
    source.errors_total = 1;
    let moved = request::handoff(&job, &dest, &source);
    store::run_put(&r.bus, &moved).await.unwrap();
    r.send(&job).await;
    let result = r.receipt(&job.id).await;
    r.halt().await;
    assert_eq!(result.status, BuildStatus::Pass);
    assert_eq!(result.attempt, Some(2));
    assert_eq!(result.errors_total, 0);
    assert_eq!(
        result.previous_attempts[0].steps[0].status,
        StepStatus::Fail
    );
    assert_eq!(log::owner(&result, Some("attempt-1/prior")), "lab2");
    assert_eq!(log::owner(&result, Some("quick")), "lab1");
    assert!(
        r.lane
            .logs
            .join(&job.id)
            .join("attempt-2/quick.log")
            .is_file()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_refusal_keeps_the_drained_attempt_and_its_log() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let job = step_job(&r, "20261219-090006-abcdef", "long");
    r.send(&job).await;
    r.started("go", &job).await;
    r.halt().await;
    store::cancel_queued(&r.bus, &job.id).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    let result = r.receipt(&job.id).await;
    r.halt().await;
    assert_eq!(result.status, BuildStatus::NotRun);
    assert_eq!(result.reason.as_deref(), Some(store::CANCELLED));
    assert_eq!(result.attempt, Some(1));
    assert_eq!(result.steps[0].status, StepStatus::Stopped);
    let dir = r.lane.logs.join(&job.id);
    let local = store::read_status(&dir).unwrap();
    hgl_ai_build::log::read(&dir, &local, Some("long"), None).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_last_status_write_does_not_lose_drained_steps() {
    checkpoint_failure(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_status_does_not_restart_in_the_original_log_directory() {
    checkpoint_failure(false).await;
}

async fn checkpoint_failure(block_write: bool) {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let job = step_job(&r, "20261219-090007-abcdef", "long");
    r.send(&job).await;
    r.started("go", &job).await;
    let dir = r.lane.logs.join(&job.id);
    let tmp = dir.join("status.json.tmp");
    if block_write {
        std::fs::create_dir(&tmp).unwrap();
    }
    r.halt().await;
    if block_write {
        std::fs::remove_dir(tmp).unwrap();
    } else {
        std::fs::write(dir.join("status.json"), b"{").unwrap();
    }
    std::fs::write(dir.join("long.log"), b"original").unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    r.started("go", &job).await;
    r.release("go");
    let result = r.receipt(&job.id).await;
    r.halt().await;
    assert_eq!(result.status, BuildStatus::Pass);
    assert_eq!(result.attempt, Some(2));
    let first = &result.previous_attempts[0];
    assert_eq!(first.steps[0].status, StepStatus::Stopped);
    assert!(first.steps[0].exit.is_some());
    assert_eq!(std::fs::read(dir.join("long.log")).unwrap(), b"original");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_checkpoints_the_drained_attempt_before_requeue() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let job = step_job(&r, "20261219-090004-eeeeee", "long");
    r.send(&job).await;
    r.started("go", &job).await;
    r.halt().await;
    let queued = store::run_get(&r.bus, &job.id).await.unwrap().unwrap();
    assert_eq!(queued.status, BuildStatus::Queued);
    let local = store::read_status(&r.lane.logs.join(&job.id)).unwrap();
    assert_eq!(local.status, BuildStatus::Running);
    assert!(local.ended_at.is_some());
    assert_eq!(local.steps[0].status, StepStatus::Stopped);
    assert_eq!(
        hgl_ai_build_client::summary::bounded(&local).steps,
        queued.steps
    );
    assert_eq!(local.wall_ms, queued.wall_ms);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_after_a_lost_claim_reply_keeps_the_new_attempt() {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let job = step_job(&r, "20261219-090005-ffffff", "long");
    let delivery = interrupted_failure(&r, &job).await;
    let mut claim = hgl_ai_build::request::queued(&job, &r.lane.record());
    claim.status = BuildStatus::Running;
    claim.attempt = Some(2);
    store::claim_running(&r.bus, &claim, 0, delivery.seq)
        .await
        .unwrap();
    store::cancel(&r.bus, &job.id, Some("cancelled by w1"), |_| true)
        .await
        .unwrap();
    delivery.nak(Duration::ZERO).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    let result = r.receipt(&job.id).await;
    r.halt().await;
    assert_eq!(result.status, BuildStatus::Stopped);
    assert_new_attempt(&result);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redelivery_recovers_local_steps_and_fences_a_delayed_progress_put() {
    use hgl_ai_proto::build::run_key;
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let job = step_job(&r, "20261219-090001-ababab", "long");
    r.send(&job).await;
    let delivery = take_as_former(&r, &job.id).await;
    let seq = delivery.seq;
    let mut first = hgl_ai_build::request::queued(&job, &r.lane.record());
    first.status = BuildStatus::Running;
    first.attempt = Some(1);
    assert!(
        store::run_put_claimed(&r.bus, &first, &job, seq)
            .await
            .unwrap()
    );

    // Only the local write landed when the old builder handed back the job.
    first
        .steps
        .push(StepSummary::new("earlier", StepStatus::Stopped));
    save_requeued(&r, &job, &first, seq);
    delivery.nak(Duration::ZERO).await.unwrap();

    // Race the previous writer against a new claim on the same delivery.
    let key = run_key(&job.id);
    let pause = r.bus.pause_write_fixture(&key, 0);
    let restart = async {
        pause.wait().await;
        let (stop, svc) = r.second();
        r.started("go", &job).await;
        let next = store::run_get(&r.bus, &job.id).await.unwrap().unwrap();
        assert_eq!(next.attempt, Some(2));
        assert_eq!(next.previous_attempts[0].steps[0].name, "earlier");
        pause.wait().await;
        (stop, svc)
    };
    let (late, (stop, svc)) =
        tokio::join!(store::run_put_claimed(&r.bus, &first, &job, seq), restart,);
    assert!(!late.unwrap());
    r.stop = stop;
    r.svc = Some(svc);
    r.release("go");
    let result = r.receipt(&job.id).await;
    r.halt().await;
    assert_eq!(result.status, BuildStatus::Pass);
    assert_eq!(result.attempt, Some(2));
    assert_eq!(result.previous_attempts.len(), 1);
    assert_eq!(
        result.previous_attempts[0].steps[0].status,
        StepStatus::Stopped
    );
    assert_eq!(store::run_get(&r.bus, &job.id).await.unwrap(), Some(result));
}

/// Stop during publication, lose the former builder's logs and restart with
/// another build already in the inbox. Its receipt is the settlement barrier.
async fn restart(trim: bool, replied: bool) {
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let mut job = step_job(&r, "20261212-150001-aaaaaa", "quick");
    let notify = Seat::new("w5").unwrap();
    job.notify = Some(notify.clone());
    let younger = step_job(&r, "20261212-150002-bbbbbb", "quick");
    r.send(&job).await;
    let d = take_as_former(&r, &job.id).await;
    let generation = store::ReceiptGeneration::Delivery(d.seq);
    let mut result = hgl_ai_build::request::queued(&job, &r.lane.record());
    result.status = BuildStatus::Fail;
    result.reason = Some("original failure".into());
    let key = format!("completion.pending.{}", d.seq);
    if !trim {
        // Crash after the terminal run and first receipt, before retiring
        // the staged copy or acknowledging the delivery.
        let mut run = result.clone();
        run.status = BuildStatus::Running;
        run.reason = None;
        assert!(
            store::run_put_claimed(&r.bus, &run, &job, d.seq)
                .await
                .unwrap()
        );
        store::begin_publication(&r.bus, &job, d.seq, &result, false)
            .await
            .unwrap();
        assert!(r.bus.build_get(&key).await.unwrap().is_some());
        assert!(
            store::run_put_claimed(&r.bus, &result, &job, d.seq)
                .await
                .unwrap()
        );
    } else {
        store::run_put(&r.bus, &result).await.unwrap();
    }
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    store::write_final(&dir, &result).unwrap();
    if replied {
        store::publish_receipt(
            &r.bus,
            &r.lane.inbox,
            &job.reply_to,
            &result,
            job.issue,
            Some(generation),
        )
        .await
        .unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
    if trim {
        assert_eq!(store::trim(&r.bus, 0).await.unwrap(), 1);
    }
    r.send(&younger).await;
    d.nak(Duration::ZERO).await.unwrap();
    let (_, tx, svc) = lane_holding(&r, 2);
    assert_eq!(r.receipt(&younger.id).await.status, BuildStatus::Pass);
    tx.send(true).unwrap();
    svc.await.unwrap().unwrap();

    assert_eq!(marks(&r), [format!("quick {}", younger.id)]);
    assert!(r.bus.build_get(&key).await.unwrap().is_none());
    assert!(!dir.exists());
    assert_eq!(r.inbox_counts().await.0, 0);
    assert_eq!(
        store::run_get(&r.bus, &job.id).await.unwrap(),
        (!trim).then_some(result.clone())
    );
    let loss = r.bus.build_get("completion.loss.lab1").await.unwrap();
    assert_eq!(loss.is_none(), replied);
    if let Some(entry) = loss {
        let loss: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
        assert_eq!(loss["delivery"], d.seq);
        assert_eq!(loss["reason"], "no saved result or matching receipt");
    }
    for to in [&job.reply_to, &notify] {
        let (notes, _) = r
            .bus
            .read_subjects_page(vec![to.subject(), to.builder_subject()], d.seq, 10, None)
            .await
            .unwrap();
        assert_eq!(notes.len(), usize::from(replied), "receipts for {to}");
        if !replied {
            continue;
        }
        assert_eq!(notes[0].msg_id, Some(generation.message_id(to)));
        assert_eq!(notes[0].note.sender, r.lane.inbox);
        assert_eq!(
            store::parse_receipt(&notes[0].note, &job.id).unwrap(),
            result
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_logs_with_a_final_run() {
    restart(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_logs_with_a_trimmed_run() {
    restart(true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trimmed_run_without_either_receipt_records_loss_without_execution() {
    restart(true, false).await;
}

async fn refused_recipient(deny_reply: bool) {
    let id = "20261212-150003-cccccc";
    let reply = reply_seat(id).unwrap();
    let notify = Seat::new("w5").unwrap();
    let (denied, other) = if deny_reply {
        (&reply, &notify)
    } else {
        (&notify, &reply)
    };
    let hub = hgl_ai_test_hub::HubOptions::flags()
        .conf_snippet(
            r#"
            no_auth_user: builder
            authorization {
                users: [{ user: builder, permissions: { publish: { deny: ["DENIED"] } } }]
            }
        "#
            .replace("DENIED", &denied.subject()),
        )
        .require(true)
        .start();
    let mut r = Rig::start_on(Opts::default(), Nats(hub, String::new()))
        .await
        .unwrap();
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let mut job = step_job(&r, id, "quick");
    job.notify = Some(notify.clone());
    let younger = step_job(&r, "20261212-150004-dddddd", "quick");
    r.send(&job).await;
    let d = take_as_former(&r, &job.id).await;
    let mut result = hgl_ai_build::request::queued(&job, &r.lane.record());
    result.status = BuildStatus::Pass;
    store::run_put(&r.bus, &result).await.unwrap();
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    std::fs::write(dir.join("publishing"), b"").unwrap();
    store::write_final(&dir, &result).unwrap();
    r.send(&younger).await;
    d.nak(Duration::ZERO).await.unwrap();
    let (_, tx, svc) = lane_holding(&r, 2);
    assert_eq!(r.receipt(&younger.id).await.status, BuildStatus::Pass);
    tx.send(true).unwrap();
    svc.await.unwrap().unwrap();

    let entry = r
        .bus
        .build_get("completion.loss.lab1")
        .await
        .unwrap()
        .unwrap();
    let loss: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
    assert_eq!(loss["id"], job.id);
    assert_eq!(loss["delivery"], d.seq);
    assert_eq!(loss["delivered"], 2);
    assert_eq!(loss["reason"], format!("receipt for {denied} failed"));
    assert_eq!(r.inbox_counts().await.0, 0);
    assert!(!dir.join("publishing").exists());
    assert_eq!(marks(&r), [format!("quick {}", younger.id)]);
    assert_eq!(r.last_seq(denied.as_str()).await, None);
    let msg_id = store::ReceiptGeneration::Delivery(d.seq).message_id(other);
    let copy = r
        .bus
        .retained_note(Some(other), d.seq, &msg_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store::parse_receipt(&copy.note, id).unwrap(), result);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_notification_terminates_a_saved_replay_and_records_the_loss() {
    refused_recipient(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_reply_still_delivers_the_notification() {
    refused_recipient(true).await;
}

async fn failed_save(block_marker: bool) {
    use hgl_ai_proto::build::{BuildCompletion, completion_delivery_key};
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let mut job = r.job("20261212-150005-eeeeee", &r.heads[0]);
    job.notify = Some(Seat::new("w5").unwrap());
    let dir = r.lane.logs.join(&job.id);
    // Fail the atomic summary write without interfering with step logs.
    std::fs::create_dir_all(dir.join("summary.json.tmp")).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    if block_marker {
        std::fs::create_dir(dir.join("publishing")).unwrap();
    }
    r.send(&job).await;
    let delivery = take_as_former(&r, &job.id).await;
    let seq = delivery.seq;
    let pause = r.bus.pause_write_fixture(&completion_delivery_key(seq), 0);
    delivery.nak(Duration::ZERO).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    // With no local summary, refusing a stop already owes a durable answer
    // even though the completion write is still in flight.
    pause.wait().await;
    let candidate = r.bus.build_get(&format!("completion.pending.{seq}")).await;
    let late = store::cancel(&r.bus, &job.id, Some("cancelled by w1"), |_| true).await;
    pause.wait().await;
    assert!(late.unwrap_err().to_string().contains("already ended"));
    let candidate: BuildCompletion =
        serde_json::from_slice(&candidate.unwrap().unwrap().value).unwrap();
    assert_eq!(candidate.delivery, seq);
    assert_eq!(candidate.job, job);
    assert_eq!(candidate.summary.status, BuildStatus::Pass);
    assert_eq!(r.receipt(&job.id).await.status, BuildStatus::Pass);
    r.halt().await;
    assert!(
        r.bus
            .build_get(&format!("completion.pending.{seq}"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(r.last_seq("w5").await.is_some());
    assert_eq!(r.inbox_counts().await.0, 0);
    assert!(dir.is_dir());
    assert!(!dir.join(store::SUMMARY_FILE).exists());
    service::prune_logs(&r.lane.logs, 0);
    assert!(!dir.exists(), "settled logs without a summary must age out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_summary_save_still_publishes_and_releases_the_logs() {
    failed_save(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publication_from_memory_needs_neither_marker_nor_summary() {
    failed_save(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handoff_during_publication_retires_the_old_delivery() {
    use hgl_ai_build::request::{BuildMove, move_key};
    let Some(mut r) = Rig::start().await else {
        return;
    };
    let mut job = r.job("20261212-150006-ffffff", &r.heads[0]);
    job.notify = Some(Seat::new("w5").unwrap());
    let pause = r.bus.pause_write_fixture(&job.reply_to.subject(), 0);
    r.send(&job).await;
    pause.wait().await;
    let marker = r.lane.logs.join(&job.id).join("publishing");
    let movement = BuildMove {
        through: u64::from_be_bytes(std::fs::read(&marker).unwrap().try_into().unwrap()),
        job: job.clone(),
        from: Some("lab1".into()),
        to: Some("lab2".into()),
    };
    r.bus
        .state_put(
            &move_key(&job.id),
            &serde_json::to_string(&movement).unwrap(),
        )
        .await
        .unwrap();
    pause.wait().await;
    assert_eq!(r.receipt(&job.id).await.status, BuildStatus::Pass);
    r.halt().await;
    assert_eq!(r.inbox_counts().await.0, 0);
    assert!(!marker.exists());
    assert_eq!(r.last_seq("w5").await, None);
    assert!(
        r.bus
            .build_get("completion.loss.lab1")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_stop_beats_a_stale_saved_pass_on_replay() {
    replay_stale_pass(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_stop_beats_a_stale_saved_pass_after_run_trimming() {
    replay_stale_pass(true).await;
}

async fn replay_stale_pass(trim: bool) {
    use hgl_ai_proto::build::{StepStatus, StepSummary, VerdictValue, VerdictWord};
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let job = gate_job(&r, "20261213-080008-aaaaaa", &r.heads[1], mine());
    send_pr(&r, &job).await;
    let d = take_as_former(&r, &job.id).await;
    let mut run = hgl_ai_build::request::queued(&job, &r.lane.record());
    run.status = BuildStatus::Running;
    run.recipe_rev = Some(recipe_rev(&r).await);
    run.base_sha = job.base.clone();
    run.checkout_sha = Some(job.head.clone());
    run.tree = Some("a".repeat(40));
    assert!(
        store::run_put_claimed(&r.bus, &run, &job, d.seq)
            .await
            .unwrap()
    );

    // The last step passed and finish saved it before checking for a stop.
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    run.status = BuildStatus::Pass;
    run.ended_at = Some("20261213T080009Z".into());
    run.steps.push(StepSummary::new("check", StepStatus::Pass));
    store::write_final(&dir, &run).unwrap();
    let reason = "cancelled by w1";
    store::cancel(&r.bus, &job.id, Some(reason), |_| true)
        .await
        .unwrap();
    let stopped = store::begin_publication(&r.bus, &job, d.seq, &run, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, BuildStatus::Stopped);
    assert_eq!(stopped.reason.as_deref(), Some(reason));
    std::fs::create_dir(dir.join("summary.json.tmp")).unwrap();
    assert!(store::write_final(&dir, &stopped).is_err());
    assert!(
        store::verdict_put_claimed(&r.bus, &job, &stopped, None, d.seq)
            .await
            .unwrap()
    );
    assert!(
        store::run_put_claimed(&r.bus, &stopped, &job, d.seq)
            .await
            .unwrap()
    );
    if trim {
        assert_eq!(store::trim(&r.bus, 0).await.unwrap(), 1);
    }

    // On the same restart exercise a second gate with only a provisional
    // hub result. An operator stale stop must leave the accepted cancel intact.
    let pending = if trim {
        None
    } else {
        Some(cancel_staged_gate(&r, &run).await)
    };

    // Restart before the receipt and ack, with only the stale pass on disk.
    std::fs::remove_dir(dir.join("summary.json.tmp")).unwrap();
    d.nak(Duration::ZERO).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    let receipt = r.receipt(&job.id).await;
    if let Some((gate, expected)) = pending {
        assert_eq!(r.receipt(&gate.id).await, expected);
        let key = gate.verdict_key(expected.recipe_rev.unwrap()).unwrap();
        let raw = r.bus.state_get(&key).await.unwrap().unwrap();
        let published = VerdictValue::parse(&raw.value).unwrap();
        assert_eq!(published.word, VerdictWord::NotRun);
        assert_eq!(published.reason, expected.reason);
        assert_eq!(
            store::run_get(&r.bus, &gate.id).await.unwrap(),
            Some(expected)
        );
    }
    r.halt().await;
    let (_, raw) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    let verdict = VerdictValue::parse(&raw.unwrap()).unwrap();
    assert_eq!(verdict.word, VerdictWord::NotRun);
    assert_eq!(verdict.reason, stopped.reason);
    assert_eq!(receipt, stopped);
    assert_eq!(store::read_status(&dir), Some(stopped));
}

async fn cancel_staged_gate(r: &Rig, pass: &Summary) -> (BuildJob, Summary) {
    let mut job = gate_job(r, "20261213-080009-bbbbbb", &r.heads[1], mine());
    job.issue = 8;
    send_pr(r, &job).await;
    let delivery = take_as_former(r, &job.id).await;
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    let mut running = hgl_ai_build::request::queued(&job, &r.lane.record());
    running.status = BuildStatus::Running;
    assert!(
        store::run_put_claimed(&r.bus, &running, &job, delivery.seq)
            .await
            .unwrap()
    );
    let mut saved = pass.clone();
    saved.id.clone_from(&job.id);
    saved.issue = Some(job.issue);
    store::stage_candidate(&r.bus, &job, delivery.seq, &saved)
        .await
        .unwrap();
    let reason = "cancelled by w1";
    let pending = store::cancel(&r.bus, &job.id, Some(reason), |_| true)
        .await
        .unwrap();
    assert!(store::cancelling(&pending));
    let before = store::run_revision(&r.bus, &job.id).await.unwrap();
    let error = hgl_ai_build::orphan::stop_stale(&r.bus, &r.cfg, &job.id, None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("awaiting publication"),
        "{error}"
    );
    assert_eq!(store::run_revision(&r.bus, &job.id).await.unwrap(), before);
    delivery.nak(Duration::ZERO).await.unwrap();
    saved.status = BuildStatus::Stopped;
    saved.reason = Some(reason.into());
    (job, saved)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_winning_with_no_local_progress_or_summary_replays_the_failed_gate() {
    stopped_gate_replay(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_sleep_lease_and_refused_local_writes_preserve_the_failed_gate() {
    stopped_gate_replay(true).await;
}

async fn stopped_gate_replay(expired: bool) {
    use hgl_ai_proto::build::{
        BuildCompletion, StepStatus, StepSummary, VerdictValue, VerdictWord,
    };
    let Some(mut r) = Rig::start_with(Opts {
        can_sleep: expired,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    r.halt().await;
    let job = gate_job(&r, "20261213-080007-aaaaaa", &r.heads[1], mine());
    send_pr(&r, &job).await;
    let d = take_as_former(&r, &job.id).await;
    let mut run = hgl_ai_build::request::queued(&job, &r.lane.record());
    run.status = BuildStatus::Running;
    assert!(
        store::run_put_claimed(&r.bus, &run, &job, d.seq)
            .await
            .unwrap()
    );
    let reason = "cancelled by w1";
    store::cancel(&r.bus, &job.id, Some(reason), |_| true)
        .await
        .unwrap();
    run.status = BuildStatus::Fail;
    run.recipe_rev = Some(recipe_rev(&r).await);
    run.base_sha = job.base.clone();
    run.checkout_sha = Some(job.head.clone());
    run.tree = Some("a".repeat(40));
    run.steps.push(StepSummary::new("check", StepStatus::Fail));
    let dir = r.lane.logs.join(&job.id);
    run.ended_at = Some("20261213T080008Z".into());
    let result = hgl_ai_build::driver::cancelled(run.clone(), reason);
    if expired {
        // The old lane has lost its lease. Neither local write works.
        use hgl_ai_bus::power::PowerEvent;
        assert!(matches!(
            r.lane.power_event(&r.bus, PowerEvent::Heartbeat).await,
            Err(hgl_ai_bus::BusError::LeaseLost { .. })
        ));
        std::fs::create_dir_all(dir.join("summary.json.tmp")).unwrap();
        std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
        std::fs::create_dir(dir.join("status.json.tmp")).unwrap();
        assert!(store::write_status(&dir, &run).is_err());
        assert!(service::retry_after_expiry_fixture(&r.bus, &r.lane, &job, &run, d.seq).await);
        assert!(store::cancelling(
            &store::run_get(&r.bus, &job.id).await.unwrap().unwrap()
        ));
        assert!(
            store::completion_result(&r.bus, &r.lane.label, &job, d.seq)
                .await
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir(dir.join("summary.json.tmp")).unwrap();
        std::fs::remove_dir(dir.join("status.json.tmp")).unwrap();
    } else {
        assert_eq!(
            store::begin_publication(&r.bus, &job, d.seq, &run, false)
                .await
                .unwrap()
                .unwrap(),
            result
        );
    }
    let key = format!("completion.pending.{}", d.seq);
    let staged: BuildCompletion =
        serde_json::from_slice(&r.bus.build_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(staged.summary, if expired { run } else { result.clone() });
    assert_eq!(result.reason.as_deref(), Some(reason));
    assert_eq!(result.status, BuildStatus::Fail);
    // Crash before the verdict. The restarted owner can save locally.
    assert!(!dir.join(store::SUMMARY_FILE).exists());
    assert!(!dir.join("status.json").exists());
    d.nak(Duration::ZERO).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);
    assert_eq!(r.receipt(&job.id).await, result);
    r.halt().await;
    assert!(dir.join(store::SUMMARY_FILE).exists());
    assert!(r.bus.build_get(&key).await.unwrap().is_none());
    let (_, raw) = verdict(&r, &r.heads[1], &r.heads[0]).await;
    assert_eq!(
        VerdictValue::parse(&raw.unwrap()).unwrap().word,
        VerdictWord::Fail
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_local_save_with_written_completion_recovers_after_restart() {
    Box::pin(restart_after_failed_save(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_local_save_with_only_the_publication_fence_recovers_after_restart() {
    Box::pin(restart_after_failed_save(true)).await;
}

async fn restart_after_failed_save(pending: bool) {
    use hgl_ai_proto::build::{
        BUILD_COMPLETION_VERSION, BuildCompletion, RunRecord, completion_delivery_key,
        completion_digest, run_key,
    };

    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    store::recipe_put(&r.bus, &queue_recipe(&r.root), None)
        .await
        .unwrap();
    let id = "20261213-061500-abcdef";
    let mut job = step_job(&r, id, "quick");
    let notify = Seat::new("w5").unwrap();
    job.notify = Some(notify.clone());
    let younger = step_job(&r, "20261213-061501-bcdef0", "quick");
    r.send(&job).await;
    let d = take_as_former(&r, &job.id).await;

    // Crash after the fence, either side of committing completion.<seq>.
    let dir = r.lane.logs.join(&job.id);
    std::fs::create_dir_all(dir.join("summary.json.tmp")).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    let mut running = hgl_ai_build::request::queued(&job, &r.lane.record());
    running.status = BuildStatus::Running;
    let mut saved = running.clone();
    running.reason = Some("publishing build result".into());
    store::run_put(&r.bus, &running).await.unwrap();
    saved.status = BuildStatus::Pass;
    saved.started_at = "20261213T060000Z".into();
    saved.ended_at = Some("20261213T060005Z".into());
    saved.wall_ms = 5000;
    let completion = BuildCompletion {
        v: BUILD_COMPLETION_VERSION,
        delivery: d.seq,
        job: job.clone(),
        summary: saved.clone(),
    };
    let comp_bytes = serde_json::to_vec(&completion).unwrap();
    let comp_key = if pending {
        format!("completion.pending.{}", d.seq)
    } else {
        completion_delivery_key(d.seq)
    };
    let comp_rev = r
        .bus
        .build_update_revision(&comp_key, &comp_bytes, 0)
        .await
        .unwrap();

    // Reuse this restart to exercise the adjacent interruption too. Either
    // the wake check has yet to seal the backup, or the run committed but
    // neither receipt has been sent.
    let mut adjacent = step_job(&r, "20261213-061500-fedcba", "quick");
    adjacent.notify = Some(notify.clone());
    r.send(&adjacent).await;
    let other = take_as_former(&r, &adjacent.id).await;
    let mut result = hgl_ai_build::request::queued(&adjacent, &r.lane.record());
    result.status = BuildStatus::Running;
    if pending {
        assert!(
            store::run_put_claimed(&r.bus, &result, &adjacent, other.seq)
                .await
                .unwrap()
        );
    } else {
        // Older running rows lack stop_delivery.
        store::run_put(&r.bus, &result).await.unwrap();
    }
    let claimed = store::run_revision(&r.bus, &adjacent.id).await.unwrap();
    let logs = r.lane.logs.join(&adjacent.id);
    std::fs::create_dir_all(logs.join("summary.json.tmp")).unwrap();
    std::fs::write(
        logs.join("request.json"),
        serde_json::to_vec(&adjacent).unwrap(),
    )
    .unwrap();
    if pending {
        result.status = BuildStatus::Pass;
    } else {
        result.status = BuildStatus::Fail;
        result.reason = Some("original failure".into());
    }
    store::stage_candidate(&r.bus, &adjacent, other.seq, &result)
        .await
        .unwrap();
    // A later handoff back to the same lane still fences this delivery.
    let moved = hgl_ai_build::request::BuildMove {
        through: other.seq,
        job: adjacent.clone(),
        from: Some("lab2".into()),
        to: Some(r.lane.label.clone()),
    };
    let running = &claimed.as_ref().unwrap().0;
    assert!(
        store::staged_for_run(&r.bus, running, None, None)
            .await
            .unwrap()
    );
    assert!(
        !store::staged_for_run(&r.bus, running, None, Some(&moved))
            .await
            .unwrap()
    );
    if !pending {
        assert!(
            hgl_ai_build::orphan::stop_stale(&r.bus, &r.cfg, &adjacent.id, None)
                .await
                .is_err()
        );
        assert_eq!(
            store::run_revision(&r.bus, &adjacent.id).await.unwrap(),
            claimed
        );
        store::begin_publication(&r.bus, &adjacent, other.seq, &result, true)
            .await
            .unwrap();
        assert!(
            store::run_put_claimed(&r.bus, &result, &adjacent, other.seq)
                .await
                .unwrap()
        );
    }

    // Direct re-invocation with newer timestamps/duration recovers the existing completion.
    let mut newer = saved.clone();
    newer.ended_at = Some("20261213T060099Z".into());
    newer.wall_ms = 9900;
    // Exercise redelivery through a restarted builder lane.
    r.send(&younger).await;
    d.nak(Duration::ZERO).await.unwrap();
    let (stop, svc) = r.second();
    r.stop = stop;
    r.svc = Some(svc);

    // Completion of the first replay proves startup reconciliation ran.
    // Keep the adjacent delivery out of the inbox until both orphan checks finish.
    assert_eq!(r.receipt(&job.id).await, saved);
    if pending {
        assert_eq!(
            store::run_revision(&r.bus, &adjacent.id).await.unwrap(),
            claimed
        );
        assert!(
            hgl_ai_build::orphan::stop_stale(&r.bus, &r.cfg, &adjacent.id, None)
                .await
                .is_err()
        );
        assert_eq!(
            store::run_revision(&r.bus, &adjacent.id).await.unwrap(),
            claimed
        );
    }
    other.nak(Duration::ZERO).await.unwrap();
    assert_eq!(r.receipt(&adjacent.id).await, result);
    assert_eq!(r.receipt(&younger.id).await.status, BuildStatus::Pass);
    r.halt().await;

    // Only the younger job ran. Both interrupted deliveries recovered.
    assert_eq!(
        store::run_get(&r.bus, &adjacent.id).await.unwrap(),
        Some(result.clone())
    );
    let finals: Vec<_> = r
        .bus
        .build_history(&run_key(&adjacent.id))
        .await
        .unwrap()
        .into_iter()
        .map(|entry| serde_json::from_slice::<Summary>(&entry.value).unwrap())
        .filter(|s| s.status.is_final())
        .collect();
    assert_eq!(finals, [result.clone()]);
    let pending_key = format!("completion.pending.{}", other.seq);
    assert!(r.bus.build_get(&pending_key).await.unwrap().is_none());
    let msg_id = store::ReceiptGeneration::Delivery(other.seq).message_id(&notify);
    let sent = r
        .bus
        .retained_note(Some(&notify), other.seq, &msg_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store::parse_receipt(&sent.note, &adjacent.id).unwrap(),
        result
    );
    assert_eq!(marks(&r), [format!("quick {}", younger.id)]);
    assert!(!dir.join(store::SUMMARY_FILE).exists());
    assert_eq!(r.inbox_counts().await.0, 0);
    assert!(
        r.bus
            .build_get("completion.loss.lab1")
            .await
            .unwrap()
            .is_none()
    );

    let run_entry = r.bus.build_get(&run_key(&job.id)).await.unwrap().unwrap();
    let record: RunRecord = serde_json::from_slice(&run_entry.value).unwrap();
    assert_eq!(record.summary, saved);
    let proof = record.completion.expect("recovered completion provenance");
    assert_eq!(proof.delivery, d.seq);
    if pending {
        assert!(proof.completion_rev > comp_rev);
    } else {
        assert_eq!(proof.completion_rev, comp_rev);
    }
    assert_eq!(proof.digest, completion_digest(&comp_bytes));
    assert!(proof.completion_rev < run_entry.revision);

    // Calling run_put_claimed with a distinct timestamp recovers the existing completion bytes.
    assert!(
        store::run_put_claimed(&r.bus, &newer, &job, d.seq)
            .await
            .unwrap()
    );
    let after: RunRecord = serde_json::from_slice(
        &r.bus
            .build_get(&run_key(&job.id))
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(after.summary, saved);
    assert_eq!(after.completion, Some(proof));

    for to in [&job.reply_to, &notify] {
        let msg_id = store::ReceiptGeneration::Delivery(d.seq).message_id(to);
        let note = r
            .bus
            .retained_note(Some(to), d.seq, &msg_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store::parse_receipt(&note.note, id).unwrap(), saved);
    }
}

/// A handoff beat the former owner's seal. A draining successor renews
/// held deliveries without reaching the normal claim check (#2093).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_retires_a_displaced_backup_before_acknowledging_redelivery() {
    use hgl_ai_build::request::{self, BuildMove};
    let Some(mut r) = Rig::start().await else {
        return;
    };
    r.halt().await;
    let job = r.job("20261212-150009-aaaaaa", &r.heads[0]);
    let note = request::note(Seat::new("w1").unwrap(), &r.lane.record(), &job).unwrap();
    r.bus
        .send_with_id(&note, &format!("auto-build-{}", job.id))
        .await
        .unwrap();
    let former = take_as_former(&r, &job.id).await;
    let mut result = request::queued(&job, &r.lane.record());
    result.status = BuildStatus::Fail;
    store::stage_candidate(&r.bus, &job, former.seq, &result)
        .await
        .unwrap();
    let key = format!("completion.pending.{}", former.seq);
    assert!(r.bus.build_get(&key).await.unwrap().is_some());
    let movement = BuildMove {
        through: former.seq,
        job: job.clone(),
        from: Some("lab1".into()),
        to: Some("lab2".into()),
    };
    r.bus
        .state_put(
            &request::move_key(&job.id),
            &serde_json::to_string(&movement).unwrap(),
        )
        .await
        .unwrap();
    r.bus
        .state_put(&service::gate_key("lab1"), "drain")
        .await
        .unwrap();
    let (deleted, release) = r.bus.pause_delete_reply_fixture(&key);
    former.nak(Duration::ZERO).await.unwrap();
    let (lane, stop, svc) = lane_holding(&r, 1);
    observed(&lane, |e| e.deliveries.contains(&former.seq)).await;
    lane.renew_held
        .store(true, std::sync::atomic::Ordering::SeqCst);
    watchdog("displaced backup purge", deleted).await.unwrap();
    // The purge committed, but the builder has no confirmation yet.
    assert_eq!(r.inbox_counts().await.0, 1);
    let _ = release.send(());
    // If the first renewal dropped the reply, let the next one settle it.
    lane.renew_held
        .store(true, std::sync::atomic::Ordering::SeqCst);
    recovery_passes(&lane).await;
    stop.send(true).unwrap();
    svc.await.unwrap().unwrap();
    assert_eq!(r.inbox_counts().await.0, 0);
    assert!(r.bus.build_get(&key).await.unwrap().is_none());
    assert!(lane.first_dispatch.get().is_none());
}
