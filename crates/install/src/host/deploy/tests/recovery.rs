use super::*;

#[tokio::test(start_paused = true)]
async fn a_second_landing_waits_if_standby_fills_during_check_or_install_intent() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let scenario = Scenario::default();
    let landed = scenario.landed.clone();
    let mut f = fixture(&sys, scenario);
    f.hub.occupy_on = Some(State::Verifying);
    f.round().await.unwrap();
    assert_eq!(f.hub.saved.installed.as_deref(), Some(MAIN));
    assert_eq!(f.hub.saved.state, State::Idle);

    landed.set(true);
    f.round().await.unwrap();
    assert_eq!(
        f.hub
            .states
            .iter()
            .filter(|s| **s == State::Building)
            .count(),
        1
    );
    f.hub.standby_busy = false;
    f.hub.occupy_on = Some(State::Checking);
    f.round().await.unwrap();
    assert_eq!(f.hub.saved.state, State::Idle);
    assert_eq!(f.hub.saved.installed.as_deref(), Some(MAIN));
    assert!(f.hub.saved.work.is_none());
    assert_eq!(
        f.hub
            .states
            .iter()
            .filter(|s| **s == State::Installing)
            .count(),
        1
    );

    f.hub.standby_busy = false;
    f.hub.occupy_on = Some(State::Installing);
    f.round().await.unwrap();
    assert_eq!(f.hub.saved.state, State::Idle);
    assert_eq!(f.hub.saved.installed.as_deref(), Some(MAIN));
    assert!(f.hub.saved.work.is_none());
    assert!(f.hub.saved.failed.is_empty());
    assert_eq!(
        sys.runs()
            .iter()
            .filter(|s| s.ends_with(" install"))
            .count(),
        1
    );
    assert!(!sys.runs().iter().any(|s| s.ends_with(" rollback")));

    f.hub.standby_busy = false;
    f.hub.occupy_on = Some(State::Verifying);
    f.round().await.unwrap();
    assert_eq!(f.hub.saved.installed.as_deref(), Some(NEXT));
    assert_eq!(f.hub.saved.state, State::Idle);
    assert!(f.hub.saved.failed.is_empty());
    assert!(f.hub.notices.borrow().is_empty());
    assert_eq!(
        sys.runs()
            .iter()
            .filter(|s| s.ends_with(" install"))
            .count(),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn both_unit_managers_and_deployment_exclude_each_other_until_binary_rename() {
    use crate::service::{lock_install, reserve_handover};
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(&sys, Scenario::default());
    let bridge = lock_install(&sys, Service::Bridge).unwrap().unwrap();
    let builder = lock_install(&sys, Service::Builder).unwrap().unwrap();
    for guard in [bridge, builder] {
        f.round().await.unwrap();
        assert_eq!(f.hub.saved.state, State::Idle);
        assert_eq!(f.hub.saved.installed.as_deref(), Some(BASE));
        assert!(f.hub.saved.failed.is_empty());
        assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
        drop(guard);
    }
    let reservation = reserve_handover(&sys).unwrap().unwrap();
    for service in [Service::Builder, Service::Bridge] {
        assert!(lock_install(&sys, service).is_err());
    }
    let replacement = d.path().join("replacement");
    sys.write(&replacement, b"successor", 0o755).unwrap();
    sys.rename(&replacement, &sys.env().exe).unwrap();
    for service in [Service::Builder, Service::Bridge] {
        assert!(lock_install(&sys, service).unwrap().is_some());
    }
    drop(reservation);
}

#[tokio::test(start_paused = true)]
async fn idle_without_resolvable_slots_stops_before_rollback_or_build() {
    for (incomplete, ambiguous) in [
        (Some("install"), true),
        (Some("rollback"), false),
        (None, false),
    ] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                incomplete,
                ambiguous,
                ambiguous_prior: !ambiguous,
                ..Default::default()
            },
        );
        f.record.installed = Some(BASE.into());
        f.record.failed.insert(NEXT.into(), "check refused".into());
        f.round().await.unwrap();
        let stop = &f.hub.saved;
        assert_eq!(stop.state, State::Broken);
        assert!(stop.reason.as_deref().unwrap().contains("D2"));
        assert!(stop.installed.is_none() && stop.work.is_none() && stop.prior.is_none());
        assert_eq!(stop.failed.len(), 1);
        assert!(stop.failed.contains_key(NEXT));
        f.record = stop.clone();
        f.recover().await.unwrap();
        f.round().await.unwrap();
        assert_eq!(f.hub.notices.borrow().len(), 1);
        assert!(!f.hub.notices.borrow()[0].contains(MAIN));
        assert!(
            !sys.runs()
                .iter()
                .any(|s| s.ends_with(" rollback") || s.starts_with("/usr/bin/chrt"))
        );

        // Operator repair retains the suppression history. The same head
        // has never been attempted and remains eligible.
        let mut repaired = fixture(&sys, Scenario::default());
        repaired.record = f.hub.saved;
        repaired.record.state = State::Idle;
        repaired.record.installed = Some(BASE.into());
        repaired.round().await.unwrap();
        assert_eq!(repaired.hub.saved.installed.as_deref(), Some(MAIN));
        assert_eq!(repaired.hub.saved.failed.len(), 1);
        assert!(repaired.hub.saved.failed.contains_key(NEXT));
    }
}

#[tokio::test(start_paused = true)]
async fn idle_with_identified_incomplete_slots_restores_the_journal_pair() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(
        &sys,
        Scenario {
            incomplete: Some("install"),
            ..Default::default()
        },
    );
    f.hub.standby_busy = true;
    f.round().await.unwrap();
    assert_eq!(f.hub.saved.state, State::Idle);
    assert_eq!(f.hub.saved.installed.as_deref(), Some(BASE));
    assert!(f.hub.saved.failed[MAIN].contains("rolled back"));
    assert!(sys.runs().iter().any(|s| s.ends_with(" rollback")));
}

fn fill(record: &mut Record, bytes: usize) {
    record.installed = Some(BASE.into());
    record.last_round = "19700101T000000Z".into();
    record.since_us = 123;
    for i in 0..10_000 {
        let sha = format!("{i:040x}");
        record.failed.insert(sha.clone(), "check refused".into());
        record.unconfirmed.insert(sha);
    }
    let len = serde_json::to_vec(record).unwrap().len();
    record
        .failed
        .values_mut()
        .next()
        .unwrap()
        .push_str(&"x".repeat(bytes - len));
    assert_eq!(serde_json::to_vec(record).unwrap().len(), bytes);
}

#[tokio::test(start_paused = true)]
async fn last_admitted_change_can_save_a_broken_restoration_and_alert() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(
        &sys,
        Scenario {
            broken_coord: true,
            ..Default::default()
        },
    );
    fill(&mut f.record, round::ADMIT_LIMIT);
    f.hub.failed_restore = true;
    f.hub.lose_alert = true;
    f.round().await.unwrap();
    assert_eq!(f.hub.saved.state, State::Broken);
    assert_eq!(
        f.hub.saved.failed[MAIN],
        "previous daemons not healthy after rollback"
    );
    assert!(f.hub.saved.unconfirmed.contains(MAIN));
    assert_eq!(f.hub.saved.unconfirmed.len(), 10_001);
    assert_eq!(f.hub.notices.borrow().len(), 1);
    assert!(serde_json::to_vec(&f.hub.saved).unwrap().len() <= hgl_ai_bus::MAX_VALUE_BYTES - 4096);
}

#[tokio::test(start_paused = true)]
async fn full_history_stops_before_work_and_reconciles_its_alert_once() {
    for size in [round::ADMIT_LIMIT + 1, hgl_ai_bus::MAX_VALUE_BYTES - 102] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(&sys, Scenario::default());
        fill(&mut f.record, size);
        let history = f.record.failed.clone();
        f.hub.lose_clear = true;
        assert!(f.round().await.is_err());
        assert_eq!(f.hub.saved.state, State::Broken);
        assert!(
            f.hub
                .saved
                .reason
                .as_deref()
                .unwrap()
                .contains("history full")
        );
        let id = f.hub.saved.pending.clone().unwrap();
        assert_eq!(f.hub.notices.borrow().len(), 1);
        f.record = f.hub.saved.clone();
        f.hub.lose_clear = false;
        f.recover().await.unwrap();
        f.round().await.unwrap();
        assert!(f.hub.saved.pending.is_none());
        assert!(!f.hub.saved.unconfirmed.contains(&id));
        assert_eq!(f.hub.saved.failed, history);
        assert_eq!(f.hub.saved.unconfirmed.len(), 10_000);
        assert_eq!(f.hub.notices.borrow().len(), 1);
        assert!(sys.runs().is_empty());
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_full_legacy_cas_stops_and_alerts_before_work_on_jetstream() {
    for (sparse, positional) in [(true, false), (false, false), (true, true), (false, true)] {
        full_legacy_round(sparse, positional).await;
    }
}

#[cfg(feature = "integration-tests")]
async fn full_legacy_round(sparse: bool, positional: bool) {
    use hgl_ai_proto::host::{BUCKET, DEPLOY_KEY};
    let server = hgl_ai_test_hub::TestHub::start();
    let bus = Bus::connect_with(server.url(), None).await.unwrap();
    bus.provision().await.unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(server.url()).await.unwrap());
    let store = js.get_key_value(BUCKET).await.unwrap();
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(&sys, Scenario::default());
    let headers = b"NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: 0\r\n\r\n";
    // Sol's smallest envelope omits all five nullable fields as well as
    // the defaulted set. Also keep the prior ambiguous-alert regression.
    let max = hgl_ai_bus::MAX_VALUE_BYTES - headers.len();
    let mut raw = serde_json::json!({"last_round":"","state":"idle","seconds":{},"since_us":0,"failed":{MAIN:""}});
    if !sparse {
        raw["pending"] = MAIN.into();
        raw["unconfirmed"] = serde_json::json!([NEXT]);
    }
    if positional {
        raw = serde_json::json!([
            BASE,
            "",
            "idle",
            null,
            null,
            raw["failed"],
            {},
            0,
            raw["pending"],
            if sparse {
                serde_json::json!([])
            } else {
                raw["unconfirmed"].clone()
            },
            null
        ]);
    }
    let remaining = max - serde_json::to_vec(&raw).unwrap().len();
    let failed = if positional {
        &mut raw[5]
    } else {
        &mut raw["failed"]
    };
    failed[MAIN] = "x".repeat(remaining).into();
    let legacy = serde_json::to_vec(&raw).unwrap();
    assert_eq!(legacy.len(), max);
    f.record = serde_json::from_slice(&legacy).unwrap();
    let rev = store.update(DEPLOY_KEY, legacy.into(), 0).await.unwrap();
    let (record, revision) = bus.deploy_record().await.unwrap();
    assert_eq!(revision, rev);
    let mut deploy = Deployer {
        local: f.local,
        services: f.services.clone(),
        hub: Hub {
            bus: &bus,
            host: "lab",
            controller: Seat::new("chief").unwrap(),
            services: &f.services,
            revision,
        },
        record: record.unwrap(),
    };
    if positional {
        deploy.recover().await.unwrap();
    } else {
        deploy.round().await.unwrap();
    }
    let (saved, rev) = bus.deploy_record().await.unwrap();
    let saved = saved.unwrap();
    assert_eq!(saved.state, State::Broken);
    assert!(saved.reason.as_deref().unwrap().contains("history full"));
    assert!(saved.pending.is_none());
    assert_eq!(saved.installed, f.record.installed);
    assert!(saved.failed == f.record.failed);
    if !sparse {
        f.record.unconfirmed.insert(MAIN.into());
    }
    assert!(saved.unconfirmed == f.record.unconfirmed);
    assert_eq!(rev, revision + 2);
    assert!(sys.runs().is_empty());
    let stream = js.get_stream("HGL_NOTES").await.unwrap();
    let alert = stream
        .get_last_raw_message_by_subject("hgl.notes.deploy.chief")
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&alert.payload);
    assert!(body.contains("history full"));
    let id =
        hgl_ai_proto::host::deploy_stop_id(saved.since_us, hgl_ai_proto::host::DEPLOY_HISTORY_FULL);
    assert!(body.contains(&id));
    deploy.round().await.unwrap();
    let (next, _) = bus.deploy_record().await.unwrap();
    let next = next.unwrap();
    assert_eq!(next.state, State::Broken);
    assert!(next.failed == saved.failed && next.unconfirmed == saved.unconfirmed);
}

#[tokio::test(start_paused = true)]
async fn a_released_manual_handover_still_blocks_before_heartbeat_publication() {
    for service in [Service::Builder, Service::Bridge] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(&sys, Scenario::default());
        let manager = crate::service::lock_install(&sys, service)
            .unwrap()
            .unwrap();
        let set = |value: &str| {
            sys.system_files
                .borrow_mut()
                .insert(standby_events(service), value.into());
        };
        set("populated 1\n");
        drop(manager);
        assert!(crate::service::reserve_handover(&sys).unwrap().is_some());
        // The incumbent still looks healthy. There is no outgoing beat.
        assert!(!f.hub.standby_busy);
        for value in ["populated 1\n", "unknown\n"] {
            set(value);
            f.round().await.unwrap();
            assert_eq!(f.record.state, State::Idle);
            assert_eq!(f.record.installed.as_deref(), Some(BASE));
            assert!(f.record.failed.is_empty());
            assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
        }
        set("populated 0\n");
        f.round().await.unwrap();
        assert_eq!(f.record.installed.as_deref(), Some(MAIN));
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_privileged_install_keeps_its_intent_until_release_or_switch() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(&sys, Scenario::default());
    f.record.work = Some(MAIN.into());
    f.record.prior = Some(BASE.into());
    f.record.state = State::Installing;
    let reservation = crate::service::reserve_handover(&sys).unwrap().unwrap();
    let helper = reservation.try_clone().unwrap();
    drop(reservation);
    f.recover().await.unwrap();
    f.round().await.unwrap();
    assert_eq!(f.record.state, State::Installing);
    assert!(f.record.failed.is_empty());
    assert!(sys.runs().is_empty());
    assert!(crate::service::lock_install(&sys, Service::Bridge).is_err());
    f.local.install(helper.try_clone().unwrap());
    assert!(f.local.install_in_flight().unwrap());
    let replacement = d.path().join("successor");
    sys.write(&replacement, b"successor", 0o755).unwrap();
    sys.rename(&replacement, &sys.env().exe).unwrap();
    f.recover().await.unwrap();
    assert_eq!(f.record.state, State::Idle);
    assert_eq!(f.record.installed.as_deref(), Some(MAIN));
    drop(helper);
}

#[tokio::test(start_paused = true)]
async fn empty_standby_waits_for_both_the_journal_and_the_manager_job() {
    for service in [Service::Builder, Service::Bridge] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let scenario = Scenario::default();
        let queued = scenario.queued.clone();
        let mut f = fixture(&sys, scenario);
        let manager = crate::service::lock_install(&sys, service)
            .unwrap()
            .unwrap();
        select(&sys, service, "start b");
        queued.set(Some(service));
        drop(manager);
        // Even without a live handover caller or populated standby, neither
        // the journal nor the unit manager alone establishes a safe cut.
        for (selection, job) in [
            ("start b", true),
            ("start b", false),
            ("switch b", false),
            ("a", true),
            ("b", false),
        ] {
            select(&sys, service, selection);
            queued.set(job.then_some(service));
            f.round().await.unwrap();
            assert_eq!(f.record.state, State::Idle);
            assert_eq!(f.record.installed.as_deref(), Some(BASE));
            assert!(f.record.failed.is_empty());
            assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
        }
        // Handover has now published B. A queued start of A still blocks.
        let pid = if service == Service::Builder { 41 } else { 42 };
        let name = crate::service::Slot::B.name(service);
        {
            let mut files = sys.system_files.borrow_mut();
            files.insert(
                format!("/proc/{pid}/cgroup").into(),
                format!("0::/app.slice/{name}\n"),
            );
            files.insert(standby_events(service), "populated 1\n".into());
            files.insert(
                PathBuf::from("/sys/fs/cgroup/app.slice")
                    .join(service.unit())
                    .join("cgroup.events"),
                "populated 0\n".into(),
            );
        }
        queued.set(Some(service));
        f.round().await.unwrap();
        assert_eq!(f.record.installed.as_deref(), Some(BASE));
        assert!(f.record.failed.is_empty());
        assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
        queued.set(None);
        f.round().await.unwrap();
        assert_eq!(f.record.installed.as_deref(), Some(MAIN));
    }
}
