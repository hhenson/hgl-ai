use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hgl_ai_bus::{
    BuilderBucket, BuilderDecision, BuilderOwner, BuilderSnapshot, BuilderStore, Lease,
};

use super::*;

async fn acquire(bus: &Bus, label: &str, holder: &str) -> (Lease, BuilderOwner) {
    let lease = bus
        .lock_acquire(&format!("builder.{label}"), holder)
        .await
        .unwrap();
    let owner = BuilderOwner::new(&lease);
    (lease, owner)
}

async fn take_over(bus: &Bus, label: &str, holder: &str, stale: &str) -> (Lease, BuilderOwner) {
    let lease = bus
        .lock_take_over(&format!("builder.{label}"), holder, stale)
        .await
        .unwrap();
    let owner = BuilderOwner::new(&lease);
    (lease, owner)
}

async fn install(
    bus: &Bus,
    owner: &BuilderOwner,
    lease: &mut Lease,
    label: &str,
    bucket: BuilderBucket,
) -> BuilderStore {
    bus.builder_epoch_install(owner, lease, label, bucket)
        .await
        .unwrap()
}

async fn put(store: &BuilderStore, bus: &Bus, key: &str, value: &[u8]) {
    let value = value.to_vec();
    store
        .step(bus, key, move |_| {
            let value = value.clone();
            async move { Ok(BuilderDecision::Put(value, ())) }
        })
        .await
        .unwrap();
}

fn assert_lost<T: std::fmt::Debug>(result: Result<T, BusError>) {
    assert!(
        matches!(result, Err(BusError::LeaseLost { .. })),
        "{result:?}"
    );
}

async fn a_resume_survives_a_stale_reregistration(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let bus = hub.as_role(HubRole::Builder).await;
    let record: hgl_ai_proto::build::BuilderRecord = serde_json::from_value(serde_json::json!({
        "label": "resume",
        "inbox": "builder-resume",
        "platform": "linux",
        "executor": "local",
        "reachable": true,
        "state": "draining",
        "slots": 1,
        "busy": 0,
        "updated_at": "20261206T120000Z"
    }))
    .unwrap();

    bus.builder_put(&record).await.unwrap();
    assert_eq!(bus.builders().await.unwrap()[0].state, "draining");
    bus.builder_del("resume").await.unwrap();

    admin.state_put("builder.resume", "drain").await.unwrap();
    bus.builder_put(&record).await.unwrap();
    assert_eq!(bus.builders().await.unwrap()[0].state, "draining");

    bus.builder_del("resume").await.unwrap();
    admin.state_del("builder.resume").await.unwrap();
    bus.builder_put(&record).await.unwrap();

    assert_eq!(bus.builders().await.unwrap()[0].state, "active");
    assert!(admin.state_get("builder.resume").await.unwrap().is_none());
}

async fn builder_epochs_fence_former_writes_and_deletes(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let bus = hub.as_role(HubRole::Builder).await;
    let label = "ownership";
    let run = "run.job";
    let verdict = "verdict.job";
    let (mut former_lease, former) = acquire(&bus, label, "former").await;
    let former_build = install(
        &bus,
        &former,
        &mut former_lease,
        label,
        BuilderBucket::Build,
    )
    .await;
    let former_verdicts = install(
        &bus,
        &former,
        &mut former_lease,
        label,
        BuilderBucket::Verdicts,
    )
    .await;
    assert_eq!(
        former_build.epoch().generation,
        former_verdicts.epoch().generation
    );
    assert_eq!(former_build.epoch().prev, None);
    assert_eq!(former_verdicts.epoch().prev, None);
    assert_eq!(
        bus.build_get(&format!("run.e.{label}"))
            .await
            .unwrap()
            .unwrap()
            .revision,
        former_build.sequence(),
        "the stale-write probe did not move the epoch"
    );
    put(&former_build, &bus, run, b"former-initial").await;
    put(&former_verdicts, &bus, verdict, b"former-initial").await;

    let (mut successor_lease, successor) = take_over(&bus, label, "successor", "former").await;
    assert_lost(
        bus.builder_epoch_install(&former, &mut former_lease, label, BuilderBucket::Build)
            .await,
    );

    // The lease changed, but neither bucket epoch has. Both former-holder writes stand.
    put(&former_build, &bus, run, b"before-build-epoch").await;
    put(&former_verdicts, &bus, verdict, b"before-verdict-epoch").await;
    assert_eq!(
        bus.build_get(run).await.unwrap().unwrap().value,
        b"before-build-epoch"
    );
    assert_eq!(
        bus.verdict_get(verdict).await.unwrap().unwrap().value,
        "before-verdict-epoch"
    );

    // Pause the former holder after its stream, epoch and key reads. The successor's build
    // epoch must refuse the publish at the unchanged key revision.
    let before_epoch = bus.build_get(run).await.unwrap().unwrap().revision;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let mut entered = Some(entered_tx);
    let mut resume = Some(resume_rx);
    let stalled_write = former_build.step(&bus, run, move |_| {
        let entered = entered.take();
        let resume = resume.take();
        async move {
            if let (Some(entered), Some(resume)) = (entered, resume) {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
            Ok(BuilderDecision::Put(b"after-build-epoch".to_vec(), ()))
        }
    });
    let install_build = async {
        entered_rx.await.unwrap();
        let store = install(
            &bus,
            &successor,
            &mut successor_lease,
            label,
            BuilderBucket::Build,
        )
        .await;
        resume_tx.send(()).unwrap();
        store
    };
    let (stalled, successor_build) = tokio::join!(stalled_write, install_build);
    assert_lost(stalled);
    let after_epoch = bus.build_get(run).await.unwrap().unwrap();
    assert_eq!(after_epoch.value, b"before-build-epoch");
    assert_eq!(after_epoch.revision, before_epoch);
    assert_eq!(
        successor_build.epoch().prev,
        Some(hgl_ai_bus::BuilderPrev {
            generation: former_build.epoch().generation,
            locks: former_build.epoch().locks.clone(),
        })
    );

    // Paused between its two installs, the successor owns HGL_BUILD only. The other bucket
    // still accepts the former holder's write.
    assert_lost(
        former_build
            .step(&bus, run, |_| async {
                Ok(BuilderDecision::Put(b"too-late".to_vec(), ()))
            })
            .await,
    );
    put(&former_verdicts, &bus, verdict, b"between-epochs").await;

    // A stale delete is fenced in the same way, without changing the key's revision.
    let before_delete = bus.verdict_get(verdict).await.unwrap().unwrap().revision;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let mut entered = Some(entered_tx);
    let mut resume = Some(resume_rx);
    let stalled_delete = former_verdicts.step(&bus, verdict, move |_| {
        let entered = entered.take();
        let resume = resume.take();
        async move {
            if let (Some(entered), Some(resume)) = (entered, resume) {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
            Ok(BuilderDecision::Delete(()))
        }
    });
    let install_verdicts = async {
        entered_rx.await.unwrap();
        let store = install(
            &bus,
            &successor,
            &mut successor_lease,
            label,
            BuilderBucket::Verdicts,
        )
        .await;
        resume_tx.send(()).unwrap();
        store
    };
    let (stalled, successor_verdicts) = tokio::join!(stalled_delete, install_verdicts);
    assert_lost(stalled);
    let after_delete = bus.verdict_get(verdict).await.unwrap().unwrap();
    assert_eq!(after_delete.value, "between-epochs");
    assert_eq!(after_delete.revision, before_delete);

    // Neither a late install nor an ordinary step of the former holder can cross an epoch.
    assert_lost(
        bus.builder_epoch_install(&former, &mut former_lease, label, BuilderBucket::Build)
            .await,
    );
    assert_lost(
        former_verdicts
            .step(&bus, verdict, |_| async {
                Ok(BuilderDecision::Put(b"too-late".to_vec(), ()))
            })
            .await,
    );

    put(&successor_build, &bus, run, b"successor").await;
    put(&successor_verdicts, &bus, verdict, b"successor").await;
    bus.build_del(&format!("run.e.{label}")).await.unwrap();
    assert_lost(
        successor_build
            .step(&bus, run, |_| async {
                Ok(BuilderDecision::Put(b"missing-epoch".to_vec(), ()))
            })
            .await,
    );
    bus.build_put(&format!("run.e.{label}"), b"corrupt")
        .await
        .unwrap();
    assert_lost(
        successor_build
            .step(&bus, run, |_| async {
                Ok(BuilderDecision::Put(b"corrupt-epoch".to_vec(), ()))
            })
            .await,
    );
}

async fn an_unrelated_bucket_write_refuses_one_attempt(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let bus = hub.as_role(HubRole::Builder).await;
    let (mut lease, owner) = acquire(&bus, "retry", "holder").await;
    for bucket in [BuilderBucket::Build, BuilderBucket::Verdicts] {
        let store = install(&bus, &owner, &mut lease, "retry", bucket).await;
        let key = match bucket {
            BuilderBucket::Build => "run.retry",
            BuilderBucket::Verdicts => "verdict.retry",
        };
        let unrelated = match bucket {
            BuilderBucket::Build => "run.unrelated",
            BuilderBucket::Verdicts => "verdict.unrelated",
        };
        let attempts = Arc::new(AtomicUsize::new(0));
        let in_attempt = attempts.clone();
        let bus = &bus;
        store
            .step(bus, key, |_| {
                let attempts = in_attempt.clone();
                let bus: &Bus = bus;
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        match bucket {
                            BuilderBucket::Build => {
                                bus.build_put(unrelated, b"other").await.unwrap();
                            }
                            BuilderBucket::Verdicts => {
                                bus.verdict_put(unrelated, "other").await.unwrap();
                            }
                        }
                    }
                    Ok(BuilderDecision::Put(b"ours".to_vec(), ()))
                }
            })
            .await
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        match bucket {
            BuilderBucket::Build => {
                assert_eq!(bus.build_get(key).await.unwrap().unwrap().value, b"ours");
            }
            BuilderBucket::Verdicts => {
                assert_eq!(bus.verdict_get(key).await.unwrap().unwrap().value, "ours");
            }
        }
        let reinstalled = install(bus, &owner, &mut lease, "retry", bucket).await;
        assert_eq!(reinstalled.sequence(), store.sequence());
        reinstalled
            .step(bus, key, |_| async { Ok(BuilderDecision::Delete(())) })
            .await
            .unwrap();
        match bucket {
            BuilderBucket::Build => {
                assert!(bus.build_get(key).await.unwrap().is_none());
                assert!(bus.build_history(key).await.unwrap().is_empty());
            }
            BuilderBucket::Verdicts => {
                assert!(bus.verdict_get(key).await.unwrap().is_none());
            }
        }
    }
}

async fn cancel_against_fenced_start_has_one_winner(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let bus = hub.as_role(HubRole::Builder).await;
    let (mut lease, owner) = acquire(&bus, "cancel", "holder").await;
    let store = install(&bus, &owner, &mut lease, "cancel", BuilderBucket::Build).await;

    // Cancel lands after start's snapshot. Start retries, observes the final value and does
    // not replace it.
    let key = "run.cancel-first";
    put(&store, &bus, key, b"queued").await;
    let revision = bus.build_revision(key).await.unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let mut entered = Some(entered_tx);
    let mut resume = Some(resume_rx);
    let start = store.step(&bus, key, move |snapshot: BuilderSnapshot| {
        let entered = entered.take();
        let resume = resume.take();
        async move {
            if snapshot.entry.and_then(|e| e.value).as_deref() == Some(b"cancelled") {
                return Ok(BuilderDecision::Done(false));
            }
            if let (Some(entered), Some(resume)) = (entered, resume) {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
            Ok(BuilderDecision::Put(b"running".to_vec(), true))
        }
    });
    let cancel = async {
        entered_rx.await.unwrap();
        bus.build_update_revision(key, b"cancelled", revision)
            .await
            .unwrap();
        resume_tx.send(()).unwrap();
    };
    let (started, ()) = tokio::join!(start, cancel);
    assert!(!started.unwrap());
    assert_eq!(
        bus.build_get(key).await.unwrap().unwrap().value,
        b"cancelled"
    );

    // If start lands first, the canceller's old per-key revision is refused.
    let key = "run.start-first";
    put(&store, &bus, key, b"queued").await;
    let revision = bus.build_revision(key).await.unwrap();
    put(&store, &bus, key, b"running").await;
    assert!(matches!(
        bus.build_update_revision(key, b"cancelled", revision).await,
        Err(BusError::Conflict { .. })
    ));
    assert_eq!(bus.build_get(key).await.unwrap().unwrap().value, b"running");
}

async fn lease_turnover_between_installs_is_lost(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let bus = hub.as_role(HubRole::Builder).await;
    let (mut former_lease, former) = acquire(&bus, "turnover", "former").await;
    assert!(matches!(
        bus.builder_epoch_install(&former, &mut former_lease, "other", BuilderBucket::Build)
            .await,
        Err(BusError::Nats(_))
    ));
    assert!(bus.build_get("run.e.other").await.unwrap().is_none());

    let generation = former_lease.generation();
    former_lease.refresh().await.unwrap();
    assert_eq!(former_lease.generation(), generation);
    install(
        &bus,
        &former,
        &mut former_lease,
        "turnover",
        BuilderBucket::Build,
    )
    .await;
    assert_eq!(former_lease.generation(), generation);

    let (_successor_lease, _successor) = take_over(&bus, "turnover", "successor", "former").await;
    assert_lost(
        bus.builder_epoch_install(
            &former,
            &mut former_lease,
            "turnover",
            BuilderBucket::Verdicts,
        )
        .await,
    );
    assert_lost(
        bus.builder_epoch_install(&former, &mut former_lease, "turnover", BuilderBucket::Build)
            .await,
    );
}

async fn an_unanswered_put_retries_and_observes_the_committed_key(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Builder).await;
    let (mut lease, owner) = acquire(&bus, "slow-step", "holder").await;
    let store = install(&bus, &owner, &mut lease, "slow-step", BuilderBucket::Build).await;
    proxy.delay_next_kv_write(layout, "HGL_BUILD", "run.slow", Duration::from_millis(5500));
    let attempts = Arc::new(AtomicUsize::new(0));
    let in_attempt = attempts.clone();
    store
        .step(&bus, "run.slow", move |snapshot: BuilderSnapshot| {
            let attempts = in_attempt.clone();
            async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if snapshot.entry.and_then(|e| e.value).as_deref() == Some(b"landed") {
                    return Ok(BuilderDecision::Done(()));
                }
                if attempt == 0 {
                    return Ok(BuilderDecision::Put(b"landed".to_vec(), ()));
                }
                Err(BusError::Nats(
                    "the unanswered publish did not commit".into(),
                ))
            }
        })
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    within(2, "the held PubAck", async || proxy.late() == 1).await;
    let direct = hub.as_role(HubRole::Builder).await;
    assert_eq!(
        direct.build_get("run.slow").await.unwrap().unwrap().value,
        b"landed"
    );
}

async fn an_unanswered_epoch_install_revalidates_after_turnover(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Builder).await;
    let (mut lease, owner) = acquire(&bus, "slow-install", "former").await;
    proxy.delay_next_kv_write(
        layout,
        "HGL_BUILD",
        "run.e.slow-install",
        Duration::from_millis(5500),
    );
    let install =
        bus.builder_epoch_install(&owner, &mut lease, "slow-install", BuilderBucket::Build);
    let takeover = async {
        within(2, "the epoch PubAck is delayed", async || {
            proxy.delayed() == 1
        })
        .await;
        let direct = hub.as_role(HubRole::Builder).await;
        take_over(&direct, "slow-install", "successor", "former").await
    };
    let (result, (_successor_lease, _successor)) = tokio::join!(install, takeover);
    assert_lost(result);
}

async fn an_unanswered_publish_preserves_recovery_read_unreachable(layout: Layout) {
    let Some(mut hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Builder).await;
    let (mut lease, owner) = acquire(&bus, "recovery", "holder").await;
    let store = install(&bus, &owner, &mut lease, "recovery", BuilderBucket::Build).await;
    proxy.delay_next_kv_write(
        layout,
        "HGL_BUILD",
        "run.recovery",
        Duration::from_millis(5500),
    );
    let step = store.step(&bus, "run.recovery", |_| async {
        Ok(BuilderDecision::Put(b"committed".to_vec(), ()))
    });
    let stop = async {
        within(2, "the recovery PubAck is delayed", async || {
            proxy.delayed() == 1
        })
        .await;
        hub.stop();
    };
    let (result, ()) = tokio::join!(step, stop);
    assert!(
        matches!(result, Err(BusError::Unreachable { .. })),
        "{result:?}"
    );
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    a_resume_survives_a_stale_reregistration,
    builder_epochs_fence_former_writes_and_deletes,
    an_unrelated_bucket_write_refuses_one_attempt,
    cancel_against_fenced_start_has_one_winner,
    lease_turnover_between_installs_is_lost,
    an_unanswered_put_retries_and_observes_the_committed_key,
    an_unanswered_epoch_install_revalidates_after_turnover,
    an_unanswered_publish_preserves_recovery_read_unreachable,
} }
