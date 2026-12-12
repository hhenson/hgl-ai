use super::*;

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
    store::run_put(&r.bus, &result).await.unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_notification_terminates_a_saved_replay_and_records_the_loss() {
    let hub = hgl_ai_test_hub::HubOptions::flags()
        .conf_snippet(
            r#"
            no_auth_user: builder
            authorization {
                users: [{ user: builder, permissions: { publish: { deny: ["hgl.notes.w5"] } } }]
            }
        "#,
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
    let mut job = step_job(&r, "20261212-150003-cccccc", "quick");
    job.notify = Some(Seat::new("w5").unwrap());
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
    assert_eq!(loss["reason"], "receipt for w5 failed");
    assert_eq!(r.inbox_counts().await.0, 0);
    assert!(!dir.join("publishing").exists());
    assert_eq!(marks(&r), [format!("quick {}", younger.id)]);
    assert_eq!(r.receipt(&job.id).await, result);
    assert_eq!(r.last_seq("w5").await, None);
}
