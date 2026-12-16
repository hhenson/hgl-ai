use super::*;

#[tokio::test(start_paused = true)]
async fn a_second_landing_waits_for_standby_even_if_it_fills_during_check() {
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
