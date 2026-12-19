//! Live JetStream, scripted recovery times. No system sleep.
use super::*;
use hgl_ai_build::{request, store as builds};
use hgl_ai_bus::power::{ActiveBuild, DisplacedTree, PowerEvent, Presence, ServiceRecord};
use hgl_ai_proto::{
    Power, TreeRecord,
    build::{BuildJob, BuildStatus, BuilderRecord},
};
use serde_json::json;

fn worker() -> ServiceRecord {
    ServiceRecord::Bridge(serde_json::from_value(json!({"host":"mobile",
        "bridge":{"id":"machine.first","pid":1,"upgrading":false},
        "seats":[{"seat":"w1","role":"implementor","runtime":"codex","family":"gpt","model":"worker"}],
        "memcap_gb":1,"work_root_free_gb":1,"updated_at":"now"})).unwrap())
}

fn builder(label: &str) -> BuilderRecord {
    serde_json::from_value(json!({"label":label,"inbox":format!("builder-{label}"),
        "platform":"macos","executor":"local","reachable":true,"state":"active","slots":1,"busy":0,"updated_at":"now"})).unwrap()
}

fn record(member: ServiceRecord, lease: &hgl_ai_bus::Lease) -> Presence {
    Presence {
        member,
        claims: vec![lease.claim()],
        power: Power::Awake,
        grace_secs: 2700,
        jobs: vec![],
        recovery: None,
        released: false,
    }
}

#[tokio::test]
async fn power_short_wake_keeps_the_acquisitions_and_clean_exit_retires_sleep() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    for (id, member) in [
        ("bridge", worker()),
        (
            "builder",
            ServiceRecord::Builder(Box::new(builder("mobile"))),
        ),
    ] {
        let key = member.claim_names().pop().unwrap();
        let mut owner = b.lock_acquire(&key, "original").await.unwrap();
        let p = record(member, &owner);
        b.power_event(id, p.clone(), PowerEvent::Heartbeat)
            .await
            .unwrap();
        let asleep = b
            .power_event(id, p.clone(), PowerEvent::Sleep)
            .await
            .unwrap();
        assert!(!asleep.awake());
        assert_eq!(
            b.power_event(id, p.clone(), PowerEvent::Heartbeat)
                .await
                .unwrap(),
            asleep
        );
        assert!(matches!(
            b.lock_take_over(&key, "competitor", "original").await,
            Err(hgl_ai_bus::BusError::Held { .. })
        ));
        assert!(
            b.power_event(id, p.clone(), PowerEvent::Wake)
                .await
                .unwrap()
                .awake()
        );
        owner.refresh().await.unwrap();
        assert_eq!(
            b.lock_get(&key).await.unwrap().unwrap(),
            owner.record().clone()
        );
        b.power_event(id, p.clone(), PowerEvent::Sleep)
            .await
            .unwrap();
        b.power_exit(id).await.unwrap();
        assert!(b.power_entries().await.unwrap().is_empty());
        assert!(owner.release().await.unwrap());
        assert!(b.power_event(id, p, PowerEvent::Heartbeat).await.is_err());
    }
}

#[tokio::test]
async fn power_expiry_restarts_after_freeze_and_release_and_fences_old_worker() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let settings = settings();
    let mut old_lease = b.lock_acquire("seat.w1", "first").await.unwrap();
    let p = record(worker(), &old_lease);
    let tree: TreeRecord = serde_json::from_value(
        json!({"host":"mobile","seat":"w1","task":{"repo":"demo","issue":7},
        "path":"opaque","created_at":"start","seq":1}),
    )
    .unwrap();
    let request = Note::new(
        settings.controller.clone(),
        tree.seat.clone(),
        Kind::Note,
        "first turn",
    );
    let first = b.send(&request).await.unwrap().seq;
    assert_eq!(Some(first), tree.seq);
    b.tree_put(&tree).await.unwrap();
    b.power_event("first", p.clone(), PowerEvent::Heartbeat)
        .await
        .unwrap();
    let mut old = b.power_entries().await.unwrap().pop().unwrap();
    let at = old.written + 2700;
    assert!(matches!(
        old.effective(at - 1),
        Power::PresumedAsleep { .. }
    ));
    crate::power::reconcile(&b, &settings, at - 1)
        .await
        .unwrap();
    assert!(b.lock_acquire("seat.w1", "other").await.is_err());
    let queued = b
        .send_with_id(&request, "queued-during-sleep")
        .await
        .unwrap()
        .seq;
    // Crash between snapshot and lease release. The competing coordinator that
    // observed the old heartbeat cannot commit that same decision.
    old.presence.power = old.effective(at);
    old.presence.recovery = Some(vec![DisplacedTree::from(&tree)]);
    let (a, c) = tokio::join!(
        b.power_save(&old.key, &old.presence, old.revision),
        b.power_save(&old.key, &old.presence, old.revision)
    );
    assert_ne!(a.is_ok(), c.is_ok());
    assert!(
        b.power_claim(&p.claims[0])
            .await
            .unwrap()
            .unwrap()
            .release_unchanged()
            .await
            .unwrap()
    );
    // Restart between the lease delete and notification.
    let restart = Bus::connect_url(&h.url, None).await.unwrap();
    crate::power::reconcile(&restart, &settings, at)
        .await
        .unwrap();
    let mut next = b.lock_acquire("seat.w1", "other").await.unwrap();
    crate::power::reconcile(&restart, &settings, at + 1)
        .await
        .unwrap();
    assert!(matches!(
        b.power_event("first", p, PowerEvent::Wake).await,
        Err(hgl_ai_bus::BusError::LeaseLost { .. })
    ));
    assert!(old_lease.refresh().await.is_err());
    next.refresh().await.unwrap();
    let notes = b
        .read_notes(
            std::slice::from_ref(&settings.controller),
            1,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        b.ended_get(&tree.seat, &tree.task)
            .await
            .unwrap()
            .unwrap()
            .seq,
        queued, // The exclusive cutoff keeps this delivery, sent before the notice.
    );
    assert!(queued < notes[0].seq);
    assert_eq!(
        b.power_salvage("mobile", "machine", &tree.seat)
            .await
            .unwrap(),
        [("power.first".into(), DisplacedTree::from(&tree))]
    );
    assert!(
        b.power_salvage("mobile", "different", &tree.seat)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn power_expired_build_reasks_the_exact_envelope_once_or_reports_not_run() {
    use hgl_ai_proto::build::{StepStatus, StepSummary};
    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        NoSpare,
        LegacySpare,
        Stop,
        FailedStop,
        Sealed,
        Reoffer,
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let settings = settings();
    let old = builder("mobile");
    let replacement = builder("spare");
    for case in [
        Case::NoSpare,
        Case::LegacySpare,
        Case::Stop,
        Case::FailedStop,
        Case::Sealed,
        Case::Reoffer,
    ] {
        if case != Case::NoSpare {
            b.builder_put(&replacement).await.unwrap();
        }
        let lease = b.lock_acquire("builder.mobile", "first").await.unwrap();
        let id = hgl_ai_proto::build::new_build_id();
        let reply = hgl_ai_proto::build::reply_seat(&id).unwrap();
        let job = BuildJob {
            measurement: case == Case::LegacySpare,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: if case == Case::LegacySpare {
                hgl_ai_proto::build::MEASUREMENT_BUILD_VERSION
            } else {
                1
            },
            id: id.clone(),
            repo: "demo".into(),
            head: HEAD.into(),
            base: Some("b".repeat(40)),
            issue: 7,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: (case != Case::LegacySpare).then(|| "macos".into()),
            full: false,
            reply_to: reply.clone(),
            notify: None,
            requester: "controller".into(),
        };
        let msg = request::note(settings.controller.clone(), &old, &job).unwrap();
        let seq = b.send(&msg).await.unwrap().seq;
        let mut p = record(ServiceRecord::Builder(Box::new(old.clone())), &lease);
        p.jobs.push(ActiveBuild {
            seq,
            job: job.clone(),
        });
        let incarnation = format!("test-{id}");
        b.power_event(&incarnation, p.clone(), PowerEvent::Heartbeat)
            .await
            .unwrap();
        let sleep = b
            .power_event(&incarnation, p.clone(), PowerEvent::Sleep)
            .await
            .unwrap();
        let end = sleep.grace_until().unwrap();
        crate::power::reconcile(&b, &settings, end - 1)
            .await
            .unwrap();
        assert!(request::movement(&b, &id).await.unwrap().is_none());
        let retained = if matches!(case, Case::Stop | Case::FailedStop | Case::Sealed) {
            let mut run = request::queued(&job, &old);
            run.status = BuildStatus::Running;
            if case == Case::FailedStop {
                run.steps.push(StepSummary::new("check", StepStatus::Fail));
            }
            assert!(builds::run_put_claimed(&b, &run, &job, seq).await.unwrap());
            if case == Case::Sealed {
                run.status = BuildStatus::Pass;
                assert!(
                    builds::begin_publication(&b, &job, seq, &run, false)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(
                    builds::cancel(&b, &id, Some("cancelled by controller"), |_| true)
                        .await
                        .is_err()
                );
            } else {
                builds::cancel(&b, &id, Some("cancelled by controller"), |_| true)
                    .await
                    .unwrap();
                run = hgl_ai_build::driver::cancelled(run, "cancelled by controller");
            }
            Some((builds::run_revision(&b, &id).await.unwrap().unwrap(), run))
        } else {
            None
        };
        crate::power::reconcile(&b, &settings, end).await.unwrap();
        crate::power::reconcile(&b, &settings, end + 1)
            .await
            .unwrap();
        assert!(
            b.power_event(&incarnation, p, PowerEvent::Wake)
                .await
                .is_err()
        );
        if let Some((before, result)) = retained {
            // Expiry releases the lease. Neither recovery nor a subsequent
            // trim can displace this delivery or synthesize an expiry reply.
            builds::trim(&b, 0).await.unwrap();
            assert_eq!(
                builds::run_revision(&b, &id).await.unwrap().unwrap(),
                before
            );
            assert!(request::movement(&b, &id).await.unwrap().is_none());
            assert!(
                b.next_build_reply(&reply, 0, Duration::ZERO)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                b.read_notes(
                    std::slice::from_ref(&replacement.inbox),
                    1,
                    10,
                    Duration::ZERO
                )
                .await
                .unwrap()
                .is_empty()
            );
            if case == Case::Sealed {
                assert!(
                    b.build_get(&format!("completion.pending.{seq}"))
                        .await
                        .unwrap()
                        .is_some()
                );
            }
            assert!(
                builds::run_put_claimed(&b, &result, &job, seq)
                    .await
                    .unwrap()
            );
            let expected = match case {
                Case::FailedStop => BuildStatus::Fail,
                Case::Sealed => BuildStatus::Pass,
                _ => BuildStatus::Stopped,
            };
            assert_eq!(
                builds::run_get(&b, &id).await.unwrap().unwrap().status,
                expected
            );
            continue;
        }
        let m = request::movement(&b, &id).await.unwrap().unwrap();
        assert_eq!((m.through, &m.job), (seq, &job));
        assert!(
            !builds::run_put_claimed(&b, &request::queued(&job, &old), &job, seq)
                .await
                .unwrap(),
            "old delivery cannot overwrite the recovered summary"
        );
        if case == Case::Reoffer {
            assert_eq!(m.to, Some("spare".into()));
            let notes = b
                .read_notes(
                    std::slice::from_ref(&replacement.inbox),
                    1,
                    10,
                    Duration::ZERO,
                )
                .await
                .unwrap();
            assert_eq!(notes.len(), 1);
            let moved: BuildJob = serde_json::from_str(&notes[0].note.body).unwrap();
            assert_eq!(job, moved);
            assert!(moved.check(&notes[0].note).is_ok());
        } else {
            assert!(m.to.is_none());
            let run = builds::run_get(&b, &id).await.unwrap().unwrap();
            assert_eq!(run.status, BuildStatus::NotRun);
            let (receipt, msg_id) = b
                .next_build_reply(&reply, 0, Duration::ZERO)
                .await
                .unwrap()
                .unwrap();
            let summary = builds::parse_receipt(&receipt.note, &id).unwrap();
            assert_eq!(summary, run);
            assert!(builds::current_receipt(
                &m,
                &receipt,
                msg_id.as_deref(),
                &summary
            ));
            let notes = b.read_notes(&[reply], 1, 10, Duration::ZERO).await.unwrap();
            assert_eq!(notes.len(), 1);
        }
    }
}

#[tokio::test]
async fn main_node_sleep_and_missed_heartbeat_alert_once_without_parking() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let seat = b.lock_acquire("seat.controller", "original").await.unwrap();
    let subject = hgl_ai_owner::event::status_subject();
    let event = |e, at| b.main_event("primary", true, "bridge", e, at);
    event(PowerEvent::Heartbeat, 100).await.unwrap();
    event(PowerEvent::Sleep, 101).await.unwrap();
    event(PowerEvent::Sleep, 102).await.unwrap();
    // The monitor and the bridge can both be down through an entire gap.
    for now in [222, 223, 224] {
        crate::power::reconcile(&b, &s, now).await.unwrap();
    }
    let first = b.owner_event_next(&subject, 0).await.unwrap().unwrap();
    let alert: hgl_ai_owner::Status = serde_json::from_slice(&first.payload).unwrap();
    assert!(alert.body.contains("primary reported sleep"));
    assert!(
        b.owner_event_next(&subject, first.seq)
            .await
            .unwrap()
            .is_none()
    );
    event(PowerEvent::Wake, 225).await.unwrap();
    event(PowerEvent::Heartbeat, 346).await.unwrap();
    for now in [346, 347, 348] {
        crate::power::reconcile(&b, &s, now).await.unwrap();
    }
    let second = b
        .owner_event_next(&subject, first.seq)
        .await
        .unwrap()
        .unwrap();
    let alert: hgl_ai_owner::Status = serde_json::from_slice(&second.payload).unwrap();
    assert!(alert.body.contains("primary stopped sending heartbeats"));
    assert!(
        b.owner_event_next(&subject, second.seq)
            .await
            .unwrap()
            .is_none()
    );
    let mut host = b.hosts().await.unwrap().pop().unwrap();
    assert!(host.policy.main_node && host.power.awake() && host.policy.portable);
    let mut separate = host.clone();
    separate.policy = Default::default();
    b.host_put(&separate).await.unwrap();
    assert!(
        b.hosts()
            .await
            .unwrap()
            .iter()
            .all(|h| h.policy.main_node && h.policy.portable)
    );
    let mut second = worker();
    let ServiceRecord::Bridge(h) = &mut second else {
        unreachable!()
    };
    h.host.clone_from(&host.host);
    let other = b.lock_acquire("seat.w1", "separate client").await.unwrap();
    assert!(
        b.power_event(
            "misconfigured",
            record(second, &other),
            PowerEvent::Heartbeat
        )
        .await
        .is_err()
    );
    host.policy.can_sleep = true;
    assert!(b.host_put(&host).await.is_err());
    let invalid = record(ServiceRecord::Bridge(Box::new(host)), &seat);
    assert!(
        b.power_event("bad", invalid, PowerEvent::Heartbeat)
            .await
            .is_err()
    );
    assert_eq!(
        b.lock_get("seat.controller").await.unwrap().as_ref(),
        Some(seat.record())
    );
    assert!(b.power_entries().await.unwrap().is_empty());
}

#[tokio::test]
async fn public_power_projection_bounds_diagnostics_and_omits_private_claims() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let lease = bus
        .lock_acquire("builder.mobile", "test holder")
        .await
        .unwrap();
    let mut lane = builder("mobile");
    lane.reason = Some(format!(
        "auth failed: Bearer {}\n{}",
        "x".repeat(40),
        "z".repeat(1000)
    ));
    let p = record(ServiceRecord::Builder(Box::new(lane)), &lease);
    bus.power_event("test", p, PowerEvent::Heartbeat)
        .await
        .unwrap();
    let entry = bus.power_entries().await.unwrap().pop().unwrap();
    crate::power::reconcile(&bus, &settings(), entry.written)
        .await
        .unwrap();
    let raw = bus.state_get("power").await.unwrap().unwrap().value;
    let projected = |text: &str| {
        serde_json::from_str::<serde_json::Value>(text).unwrap()[0]["builder"]["power_observation"]
            .clone()
    };
    assert_eq!(
        projected(&raw),
        json!({"source":"power", "revision":entry.revision, "effective_at":entry.written})
    );
    assert!(!raw.contains(&lease.record().token));
    assert!(!raw.contains("test holder") && !raw.contains(&"x".repeat(40)));
    let public: Vec<ServiceRecord> = serde_json::from_str(&raw).unwrap();
    let ServiceRecord::Builder(b) = &public[0] else {
        panic!("expected a builder")
    };
    let why = b.reason.as_deref().unwrap();
    assert!(why.len() <= 256 && why.contains("[redacted]") && !why.contains('\n'));
    let asleep = entry.written + hgl_ai_bus::HOSTS_TTL.as_secs() as i64;
    crate::power::reconcile(&bus, &settings(), asleep + 1)
        .await
        .unwrap();
    let projection = bus.state_get("power").await.unwrap().unwrap();
    let lanes = bus.observed_builders(asleep).await.unwrap();
    let (lane, observation) = &lanes[0];
    assert!(matches!(lane.power, Power::PresumedAsleep { .. }));
    assert_eq!(projected(&projection.value), json!(observation));
    assert_eq!(projected(&projection.value)["effective_at"], asleep);
    crate::power::reconcile(&bus, &settings(), asleep + 2)
        .await
        .unwrap();
    assert_eq!(
        bus.state_get("power").await.unwrap().unwrap().revision,
        projection.revision
    );
}

#[tokio::test]
async fn main_node_alerts_rearm_after_the_sleep_reporter_exits_or_expires() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    for (host, exit) in [("clean", true), ("crash", false)] {
        let event = |id, event, at| b.main_event(host, false, id, event, at);
        event("bridge", PowerEvent::Sleep, 100).await.unwrap();
        event("builder", PowerEvent::Sleep, 102).await.unwrap();
        event("coordinator", PowerEvent::Heartbeat, 180)
            .await
            .unwrap();
        event("builder", PowerEvent::Wake, 181).await.unwrap();
        event("builder", PowerEvent::Sleep, 182).await.unwrap();
        if exit {
            b.main_exit(host, "bridge").await.unwrap();
            b.main_exit(host, "builder").await.unwrap();
        } else {
            event("coordinator", PowerEvent::Heartbeat, 240)
                .await
                .unwrap();
        }
        // No Wake from the bridge and the first alert is still pending.
        b.main_check(host, 400).await.unwrap();
        b.main_check(host, 401).await.unwrap();
        event("restarted", PowerEvent::Heartbeat, 402)
            .await
            .unwrap();
        event("restarted", PowerEvent::Sleep, 403).await.unwrap();
        let node = b
            .main_nodes()
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.host == host)
            .unwrap();
        assert_eq!(
            node.alerts.iter().map(|a| a.explicit).collect::<Vec<_>>(),
            [true, false, true]
        );
    }
}

#[tokio::test]
async fn run_revision_zero_refuses_an_intervening_delete_while_configuration_can_be_recreated() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let key = "run.trimmed";
    assert_eq!(b.build_revision(key).await.unwrap(), 0);
    b.build_put(key, b"{}").await.unwrap();
    b.build_del(key).await.unwrap();
    assert!(matches!(
        b.build_update_revision(key, b"expired", 0).await,
        Err(hgl_ai_bus::BusError::Conflict { .. })
    ));
    let deleted_revision = b.build_revision(key).await.unwrap();
    assert_ne!(deleted_revision, 0);
    b.build_update_revision(key, b"current", deleted_revision)
        .await
        .unwrap();
    let key = "config.demo";
    b.build_update(key, b"first", 0).await.unwrap();
    b.build_del(key).await.unwrap();
    b.build_update(key, b"second", 0).await.unwrap();
}

#[tokio::test]
async fn moved_gate_build_fences_pending_writes_and_follows_two_hops() {
    use crate::builds::{Requests, VerdictState, verdict_state_with};
    use hgl_ai_proto::build::{run_key, verdict_key};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let tracked = controller_builds();
    let external = controller_builds();
    let old = builder("first");
    let spare = builder("spare");
    let base = "b".repeat(40);
    let (_, recipe) = builds::recipe_put(&b, GATE_RECIPE, None).await.unwrap();
    let gate = async |requests| {
        verdict_state_with(Some(&b), requests, None, "demo", 7, "macos", HEAD, &base)
            .await
            .unwrap()
    };
    b.builder_put(&old).await.unwrap();
    assert!(matches!(
        gate(Requests::Landing(Some(&tracked))).await,
        VerdictState::Building(_)
    ));
    let delivery = b
        .read_notes(std::slice::from_ref(&old.inbox), 1, 1, Duration::ZERO)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let job: BuildJob = serde_json::from_str(&delivery.note.body).unwrap();
    let id = &job.id;
    let key = run_key(id);
    let mut run = request::queued(&job, &old);
    run.status = BuildStatus::Running;
    run.recipe_rev = Some(recipe);
    run.attempt = Some(1);
    run.steps.push(hgl_ai_proto::build::StepSummary::new(
        "test",
        hgl_ai_proto::build::StepStatus::Running,
    ));
    builds::run_put(&b, &run).await.unwrap();
    let verdict = verdict_key("demo", 7, "macos", HEAD, &base, recipe);
    b.verdict_put(
        &verdict,
        &format!("{HEAD} {base} running {id} first r{recipe} until=20000101T000000Z"),
    )
    .await
    .unwrap();
    b.state_put(
        "train.build.demo.7.macos",
        &json!({"sent":true,"asked":{
            "head":HEAD,"main":base,"id":id,"asks":1,"recipe":recipe,"builder":"first"
        }})
        .to_string(),
    )
    .await
    .unwrap();
    let revision = b.build_revision(&key).await.unwrap();
    assert!(
        request::owns_delivery(&b, &job, &old.label, delivery.seq)
            .await
            .unwrap()
    );
    let park = async |lane: &BuilderRecord, seq| {
        let lease = b
            .lock_acquire(&format!("builder.{}", lane.label), "builder")
            .await
            .unwrap();
        let mut p = record(ServiceRecord::Builder(Box::new(lane.clone())), &lease);
        p.jobs.push(ActiveBuild {
            seq,
            job: job.clone(),
        });
        b.power_event(&lane.label, p.clone(), PowerEvent::Heartbeat)
            .await
            .unwrap();
        b.power_event(&lane.label, p, PowerEvent::Sleep)
            .await
            .unwrap()
            .grace_until()
            .unwrap()
    };
    let end = park(&old, delivery.seq).await;
    b.builder_del(&old.label).await.unwrap();
    b.builder_put(&spare).await.unwrap();
    // Stop the first coordinator after the run CAS but before it journals or
    // publishes the handoff. The previous writer already passed owns_delivery.
    let mut entry = b.power_entries().await.unwrap().pop().unwrap();
    entry.presence.power = entry.effective(end);
    entry.presence.recovery = Some(vec![]);
    b.power_save(&entry.key, &entry.presence, entry.revision)
        .await
        .unwrap();
    b.power_claim(&entry.presence.claims[0])
        .await
        .unwrap()
        .unwrap()
        .release_unchanged()
        .await
        .unwrap();
    crate::power::prepare_handoff(&b, &old, &entry.presence.jobs[0])
        .await
        .unwrap()
        .unwrap();
    assert!(b.state_get(&request::move_key(id)).await.unwrap().is_none());
    assert!(
        b.read_notes(std::slice::from_ref(&spare.inbox), 1, 1, Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );

    run.status = BuildStatus::Pass;
    assert!(matches!(
        b.build_update_revision(&key, &serde_json::to_vec(&run).unwrap(), revision)
            .await,
        Err(hgl_ai_bus::BusError::Conflict { .. })
    ));
    let queued = builds::run_get(&b, id).await.unwrap().unwrap();
    assert_eq!(queued.attempt, Some(2));
    assert!(queued.steps.is_empty());
    assert_eq!(
        queued.previous_attempts[0].steps[0].status,
        hgl_ai_proto::build::StepStatus::Stopped
    );
    assert_eq!(
        (queued.host.as_str(), queued.status),
        ("spare", BuildStatus::Queued)
    );
    for who in [&tracked, &external] {
        assert_eq!(
            gate(Requests::Landing(Some(who))).await,
            VerdictState::Building(format!("asked {id} of spare"))
        );
    }
    // A separately stored verdict CAS can arrive from the displaced writer.
    let stale = format!("{HEAD} {base} pass {id} first r{recipe}");
    b.verdict_put(&verdict, &stale).await.unwrap();
    assert_eq!(
        gate(Requests::Landing(Some(&external))).await,
        VerdictState::Building(format!("asked {id} of spare"))
    );
    let mut running = queued.clone();
    running.status = BuildStatus::Running;
    running.base_sha = Some(base.clone());
    running.recipe_rev = Some(recipe);
    let restart = Bus::connect_url(&h.url, None).await.unwrap();
    crate::power::reconcile(&restart, &settings(), end)
        .await
        .unwrap();
    crate::power::reconcile(&restart, &settings(), end)
        .await
        .unwrap();
    let notes = b
        .read_notes(std::slice::from_ref(&spare.inbox), 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    // A late write to the new bucket cannot hide the replacement's live
    // not-run verdict in the legacy mirror during the two-key commit.
    let mut not_run = running.clone();
    not_run.status = BuildStatus::NotRun;
    not_run.reason = Some("fixture unavailable".into());
    assert!(
        builds::verdict_put_claimed(&b, &job, &not_run, None, notes[0].seq)
            .await
            .unwrap()
    );
    b.verdict_put(&verdict, &stale).await.unwrap();
    assert_eq!(
        gate(Requests::Train(None)).await,
        VerdictState::NotRun("fixture unavailable".into())
    );
    assert!(
        builds::verdict_put_claimed(
            &b,
            &job,
            &running,
            Some("29990101T000000Z".into()),
            notes[0].seq
        )
        .await
        .unwrap()
    );
    let end = park(&spare, notes[0].seq).await;
    b.builder_del(&spare.label).await.unwrap();
    for who in [&tracked, &external] {
        assert_eq!(
            gate(Requests::Landing(Some(who))).await,
            VerdictState::Building(format!("paused {id} on spare"))
        );
    }
    crate::power::reconcile(&b, &settings(), end).await.unwrap();
    for req in [Requests::Train(None), Requests::Landing(Some(&external))] {
        assert_eq!(
            gate(req).await,
            VerdictState::NotRun("sleep grace expired; no replacement builder available".into())
        );
    }
}
