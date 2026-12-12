use chrono::TimeDelta;
use hgl_ai_proto::usage_dispatch::Policy;
use hgl_ai_proto::{TaskKey, UsageRecord};
use serde_json::json;

use super::*;

const AT: &str = "20261201T120000Z";
const RESET: &str = "20261201T120100Z";

fn policy() -> Policy {
    serde_json::from_value(json!({
        "guards": {"designer": {
            "runtime": "claude", "profile": "test-profile", "model": "test-fable",
            "account": "0123456789ab", "max_age_s": 120,
            "limits": [
                {"scope":"fable","window":"week","stop_at_pct":50},
                {"scope":"all","window":"week","stop_at_pct":75}
            ],
            "waivers": [{"task":{"repo":"hgl_spec","issue":365},"account":"0123456789ab","owner_comment":43557,"require_seat":true}]
        }},
        "reservations": [{
            "id":"fallback-1","seat":"design-spike","runtime":"claude","account":"0123456789ab",
            "since":AT,"until":RESET
        }]
    })).unwrap()
}

fn record() -> UsageRecord {
    serde_json::from_value(json!({
        "runtime":"claude", "account":"0123456789ab", "profile":"test-profile", "host":"host-a",
        "observed_at":AT, "collected_at":AT, "source_age_s":0,
        "buckets": [
            {"scope":"fable","window":"week","used_pct":50,"resets_at":RESET},
            {"scope":"all","window":"week","used_pct":75,"resets_at":RESET}
        ]
    }))
    .unwrap()
}

fn checks(seconds: i64) -> Checks {
    Checks {
        now: parse_stamp(AT).unwrap() + TimeDelta::seconds(seconds),
        reasons: vec![],
    }
}

fn codes(checks: &Checks) -> Vec<&'static str> {
    checks.reasons.iter().map(|reason| reason.code).collect()
}

#[test]
fn waiver_is_task_and_account_scoped_at_both_thresholds() {
    let mut policy = policy();
    assert!(policy.validate().is_ok());
    let seat = Seat::new("designer").unwrap();
    let guard = &policy.guards[&seat];
    for (repo, issue, waived) in [
        ("HGL_SPEC", 365, true),
        ("hgl_spec", 366, false),
        ("other", 365, false),
    ] {
        let task = TaskKey {
            repo: repo.into(),
            issue,
        };
        let waiver = guard.waiver_for(&task);
        assert_eq!(
            policy.required_seat(&task).map(|(seat, _)| seat),
            waived.then_some(&seat)
        );
        assert_eq!(
            waiver.map(|rule| rule.owner_comment),
            waived.then_some(43557)
        );
        let mut checks = checks(0);
        checks.observation(guard, "host-a", &record(), waiver.is_some());
        assert_eq!(checks.reasons.len(), if waived { 0 } else { 2 });
        assert!(
            checks
                .reasons
                .iter()
                .all(|reason| reason.code == "usage_threshold")
        );
    }
    policy.guards.get_mut(&seat).unwrap().account = "fedcba987654".into();
    assert!(
        policy.validate().is_err(),
        "an account change requires reauthorizing the waiver"
    );
}

#[test]
fn exhausted_account_waits_for_reset_and_usable_reading() {
    let policy = policy();
    let guard = policy.guards.values().next().unwrap();
    let mut record = record();
    record.buckets[0].used_pct = 100.0;
    for elapsed in [0, 59, 60, 61] {
        let mut checks = checks(elapsed);
        checks.observation(guard, "host-a", &record, true);
        assert_eq!(checks.reasons[0].code, "usage_exhausted");
        assert!(checks.reasons[0].detail.contains(RESET));
    }
    let exhausted = record.clone();
    record.buckets[0].used_pct = 49.0;
    record.buckets[1].used_pct = 74.0;
    let mut early = record.clone();
    early.observed_at = "20261201T120059Z".into();
    early.collected_at = early.observed_at.clone();
    early.buckets[0].resets_at = Some("20261208T120100Z".into());
    early.inherit_exhaustion(Some(&exhausted));
    let mut reread = checks(60);
    reread.observation(guard, "host-a", &early, true);
    assert_eq!(reread.reasons[0].code, "usage_exhausted");
    let mut before = checks(59);
    before.observation(guard, "host-a", &record, false);
    assert!(before.reasons.is_empty());
    let mut equal = checks(60);
    equal.observation(guard, "host-a", &record, true);
    assert_eq!(codes(&equal), ["usage_window_elapsed"; 2]);
    record.observed_at = RESET.into();
    record.collected_at = RESET.into();
    record.inherit_exhaustion(Some(&early));
    assert!(record.exhaustion.is_empty());
    for bucket in &mut record.buckets {
        bucket.resets_at = Some("20261208T120100Z".into());
    }
    let mut recovered = checks(60);
    recovered.observation(guard, "host-a", &record, true);
    assert!(recovered.reasons.is_empty());
    record.limit_reached = Some("weekly".into());
    recovered.observation(guard, "host-a", &record, true);
    assert_eq!(codes(&recovered), ["usage_exhausted"]);
}

#[test]
fn stale_binding_missing_and_invalid_windows_block_even_with_waiver() {
    let policy = policy();
    let guard = policy.guards.values().next().unwrap();
    let mut record = record();
    for bucket in &mut record.buckets {
        bucket.resets_at = None;
    }
    for (elapsed, age, expected) in [
        (-1, 0, vec!["usage_stale"]),
        (119, 119, vec![]),
        (120, 119, vec!["usage_stale"]),
        (119, 120, vec!["usage_stale"]),
    ] {
        let mut checks = checks(elapsed);
        record.source_age_s = age;
        checks.observation(guard, "host-a", &record, true);
        assert_eq!(codes(&checks), expected);
    }
    record.source_age_s = 0;
    let mut invalid = checks(0);
    invalid.observation(guard, "host-b", &record, true);
    record.replaced_by = Some("fedcba987654".into());
    invalid.observation(guard, "host-a", &record, true);
    record.replaced_by = None;
    record.buckets.pop();
    record.buckets[0].used_pct = 101.0;
    invalid.observation(guard, "host-a", &record, true);
    assert_eq!(
        codes(&invalid),
        [
            "usage_binding",
            "usage_binding",
            "record_unavailable",
            "usage_window_missing"
        ]
    );
}

#[test]
fn fallback_reservation_is_active_from_start_until_end() {
    let mut policy = policy();
    for (elapsed, expected) in [
        (-1, vec![]),
        (0, vec!["fallback_reserved"]),
        (59, vec!["fallback_reserved"]),
        (60, vec![]),
    ] {
        let mut checks = checks(elapsed);
        checks.reservations(&policy, policy.guards.values().next().unwrap());
        assert_eq!(codes(&checks), expected);
    }
    policy.reservations[0].until = None;
    let mut held = checks(600);
    held.reservations(&policy, policy.guards.values().next().unwrap());
    assert_eq!(codes(&held), ["fallback_reserved"]);
    policy.reservations[0].account = "fedcba987654".into();
    let mut other = checks(600);
    other.reservations(&policy, policy.guards.values().next().unwrap());
    assert!(other.reasons.is_empty());
}

#[test]
fn dispatch_holds_can_overlap_and_clear_independently() {
    let seat = Seat::new("w1").unwrap();
    let controller = Seat::new("controller").unwrap();
    let hold = |id, host, seats| dispatch_hold::Hold {
        id,
        host,
        seats,
        reason: "maintenance".into(),
        by: "controller".into(),
        at: AT.into(),
    };
    let mut holds = dispatch_hold::Holds {
        next: 5,
        holds: vec![
            hold(1, None, vec![]),
            hold(2, Some("host-a".into()), vec![]),
            hold(3, None, vec![seat.clone()]),
            hold(4, Some("host-b".into()), vec![seat.clone()]),
        ],
    };
    let inspect = |holds: &dispatch_hold::Holds, seat| {
        let mut checks = checks(0);
        checks.holds(
            Some(&serde_json::to_string(holds).unwrap()),
            "host-a",
            seat,
            &controller,
        );
        checks
            .reasons
            .into_iter()
            .map(|reason| reason.reference)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        inspect(&holds, &seat),
        ["dispatch.hold #1", "dispatch.hold #2", "dispatch.hold #3"]
    );
    assert!(inspect(&holds, &controller).is_empty());
    holds.remove(|hold| hold.id <= 2);
    assert_eq!(inspect(&holds, &seat), ["dispatch.hold #3"]);
    holds.remove(|hold| hold.id == 3);
    assert!(inspect(&holds, &seat).is_empty());
}

#[test]
fn serving_seat_turn_drain_and_heartbeat_age_clear_independently() {
    let seat = Seat::new("w1").unwrap();
    let mut host: HostRecord = serde_json::from_value(json!({
        "host":"host-a", "updated_at":AT, "memcap_gb":32, "work_root_free_gb":100,
        "bridge":{"id":"instance","pid":1,"upgrading":false,"draining_since":AT},
        "seats":[{"seat":"w1","role":"implementor","runtime":"codex","family":"gpt","model":"test-model",
                  "turn":{"through":3,"started_at":AT}}]
    })).unwrap();
    let mut held = checks(0);
    assert!(held.serving(std::slice::from_ref(&host), &seat).is_some());
    assert_eq!(codes(&held), ["bridge_draining", "active_turn"]);
    host.bridge.as_mut().unwrap().draining_since = None;
    host.seats[0].turn = None;
    let mut clear = checks(119);
    assert!(clear.serving(std::slice::from_ref(&host), &seat).is_some());
    assert!(clear.reasons.is_empty());
    let mut expired = checks(120);
    assert!(
        expired
            .serving(std::slice::from_ref(&host), &seat)
            .is_none()
    );
    assert_eq!(codes(&expired), ["record_unavailable"]);
    let mut duplicate = checks(0);
    assert!(duplicate.serving(&[host.clone(), host], &seat).is_none());
    assert_eq!(codes(&duplicate), ["seat_unavailable"]);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn publication_judges_a_refreshed_heartbeat_at_read_completion() {
    use crate::live_tests::{bus, hub};
    use hgl_ai_bus::{ScriptedClock, TickClock};

    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let settings = crate::testutil::settings();
    let gh = crate::testutil::forgejo::NoGh::default();
    let forge = crate::forge::for_repo(&gh, &settings, "demo").unwrap();
    let task = TaskKey {
        repo: "demo".into(),
        issue: 7,
    };
    let sequence = TaskSequence {
        bus: &bus,
        forge: &forge,
        task: &task,
        full_repo: &settings.full("demo"),
        target_branch: "main",
        branch_prefix: "codex/",
    };
    let seat = Seat::new("w1").unwrap();
    let clock = ScriptedClock::new(parse_stamp(AT).unwrap().timestamp());
    let heartbeat = parse_stamp(AT).unwrap() + TimeDelta::seconds(1);
    bus.host_put(&serde_json::from_value(json!({
        "host":"host-a", "updated_at":utc_stamp(heartbeat), "memcap_gb":32, "work_root_free_gb":100,
        "seats":[{"seat":"w1","role":"implementor","runtime":"codex","family":"gpt","model":"test-model"}]
    })).unwrap()).await.unwrap();
    // The host read starts at AT and returns a heartbeat written a second later.
    let now = || {
        let at = clock.now_secs();
        clock.advance(1);
        DateTime::from_timestamp(at, 0).unwrap()
    };
    let blocks = sequence.publication_blocks(&settings, &seat, now).await;
    assert!(blocks.is_empty(), "{blocks:?}");
    clock.set(heartbeat.timestamp() + HOSTS_TTL.as_secs() as i64);
    let stale = sequence.publication_blocks(&settings, &seat, now).await;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].code, "record_unavailable");
    assert!(gh.runs().is_empty());
}
