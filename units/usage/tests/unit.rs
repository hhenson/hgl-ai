//! Unit tests for `units/usage/` on `MemoryHub` and `ScriptedClock` (no wall-clock
//! sleeps, no polling loops, no real processes).

use std::sync::Arc;

use futures::StreamExt;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Draft, Hub, Message, Place, ScriptedClock, Unit, command::exit_code_for};
use hgl_ai_usage::fold::{
    AccountReading, FoldOutcome, advance_override_place, apply_rewrite, fold_reading,
};
use hgl_ai_usage::{
    OperatorHold, OperatorLimit, OperatorWindow, Runtime, UsageBucket, UsageExhaustion,
    UsageRecord, UsageService, account_fingerprint, command, label_doc_name, rewrite_doc_name,
    store, usage_doc_name,
};
use serde_json::{Value, json};

#[path = "unit/cli.rs"]
mod cli;
#[path = "unit/costs.rs"]
mod costs;
#[path = "unit/pairs.rs"]
mod pairs;
#[path = "unit/records.rs"]
mod records;
#[path = "unit/seats.rs"]
mod seats;
#[path = "unit/spent.rs"]
mod spent;
#[path = "unit/tasks.rs"]
mod tasks;

fn reading(host: &str, id: &str, observed_at: &str) -> AccountReading {
    AccountReading {
        runtime: Runtime::Codex,
        profile: None,
        account: account_fingerprint(id),
        host: host.into(),
        plan: Some("pro".into()),
        observed_at: observed_at.into(),
        collected_at: observed_at.into(),
        source_age_s: 0,
        buckets: vec![UsageBucket {
            scope: "all".into(),
            window: "5h".into(),
            used_pct: 20.0,
            resets_at: Some("20261218T200000Z".into()),
        }],
        exhaustion: vec![],
        limit_reached: None,
        unparsed: vec![],
        login: "codex-a".into(),
        user: "agent".into(),
    }
}

fn record_from(r: &AccountReading, place: u64) -> UsageRecord {
    match fold_reading(None, r, place, None).unwrap() {
        FoldOutcome::Write(rec) => *rec,
        other => panic!("expected Write, got {other:?}"),
    }
}

fn reading_draft(r: &AccountReading) -> Draft {
    Draft::new(
        "evt.bridge.account",
        json!({
            "runtime": r.runtime,
            "profile": r.profile,
            "account": r.account,
            "host": r.host,
            "plan": r.plan,
            "observed_at": r.observed_at,
            "collected_at": r.collected_at,
            "source_age_s": r.source_age_s,
            "buckets": r.buckets,
            "exhaustion": r.exhaustion,
            "limit_reached": r.limit_reached,
            "unparsed": r.unparsed,
            "login": r.login,
            "user": r.user,
            "signed_in": true
        }),
    )
}

/// The bridge of `host`: each host's has an identity of its own (`bridge.<host>`).
fn bridge_of(bus: &MemoryHub, host: &str) -> impl Hub + Clone + use<> {
    bus.unit("bridge", "bridge", true);
    bus.connect(&format!("bridge.{host}"))
}

fn strip_nulls(mut v: Value) -> Value {
    if let Value::Object(map) = &mut v {
        map.retain(|_, val| !val.is_null());
    }
    v
}

#[tokio::test]
async fn usage_keeps_the_newest_observation_and_labels() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    assert!(store::read_records(&hub).await.unwrap().is_empty());

    let send = |r: &AccountReading, id: &str| {
        let mut d = reading_draft(r);
        d.body = strip_nulls(d.body);
        d.id(id)
    };
    let r1 = reading("host-1", "acct-1", "20261127T100000Z");
    let m1 = bridge_of(&bus, &r1.host)
        .publish(send(&r1, "e1"))
        .await
        .unwrap();
    let msg1 = hub.fetch(&m1.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg1).await, hgl_ai_kit::Handled::Done);

    // Another login's older reading at a higher place is ignored.
    let r_old = reading("host-2", "acct-1", "20261127T090000Z");
    let m2 = bridge_of(&bus, &r_old.host)
        .publish(send(&r_old, "e2"))
        .await
        .unwrap();
    let msg2 = hub.fetch(&m2.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg2).await, hgl_ai_kit::Handled::Done);
    let got = store::read_records(&hub).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].host, "host-1");
    assert_eq!(got[0].observed_at, "20261127T100000Z");

    // Another login's equal observation is ignored as stale.
    let r_eq = reading("host-2", "acct-1", "20261127T100000Z");
    let m3 = bridge_of(&bus, &r_eq.host)
        .publish(send(&r_eq, "e3"))
        .await
        .unwrap();
    let msg3 = hub.fetch(&m3.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg3).await, hgl_ai_kit::Handled::Done);
    assert_eq!(store::read_records(&hub).await.unwrap()[0].host, "host-1");

    // Newer observation replaces host and advances place.
    let r_new = reading("host-2", "acct-1", "20261127T110000Z");
    let m4 = bridge_of(&bus, &r_new.host)
        .publish(send(&r_new, "e4"))
        .await
        .unwrap();
    let msg4 = hub.fetch(&m4.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg4).await, hgl_ai_kit::Handled::Done);
    let got = store::read_records(&hub).await.unwrap();
    assert_eq!(got[0].host, "host-2");
    assert_eq!(got[0].place, m4.place.seq);

    // Racing readings from multiple hosts: newest observed_at wins.
    let mut set = tokio::task::JoinSet::new();
    for h in 12..20u32 {
        let b = bridge_of(&bus, &format!("host-{h}"));
        let hub_c = hub.clone();
        set.spawn(async move {
            let r = reading(
                &format!("host-{h}"),
                "acct-1",
                &format!("20261127T{h}0000Z"),
            );
            let mut d = reading_draft(&r);
            d.body = strip_nulls(d.body);
            let sent = b.publish(d.id(format!("race-{h}"))).await.unwrap();
            let msg = hub_c.fetch(&sent.id).await.unwrap().unwrap();
            (msg, r)
        });
    }
    let mut msgs = Vec::new();
    for (msg, _) in set.join_all().await {
        msgs.push(msg);
    }
    for msg in msgs {
        assert_eq!(svc.handle(&ctx, &msg).await, hgl_ai_kit::Handled::Done);
    }
    let got = store::read_records(&hub).await.unwrap();
    assert_eq!(
        (got[0].host.as_str(), got[0].observed_at.as_str()),
        ("host-19", "20261127T190000Z")
    );

    // Labels apply at once (including on doc.usage.account.*) and come off cleanly.
    let account = got[0].account.clone();
    store::write_label(&hub, &account, Some("max-1"))
        .await
        .unwrap();
    assert_eq!(
        store::read_records(&hub).await.unwrap()[0].label.as_deref(),
        Some("max-1")
    );
    let raw_doc = hub.doc_get(&got[0].doc_name()).await.unwrap().unwrap();
    assert_eq!(raw_doc.value["label"], "max-1");
    assert_eq!(store::read_labels(&hub).await.unwrap().len(), 1);
    store::write_label(&hub, &account, None).await.unwrap();
    assert_eq!(store::read_records(&hub).await.unwrap()[0].label, None);
    let raw_doc = hub.doc_get(&got[0].doc_name()).await.unwrap().unwrap();
    assert!(raw_doc.value.get("label").is_none());
    assert!(
        store::write_label(&hub, "not-hex", Some("x"))
            .await
            .is_err()
    );
    assert!(
        store::write_label(&hub, &account, Some("a@b"))
            .await
            .is_err()
    );

    // Exhaustion inheritance and post-reset clearing.
    let mut spent = reading("host-19", "acct-1", "20261128T190000Z");
    spent.buckets[0].used_pct = 100.0;
    spent.buckets[0].resets_at = Some("20261128T200000Z".into());
    let spent_rec = record_from(&spent, 100);
    let low = reading("host-20", "acct-1", "20261128T195959Z");
    let low_rec = match fold_reading(Some(&spent_rec), &low, 101, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    assert_eq!(low_rec.buckets, low.buckets);
    assert_eq!(low_rec.exhaustion[0].resets_at, "20261128T200000Z");
    let after_reset = reading("host-20", "acct-1", "20261128T200000Z");
    let reset_rec = match fold_reading(Some(&low_rec), &after_reset, 102, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    assert!(reset_rec.exhaustion.is_empty());
}

#[tokio::test]
async fn usage_labels_come_off_even_when_reading_carries_none() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let r = reading("host-1", "acct-label", "20261127T100000Z");
    let mut rec = record_from(&r, 1);
    rec.label = Some("old".into());
    hub.doc_create(&rec.doc_name(), serde_json::to_value(&rec).unwrap())
        .await
        .unwrap();
    // No live label doc in force: read_records overlays None.
    assert_eq!(store::read_records(&hub).await.unwrap()[0].label, None);
    store::write_label(&hub, &rec.account, Some("max-1"))
        .await
        .unwrap();
    assert_eq!(
        store::read_records(&hub).await.unwrap()[0].label.as_deref(),
        Some("max-1")
    );
    store::write_label(&hub, &rec.account, None).await.unwrap();
    assert_eq!(store::read_records(&hub).await.unwrap()[0].label, None);
}

#[tokio::test]
async fn usage_supersedes_same_login_and_forgets() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let put = |r: &AccountReading, place: u64| {
        let hub = hub.clone();
        let rec = record_from(r, place);
        async move {
            hub.doc_create(&rec.doc_name(), serde_json::to_value(&rec).unwrap())
                .await
                .unwrap();
            let marked = store::supersede(&hub, &rec).await.unwrap();
            (rec, marked)
        }
    };

    let old = reading("host-1", "old", "20261127T100000Z");
    let elsewhere = reading("host-2", "elsewhere", "20261127T100000Z");
    let mut other_login = reading("host-1", "other-login", "20261127T100000Z");
    other_login.login = "codex-b".into();
    let mut other_user = reading("host-1", "other-user", "20261127T100000Z");
    other_user.user = "other".into();
    let mut profiled = reading("host-1", "profiled", "20261127T100000Z");
    profiled.profile = Some("demo".into());
    let mut other_runtime = reading("host-1", "other-rt", "20261127T100000Z");
    other_runtime.runtime = Runtime::Claude;

    let (old_rec, m) = put(&old, 1).await;
    assert!(m.is_empty());
    let (elsewhere_rec, m) = put(&elsewhere, 2).await;
    assert!(m.is_empty());
    let (other_login_rec, m) = put(&other_login, 3).await;
    assert!(m.is_empty());
    let (other_user_rec, m) = put(&other_user, 4).await;
    assert!(m.is_empty());
    let (profiled_rec, m) = put(&profiled, 5).await;
    assert!(m.is_empty());
    let (other_runtime_rec, m) = put(&other_runtime, 6).await;
    assert!(m.is_empty());

    let current = reading("host-1", "current", "20261127T110000Z");
    let (current_rec, marked) = put(&current, 7).await;
    assert_eq!(marked, [old_rec.key()]);
    assert!(
        store::supersede(&hub, &current_rec)
            .await
            .unwrap()
            .is_empty()
    );

    let all: std::collections::BTreeMap<_, _> = store::read_records(&hub)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.key(), r))
        .collect();
    assert_eq!(
        all[&old_rec.key()].replaced_by.as_deref(),
        Some(current_rec.account.as_str())
    );
    assert_eq!(all[&old_rec.key()].observed_at, old_rec.observed_at);
    for rec in [
        &elsewhere_rec,
        &other_login_rec,
        &other_user_rec,
        &profiled_rec,
        &other_runtime_rec,
        &current_rec,
    ] {
        assert_eq!(all[&rec.key()].replaced_by, None, "{}", rec.key());
    }

    // Returning login clears replaced_by and marks the newer account replaced.
    let back = reading("host-1", "old", "20261127T120000Z");
    let (held_old, rev) = store::load_record(&hub, &old_rec.doc_name())
        .await
        .unwrap()
        .unwrap();
    let back_rec = match fold_reading(Some(&held_old), &back, 8, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    hub.doc_update(
        &back_rec.doc_name(),
        serde_json::to_value(&back_rec).unwrap(),
        rev,
    )
    .await
    .unwrap();
    assert_eq!(
        store::supersede(&hub, &back_rec).await.unwrap(),
        [current_rec.key()]
    );
    let all: std::collections::BTreeMap<_, _> = store::read_records(&hub)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.key(), r))
        .collect();
    assert_eq!(all[&old_rec.key()].replaced_by, None);
    assert_eq!(
        all[&current_rec.key()].replaced_by.as_deref(),
        Some(back_rec.account.as_str())
    );

    // Forget hides the account; label stays; a newer reading restores visibility.
    store::write_label(&hub, &other_runtime_rec.account, Some("keep"))
        .await
        .unwrap();
    assert_eq!(
        store::forget_account(&hub, &current_rec.account)
            .await
            .unwrap(),
        [current_rec.key()]
    );
    assert!(
        store::forget_account(&hub, &current_rec.account)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !store::read_records(&hub)
            .await
            .unwrap()
            .iter()
            .any(|r| r.account == current_rec.account)
    );
    assert_eq!(store::read_labels(&hub).await.unwrap().len(), 1);
    assert!(store::forget_account(&hub, "not-hex").await.is_err());

    let (held_curr, rev) = store::load_record(&hub, &current_rec.doc_name())
        .await
        .unwrap()
        .unwrap();
    let refreshed = reading("host-1", "current", "20261127T130000Z");
    let refreshed_rec = match fold_reading(Some(&held_curr), &refreshed, 9, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    hub.doc_update(
        &refreshed_rec.doc_name(),
        serde_json::to_value(&refreshed_rec).unwrap(),
        rev,
    )
    .await
    .unwrap();
    assert!(
        store::read_records(&hub)
            .await
            .unwrap()
            .iter()
            .any(|r| r.account == current_rec.account && r.place == 9)
    );
}

#[tokio::test]
async fn usage_late_logins_and_same_second_ties() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let report = |r: &AccountReading, place: u64| {
        let hub = hub.clone();
        let r = r.clone();
        async move {
            let name = usage_doc_name(r.runtime, &r.account);
            let current = store::load_record(&hub, &name).await.unwrap();
            let prev = current.as_ref().map(|(rec, _)| rec);
            let rec = match fold_reading(prev, &r, place, None).unwrap() {
                FoldOutcome::Write(rec) => {
                    match current {
                        None => {
                            hub.doc_create(&name, serde_json::to_value(&*rec).unwrap())
                                .await
                                .unwrap();
                        }
                        Some((_, rev)) => {
                            hub.doc_update(&name, serde_json::to_value(&*rec).unwrap(), rev)
                                .await
                                .unwrap();
                        }
                    }
                    *rec
                }
                FoldOutcome::Redelivered | FoldOutcome::Ignored => {
                    return (Vec::new(), r.account);
                }
            };
            (store::supersede(&hub, &rec).await.unwrap(), rec.account)
        }
    };
    let marks = |all: Vec<UsageRecord>| {
        all.into_iter()
            .map(|r| (r.key(), r.replaced_by))
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    // Out of order: b (place 2) lands before a (place 1). a marks itself replaced by b.
    let a = reading("host-1", "late-a", "20261127T100000Z");
    let b = reading("host-1", "late-b", "20261127T110000Z");
    assert!(report(&b, 2).await.0.is_empty());
    let (marked, _) = report(&a, 1).await;
    assert_eq!(marked, [format!("codex.{}", a.account)]);
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(m[&format!("codex.{}", b.account)], None);
    assert_eq!(
        m[&format!("codex.{}", a.account)].as_deref(),
        Some(b.account.as_str())
    );

    // Multiple later logins: picks the latest (c at place 13 over b at place 12).
    let z = reading("host-m", "z", "20261127T090000Z");
    let b2 = reading("host-m", "b2", "20261127T110000Z");
    let c2 = reading("host-m", "c2", "20261127T120000Z");
    let a2 = reading("host-m", "a2", "20261127T100000Z");
    report(&z, 10).await;
    report(&b2, 12).await;
    report(&c2, 13).await;
    let (marked, _) = report(&a2, 11).await;
    assert_eq!(marked, [format!("codex.{}", a2.account)]);
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(
        m[&format!("codex.{}", a2.account)].as_deref(),
        Some(c2.account.as_str())
    );
    assert_eq!(m[&format!("codex.{}", c2.account)], None);

    // Same second: higher place stays unmarked.
    let s1 = reading("host-tie", "s1", "20261127T140000Z");
    let s2 = reading("host-tie", "s2", "20261127T140000Z");
    assert!(report(&s1, 20).await.0.is_empty());
    let (marked, _) = report(&s2, 21).await;
    assert_eq!(marked, [format!("codex.{}", s1.account)]);
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(
        m[&format!("codex.{}", s1.account)].as_deref(),
        Some(s2.account.as_str())
    );
    assert_eq!(m[&format!("codex.{}", s2.account)], None);

    // Same-second out-of-order supersede: s1 superseded first marks itself replaced by s2.
    let d = reading("host-same", "d", "20261127T150000Z");
    let e = reading("host-same", "e", "20261127T150000Z");
    let rd = record_from(&d, 30);
    let re = record_from(&e, 31);
    hub.doc_create(&rd.doc_name(), serde_json::to_value(&rd).unwrap())
        .await
        .unwrap();
    hub.doc_create(&re.doc_name(), serde_json::to_value(&re).unwrap())
        .await
        .unwrap();
    assert_eq!(store::supersede(&hub, &rd).await.unwrap(), [rd.key()]);
    assert!(store::supersede(&hub, &re).await.unwrap().is_empty());
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(m[&rd.key()].as_deref(), Some(re.account.as_str()));
    assert_eq!(m[&re.key()], None);

    // Out-of-order against two later same-second logins picks the unmarked one.
    let s1 = reading("host-tie-newer", "tn1", "20261127T110000Z");
    let s2 = reading("host-tie-newer", "tn2", "20261127T110000Z");
    let early = reading("host-tie-newer", "tne", "20261127T100000Z");
    report(&s1, 41).await;
    assert_eq!(report(&s2, 42).await.0, [format!("codex.{}", s1.account)]);
    assert_eq!(
        report(&early, 40).await.0,
        [format!("codex.{}", early.account)]
    );
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(
        m[&format!("codex.{}", early.account)].as_deref(),
        Some(s2.account.as_str())
    );
    assert_eq!(
        m[&format!("codex.{}", s1.account)].as_deref(),
        Some(s2.account.as_str())
    );
    assert_eq!(m[&format!("codex.{}", s2.account)], None);

    // An account's own earlier reading marks nothing.
    let mid = reading("host-self", "v", "20261127T110000Z");
    let newer_self = reading("host-self", "u", "20261127T120000Z");
    let old_self = reading("host-self", "u", "20261127T100000Z");
    report(&mid, 50).await;
    report(&newer_self, 51).await;
    assert!(report(&old_self, 49).await.0.is_empty());
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(m[&format!("codex.{}", newer_self.account)], None);
    assert_eq!(
        m[&format!("codex.{}", mid.account)].as_deref(),
        Some(newer_self.account.as_str())
    );

    // Forgotten records are skipped by supersede and cannot mark a live login replaced.
    let gone = reading("host-fg", "fg-old", "20261127T180000Z");
    report(&gone, 60).await;
    assert_eq!(
        store::forget_account(&hub, &gone.account).await.unwrap(),
        [format!("codex.{}", gone.account)]
    );
    let live = reading("host-fg", "fg-live", "20261127T170000Z");
    assert!(report(&live, 59).await.0.is_empty());
    let m = marks(store::read_records(&hub).await.unwrap());
    assert_eq!(m[&format!("codex.{}", live.account)], None);

    // Concurrent 3-way out-of-order and same-second races through UsageService.
    let svc = Arc::new(UsageService::default());
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };
    for round in 0..8u32 {
        let host = format!("race3-{round}");
        let t1 = reading(&host, &format!("r1-{round}"), "20261127T140000Z");
        let t2 = reading(&host, &format!("r2-{round}"), "20261127T150000Z");
        let t3 = reading(&host, &format!("r3-{round}"), "20261127T160000Z");
        let mut set = tokio::task::JoinSet::new();
        for (idx, r) in [t3.clone(), t1.clone(), t2.clone()].into_iter().enumerate() {
            let svc = svc.clone();
            let ctx = ctx.clone();
            let bridge = bridge_of(&bus, &host);
            let hub = hub.clone();
            set.spawn(async move {
                let mut d = reading_draft(&r);
                d.body = strip_nulls(d.body);
                let sent = bridge
                    .publish(d.id(format!("r3-{round}-{idx}")))
                    .await
                    .unwrap();
                let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
                assert_eq!(svc.handle(&ctx, &msg).await, hgl_ai_kit::Handled::Done);
                (sent.place.seq, r.account)
            });
        }
        let current = set.join_all().await.into_iter().max().unwrap().1;
        let m = marks(store::read_records(&hub).await.unwrap());
        for r in [&t1, &t2, &t3] {
            assert_eq!(
                m[&format!("codex.{}", r.account)].is_none(),
                r.account == current,
                "round {round}"
            );
        }
    }
    for round in 0..8u32 {
        let host = format!("tie3-{round}");
        let triple = [
            reading(&host, &format!("x-{round}"), "20261127T180000Z"),
            reading(&host, &format!("y-{round}"), "20261127T180000Z"),
            reading(&host, &format!("z-{round}"), "20261127T180000Z"),
        ];
        let mut set = tokio::task::JoinSet::new();
        for (idx, r) in triple.iter().cloned().enumerate() {
            let svc = svc.clone();
            let ctx = ctx.clone();
            let bridge = bridge_of(&bus, &host);
            let hub = hub.clone();
            set.spawn(async move {
                let mut d = reading_draft(&r);
                d.body = strip_nulls(d.body);
                let sent = bridge
                    .publish(d.id(format!("t3-{round}-{idx}")))
                    .await
                    .unwrap();
                let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
                assert_eq!(svc.handle(&ctx, &msg).await, hgl_ai_kit::Handled::Done);
            });
        }
        set.join_all().await;
        let m = marks(store::read_records(&hub).await.unwrap());
        let unmarked = triple
            .iter()
            .filter(|r| m[&format!("codex.{}", r.account)].is_none())
            .count();
        assert_eq!(unmarked, 1, "round {round}");
    }
}

#[test]
fn rewrite_holds_exhaustion_and_scoped_limit_set_aside_match_contract_examples() {
    // 1. Base reading with 5h exhausted and limit_reached = "secondary".
    let base = UsageRecord {
        runtime: Runtime::Codex,
        profile: None,
        account: "0a1b2c3d4e5f".into(),
        label: None,
        host: "host-1".into(),
        plan: None,
        observed_at: "20261218T180000Z".into(),
        collected_at: "20261218T180100Z".into(),
        source_age_s: 60,
        buckets: vec![
            UsageBucket {
                scope: "all".into(),
                window: "5h".into(),
                used_pct: 100.0,
                resets_at: Some("20261218T200000Z".into()),
            },
            UsageBucket {
                scope: "all".into(),
                window: "week".into(),
                used_pct: 100.0,
                resets_at: Some("20261221T000000Z".into()),
            },
        ],
        exhaustion: vec![
            UsageExhaustion {
                scope: "all".into(),
                window: "5h".into(),
                observed_at: "20261218T173000Z".into(),
                resets_at: "20261218T200000Z".into(),
                plan: None,
            },
            UsageExhaustion {
                scope: "all".into(),
                window: "week".into(),
                observed_at: "20261218T173000Z".into(),
                resets_at: "20261221T000000Z".into(),
                plan: None,
            },
        ],
        limit_reached: Some("secondary".into()),
        unparsed: vec![],
        replaced_by: None,
        forecast: vec![],
        operator: None,
        place: 88900,
        login: None,
        user: None,
    };

    // Rewrite week to 40%: removes week exhaustion, sets aside "secondary".
    let mut after_ov1 = apply_rewrite(
        &base,
        "ov-20261218-080",
        &[UsageBucket {
            scope: "all".into(),
            window: "week".into(),
            used_pct: 40.0,
            resets_at: Some("20261221T000000Z".into()),
        }],
    )
    .unwrap();
    assert!(advance_override_place(
        &mut after_ov1,
        "ov-20261218-080",
        88910
    ));
    assert_eq!(after_ov1.place, 88910);
    assert_eq!(after_ov1.limit_reached, None);
    assert_eq!(after_ov1.exhaustion.len(), 1);
    assert_eq!(after_ov1.exhaustion[0].window, "5h");
    assert_eq!(
        after_ov1.operator,
        Some(OperatorHold {
            windows: vec![OperatorWindow {
                scope: "all".into(),
                window: "week".into(),
                until: "20261221T000000Z".into(),
                request: "ov-20261218-080".into(),
                place: 88910,
            }],
            limit_reached: vec![OperatorLimit {
                limit: "secondary".into(),
                request: "ov-20261218-080".into(),
                place: 88910,
            }],
        })
    );

    // Earlier reading coming late (place < 88910) is ignored.
    let late = AccountReading {
        runtime: Runtime::Codex,
        profile: None,
        account: "0a1b2c3d4e5f".into(),
        host: "host-1".into(),
        plan: None,
        observed_at: "20261218T183000Z".into(),
        collected_at: "20261218T183100Z".into(),
        source_age_s: 60,
        buckets: vec![UsageBucket {
            scope: "all".into(),
            window: "week".into(),
            used_pct: 99.0,
            resets_at: Some("20261221T000000Z".into()),
        }],
        exhaustion: vec![],
        limit_reached: Some("secondary".into()),
        unparsed: vec![],
        login: "codex-a".into(),
        user: "agent".into(),
    };
    assert_eq!(
        fold_reading(Some(&after_ov1), &late, 88905, None).unwrap(),
        FoldOutcome::Ignored
    );

    // Reading inside hold with same set-aside limit keeps week=40 and clears "secondary".
    let in_hold = AccountReading {
        observed_at: "20261218T190000Z".into(),
        collected_at: "20261218T190100Z".into(),
        buckets: vec![
            UsageBucket {
                scope: "all".into(),
                window: "5h".into(),
                used_pct: 100.0,
                resets_at: Some("20261218T200000Z".into()),
            },
            UsageBucket {
                scope: "all".into(),
                window: "week".into(),
                used_pct: 100.0,
                resets_at: Some("20261221T000000Z".into()),
            },
        ],
        exhaustion: vec![UsageExhaustion {
            scope: "all".into(),
            window: "week".into(),
            observed_at: "20261218T190000Z".into(),
            resets_at: "20261221T000000Z".into(),
            plan: None,
        }],
        limit_reached: Some("secondary".into()),
        ..late.clone()
    };
    let after_in_hold = match fold_reading(Some(&after_ov1), &in_hold, 88950, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    assert_eq!(after_in_hold.buckets[1].used_pct, 40.0);
    assert_eq!(after_in_hold.exhaustion.len(), 1);
    assert_eq!(after_in_hold.exhaustion[0].window, "5h");
    assert_eq!(after_in_hold.limit_reached, None);

    // Reading with another limit ("primary") keeps "primary" while "secondary" stays aside.
    let other_limit = AccountReading {
        observed_at: "20261218T193000Z".into(),
        collected_at: "20261218T193100Z".into(),
        limit_reached: Some("primary".into()),
        ..in_hold.clone()
    };
    let after_other = match fold_reading(Some(&after_in_hold), &other_limit, 88960, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    assert_eq!(after_other.limit_reached.as_deref(), Some("primary"));

    // Second rewrite on 5h sets aside "primary" while preserving week hold and "secondary".
    let mut after_ov2 = apply_rewrite(
        &after_other,
        "ov-20261218-090",
        &[UsageBucket {
            scope: "all".into(),
            window: "5h".into(),
            used_pct: 30.0,
            resets_at: Some("20261218T200000Z".into()),
        }],
    )
    .unwrap();
    assert!(advance_override_place(
        &mut after_ov2,
        "ov-20261218-090",
        88970
    ));
    assert_eq!(after_ov2.limit_reached, None);
    assert!(after_ov2.exhaustion.is_empty());
    assert_eq!(after_ov2.operator.as_ref().unwrap().limit_reached.len(), 2);

    // After 5h hold ends (20:30 >= 20:00), "primary" set-aside ends while week hold and
    // "secondary" set-aside stay in force.
    let after_5h_end = AccountReading {
        observed_at: "20261218T203000Z".into(),
        collected_at: "20261218T203100Z".into(),
        buckets: vec![
            UsageBucket {
                scope: "all".into(),
                window: "5h".into(),
                used_pct: 12.0,
                resets_at: Some("20261219T013000Z".into()),
            },
            UsageBucket {
                scope: "all".into(),
                window: "week".into(),
                used_pct: 95.0,
                resets_at: Some("20261221T000000Z".into()),
            },
        ],
        exhaustion: vec![],
        limit_reached: Some("primary".into()),
        ..other_limit
    };
    let final_rec = match fold_reading(Some(&after_ov2), &after_5h_end, 89000, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    assert_eq!(final_rec.buckets[0].used_pct, 12.0);
    assert_eq!(final_rec.buckets[1].used_pct, 40.0);
    assert_eq!(final_rec.limit_reached.as_deref(), Some("primary"));
    let op = final_rec.operator.as_ref().unwrap();
    assert_eq!(op.windows.len(), 1);
    assert_eq!(op.windows[0].window, "week");
    assert_eq!(op.limit_reached.len(), 1);
    assert_eq!(op.limit_reached[0].limit, "secondary");

    // Once the week hold ends too, operator disappears completely.
    let all_released = AccountReading {
        observed_at: "20261221T000000Z".into(),
        collected_at: "20261221T000100Z".into(),
        limit_reached: Some("secondary".into()),
        ..after_5h_end
    };
    let released = match fold_reading(Some(&final_rec), &all_released, 89100, None).unwrap() {
        FoldOutcome::Write(r) => *r,
        other => panic!("{other:?}"),
    };
    assert!(released.operator.is_none());
    assert_eq!(released.buckets[1].used_pct, 95.0);
    assert_eq!(released.limit_reached.as_deref(), Some("secondary"));
}

#[test]
fn replay_of_reading_and_rewrite_events_is_deterministic() {
    let r1 = reading("host-1", "det", "20261218T160000Z");
    let r2 = AccountReading {
        observed_at: "20261218T170000Z".into(),
        collected_at: "20261218T170100Z".into(),
        buckets: vec![UsageBucket {
            scope: "all".into(),
            window: "5h".into(),
            used_pct: 100.0,
            resets_at: Some("20261218T200000Z".into()),
        }],
        limit_reached: Some("primary".into()),
        ..r1.clone()
    };
    let run = || {
        let s1 = record_from(&r1, 1);
        let s2 = match fold_reading(Some(&s1), &r2, 2, None).unwrap() {
            FoldOutcome::Write(r) => *r,
            other => panic!("{other:?}"),
        };
        let mut s3 = apply_rewrite(
            &s2,
            "ov-det",
            &[UsageBucket {
                scope: "all".into(),
                window: "5h".into(),
                used_pct: 5.0,
                resets_at: Some("20261218T200000Z".into()),
            }],
        )
        .unwrap();
        advance_override_place(&mut s3, "ov-det", 3);
        // Replaying event 2 after rewrite 3 leaves state unchanged.
        assert_eq!(
            fold_reading(Some(&s3), &r2, 2, None).unwrap(),
            FoldOutcome::Ignored
        );
        s3
    };
    assert_eq!(run(), run());
}

#[tokio::test]
async fn rewrite_recovers_from_pending_journal_and_is_idempotent() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    let r = reading("host-1", "recover", "20261218T160000Z");
    let rec = record_from(&r, 10);
    let target = rec.doc_name();
    let before_val = serde_json::to_value(&rec).unwrap();
    let before_rev = hub.doc_create(&target, before_val.clone()).await.unwrap();
    let after_rec = apply_rewrite(
        &rec,
        "ov-recover",
        &[UsageBucket {
            scope: "all".into(),
            window: "5h".into(),
            used_pct: 0.0,
            resets_at: Some("20261218T200000Z".into()),
        }],
    )
    .unwrap();
    let after_val = serde_json::to_value(&after_rec).unwrap();

    // Simulate crash after writing Pending journal and before updating target.
    let buckets = vec![UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 0.0,
        resets_at: Some("20261218T200000Z".into()),
    }];
    hub.doc_create(
        &rewrite_doc_name("ov-recover"),
        json!({
            "state": "pending",
            "target": target,
            "request_id": "ov-recover",
            "buckets": buckets,
            "before_rev": before_rev.0,
            "before": before_val,
            "after": after_val,
        }),
    )
    .await
    .unwrap();

    let body = json!({
        "way": "rewrite",
        "item": { "runtime": "codex", "id": r.account },
        "reason": "stale reading",
        "value": {
            "buckets": [{
                "scope": "all",
                "window": "5h",
                "used_pct": 0,
                "resets_at": "20261218T200000Z"
            }]
        }
    });
    let ov: hgl_ai_kit::Override = serde_json::from_value(body.clone()).unwrap();
    let req = Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": "ov-recover",
                "kind": "req.usage.override",
                "v": 1,
                "time": "20261218T170000Z",
                "sender": "operator"
            },
            "body": body
        }))
        .unwrap(),
        Place::new("REQ", 1),
    )
    .unwrap();
    let first = svc.way(&ctx, &req, &ov).await;
    let second = svc.way(&ctx, &req, &ov).await;
    assert_eq!(first, second);
    assert!(matches!(first, hgl_ai_kit::WayOutcome::Done(_)));
    let updated: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(updated.buckets[0].used_pct, 0.0);
    assert_eq!(updated.place, 10);

    // Override event on EVT lifts doc.place and operator.windows[0].place to EVT/12.
    let ov_evt = Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": "evt-ov-recover",
                "kind": "evt.usage.override",
                "v": 1,
                "time": "20261218T170001Z",
                "sender": "usage"
            },
            "body": {
                "request": "ov-recover",
                "by": "operator",
                "way": "rewrite",
                "item": { "runtime": "codex", "id": r.account },
                "reason": "stale reading",
                "outcome": "done"
            }
        }))
        .unwrap(),
        Place::new("EVT", 12),
    )
    .unwrap();
    assert_eq!(svc.handle(&ctx, &ov_evt).await, hgl_ai_kit::Handled::Done);
    let lifted: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(lifted.place, 12);
    assert_eq!(lifted.operator.unwrap().windows[0].place, 12);
}

#[test]
fn the_group_word_alone_does_not_start_the_service() {
    for line in ["", "serve", "usage serve"] {
        assert!(command::serves(&words(line)).unwrap(), "{line:?}");
    }
    for line in ["show", "usage show", "usage override", "serve now"] {
        assert!(!command::serves(&words(line)).unwrap(), "{line:?}");
    }
    let err = command::serves(&words("usage")).unwrap_err();
    assert_eq!(exit_code_for(&err), 2);
    assert!(err.to_string().starts_with("usage: hgl-ai usage <serve|"));
}

#[tokio::test]
async fn signed_in_false_and_cli_commands() {
    let clock = Arc::new(ScriptedClock::new(parse_stamp("20261218T170000Z").unwrap()));
    let bus = MemoryHub::new(clock);
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    // signed_in: false succeeds and creates no document.
    let signed_out = Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": "out-1",
                "kind": "evt.bridge.account",
                "v": 1,
                "time": "20261218T170000Z",
                "sender": "bridge.host-1"
            },
            "body": {
                "login": "claude-b",
                "user": "agent",
                "signed_in": false,
                "runtime": "claude"
            }
        }))
        .unwrap(),
        Place::new("EVT", 1),
    )
    .unwrap();
    assert_eq!(
        svc.handle(&ctx, &signed_out).await,
        hgl_ai_kit::Handled::Done
    );
    assert!(hub.doc_keys("doc.usage.account.").await.unwrap().is_empty());

    assert_eq!(
        command::run(&hub, &["show".into()]).await.unwrap().text,
        "no usage records\n"
    );

    let r = reading("host-1", "cli-acct", "20261218T160000Z");
    let rec = record_from(&r, 2);
    hub.doc_create(&rec.doc_name(), serde_json::to_value(&rec).unwrap())
        .await
        .unwrap();

    let labelled = command::run(
        &hub,
        &[
            "usage".into(),
            "label".into(),
            r.account.clone(),
            "team-gpt".into(),
        ],
    )
    .await
    .unwrap();
    assert_eq!(labelled.text, format!("{} labelled team-gpt\n", r.account));

    let shown = command::run(&hub, &["show".into()]).await.unwrap();
    assert!(shown.text.contains("team-gpt"), "{}", shown.text);
    assert!(shown.value["records"][0]["buckets"][0]["hours_to_reset"].is_number());

    let unlabelled = command::run(&hub, &["label".into(), r.account.clone(), "".into()])
        .await
        .unwrap();
    assert_eq!(unlabelled.text, format!("{} unlabelled\n", r.account));
    assert!(
        !command::run(&hub, &["show".into()])
            .await
            .unwrap()
            .text
            .contains("team-gpt")
    );

    let forgotten = command::run(&hub, &["forget".into(), r.account.clone()])
        .await
        .unwrap();
    assert_eq!(
        forgotten.text,
        format!("{} forgotten: {}\n", r.account, rec.key())
    );
    let err = command::run(&hub, &["forget".into(), r.account.clone()])
        .await
        .unwrap_err();
    assert_eq!(exit_code_for(&err), 1);

    let bad_args = command::run(&hub, &["unknown".into()]).await.unwrap_err();
    assert_eq!(exit_code_for(&bad_args), 2);
}

#[test]
fn rewrite_edge_cases_and_sanitization() {
    let r = reading("host-1", "edge", "20261218T160000Z");
    let mut rec = record_from(&r, 10);
    rec.limit_reached = Some("secondary".into());
    rec.unparsed = vec!["bad\x1b[31mline\nnext".into()];

    assert!(apply_rewrite(&rec, "ov-empty", &[]).is_err());
    let dup = UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 10.0,
        resets_at: Some("20261218T200000Z".into()),
    };
    assert!(apply_rewrite(&rec, "ov-dup", &[dup.clone(), dup]).is_err());

    let mut ov1 = apply_rewrite(
        &rec,
        "ov-1",
        &[UsageBucket {
            scope: "all".into(),
            window: "5h".into(),
            used_pct: 10.0,
            resets_at: Some("20261218T200000Z".into()),
        }],
    )
    .unwrap();
    advance_override_place(&mut ov1, "ov-1", 11);
    assert_eq!(ov1.operator.as_ref().unwrap().limit_reached.len(), 1);

    // Replacing ov-1's only window ends ov-1's set-aside limit.
    let ov2 = apply_rewrite(
        &ov1,
        "ov-2",
        &[UsageBucket {
            scope: "all".into(),
            window: "5h".into(),
            used_pct: 0.0,
            resets_at: Some("20261218T210000Z".into()),
        }],
    )
    .unwrap();
    assert!(ov2.operator.as_ref().unwrap().limit_reached.is_empty());

    let rendered = hgl_ai_usage::table(
        std::slice::from_ref(&ov2),
        parse_stamp("20261218T170000Z").unwrap(),
    );
    assert!(rendered.contains("operator hold: all 5h until 20261218T210000Z (ov-2)"));
    assert!(!rendered.contains('\x1b'));
    assert!(rendered.contains("unparsed: bad?[31mline?next"));

    // Verify fields consumed by coordinator rotation.rs.
    let json = serde_json::to_value(&ov2).unwrap();
    for field in [
        "place",
        "runtime",
        "account",
        "host",
        "login",
        "user",
        "observed_at",
        "collected_at",
        "buckets",
    ] {
        assert!(json.get(field).is_some(), "missing {field}: {json}");
    }
}

#[tokio::test]
async fn rewrite_recomputes_when_target_moved_and_reading_redelivery_supersedes() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    let r1 = reading("host-race", "acct-old", "20261218T160000Z");
    let r2 = reading("host-race", "acct-new", "20261218T170000Z");
    let rec1 = record_from(&r1, 1);
    let rec2 = record_from(&r2, 1);
    hub.doc_create(&rec1.doc_name(), serde_json::to_value(&rec1).unwrap())
        .await
        .unwrap();
    hub.doc_create(&rec2.doc_name(), serde_json::to_value(&rec2).unwrap())
        .await
        .unwrap();

    // Simulate redelivery of r2 at its own place after a crash before supersede ran.
    for (r, id) in [(&r1, "deliv-r1"), (&r2, "redeliv-r2")] {
        let mut d = reading_draft(r);
        d.body = strip_nulls(d.body);
        bridge_of(&bus, &r.host).publish(d.id(id)).await.unwrap();
    }
    let sent = hub.fetch("redeliv-r2").await.unwrap().unwrap();
    // The doc has the exact place of that reading.
    let mut rec2_at_place = rec2.clone();
    rec2_at_place.place = sent.place.seq;
    let rev = hub
        .doc_get(&rec2.doc_name())
        .await
        .unwrap()
        .unwrap()
        .revision;
    hub.doc_update(
        &rec2.doc_name(),
        serde_json::to_value(&rec2_at_place).unwrap(),
        rev,
    )
    .await
    .unwrap();
    assert_eq!(svc.handle(&ctx, &sent).await, hgl_ai_kit::Handled::Done);
    let old_after: UsageRecord =
        serde_json::from_value(hub.doc_get(&rec1.doc_name()).await.unwrap().unwrap().value)
            .unwrap();
    assert_eq!(old_after.replaced_by.as_deref(), Some(r2.account.as_str()));

    // Pending journal pointing at an old revision while target moved concurrently.
    let target = rec2.doc_name();
    let stale_before = serde_json::to_value(&rec2).unwrap();
    let recompute_buckets = vec![UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 15.0,
        resets_at: Some("20261218T200000Z".into()),
    }];
    hub.doc_create(
        &rewrite_doc_name("ov-recompute"),
        json!({
            "state": "pending",
            "target": target,
            "request_id": "ov-recompute",
            "buckets": recompute_buckets,
            "before_rev": rev.0,
            "before": stale_before,
            "after": stale_before,
        }),
    )
    .await
    .unwrap();
    let body = json!({
        "way": "rewrite",
        "item": { "runtime": "codex", "id": r2.account },
        "reason": "recompute after concurrent reading",
        "value": {
            "buckets": [{
                "scope": "all",
                "window": "5h",
                "used_pct": 15,
                "resets_at": "20261218T200000Z"
            }]
        }
    });
    let ov: hgl_ai_kit::Override = serde_json::from_value(body.clone()).unwrap();
    let req = Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": "ov-recompute",
                "kind": "req.usage.override",
                "v": 1,
                "time": "20261218T171000Z",
                "sender": "operator"
            },
            "body": body
        }))
        .unwrap(),
        Place::new("REQ", 2),
    )
    .unwrap();
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let updated: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(updated.buckets[0].used_pct, 15.0);
    assert_eq!(updated.place, sent.place.seq);
    assert_eq!(updated.operator.unwrap().windows[0].request, "ov-recompute");
}

fn rewrite_req(
    id: &str,
    runtime: &str,
    account: &str,
    used_pct: f64,
    resets_at: &str,
) -> (Message, hgl_ai_kit::Override) {
    let body = json!({
        "way": "rewrite",
        "item": { "runtime": runtime, "id": account },
        "reason": "test rewrite",
        "value": {
            "buckets": [{
                "scope": "all",
                "window": "5h",
                "used_pct": used_pct,
                "resets_at": resets_at
            }]
        }
    });
    let ov: hgl_ai_kit::Override = serde_json::from_value(body.clone()).unwrap();
    let req = Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": id,
                "kind": "req.usage.override",
                "v": 1,
                "time": "20261218T170000Z",
                "sender": "operator"
            },
            "body": body
        }))
        .unwrap(),
        Place::new("REQ", 1),
    )
    .unwrap();
    (req, ov)
}

/// Wrapper hub that injects a single `Unreachable` error on `doc_get` or drops one
/// `doc_update` ack after committing the write to the underlying hub. It allows bounded reads only for spent events, and no `fetch` where `fail_get` names that.
struct FaultHub {
    inner: Arc<dyn Hub>,
    fail_get: std::sync::Mutex<Option<String>>,
    lose_create_ack: std::sync::Mutex<Option<String>>,
    lose_update_ack: std::sync::Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl Hub for FaultHub {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn host(&self) -> Option<&str> {
        self.inner.host()
    }
    fn clock(&self) -> Arc<dyn hgl_ai_kit::Clock> {
        self.inner.clock()
    }
    async fn publish(&self, event: Draft) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.inner.publish(event).await
    }
    async fn send_note(
        &self,
        seat: &str,
        note: Draft,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.inner.send_note(seat, note).await
    }
    async fn send_note_to(
        &self,
        seat: &hgl_ai_kit::Seat,
        note: Draft,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.inner.send_note_to(seat, note).await
    }
    async fn request(
        &self,
        request: Draft,
        until: hgl_ai_kit::Time,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Answer> {
        self.inner.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
        self.inner.requests(unit).await
    }
    async fn pass(
        &self,
        request: &Message,
        host: &str,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.inner.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> hgl_ai_kit::hub::Result<()> {
        self.inner.answer(request, body).await
    }
    async fn consume(
        &self,
        durable: &str,
        filters: &[String],
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
        self.inner.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> hgl_ai_kit::hub::Result<Option<Message>> {
        if self.fail_get.lock().unwrap().as_deref() == Some("fetch") {
            return Err(hgl_ai_kit::HubError::Invalid("a read of the stream".into()));
        }
        self.inner.fetch(id).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::EventStep> {
        if filters != ["evt.usage.spent"] {
            return Err(hgl_ai_kit::HubError::Invalid(
                "unexpected bounded read".into(),
            ));
        }
        let step = self.inner.event_next(filters, after, through).await?;
        if self.fail_get.lock().unwrap().as_deref() == Some("gate-spent-read") {
            self.inner.doc_get("doc.usage.test-spent-read").await?;
        }
        Ok(step)
    }
    async fn doc_watch_all(&self, prefix: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revisions> {
        self.inner.doc_watch_all(prefix).await
    }
    async fn stream_state(&self, of: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::StreamState> {
        self.inner.stream_state(of).await
    }
    async fn settled(
        &self,
        identity: &str,
        durable: &str,
        place: &Place,
    ) -> hgl_ai_kit::hub::Result<bool> {
        self.inner.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
        let hit = {
            let mut slot = self.fail_get.lock().unwrap();
            if slot.as_deref() == Some(name) {
                *slot = None;
                true
            } else {
                false
            }
        };
        if hit {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: format!("injected read failure at {name}"),
            });
        }
        self.inner.doc_get(name).await
    }
    async fn doc_get_at(
        &self,
        name: &str,
        revision: hgl_ai_kit::Revision,
    ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
        self.inner.doc_get_at(name, revision).await
    }
    async fn doc_create(
        &self,
        name: &str,
        value: Value,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
        let rev = self.inner.doc_create(name, value).await?;
        let lose = {
            let mut slot = self.lose_create_ack.lock().unwrap();
            if slot.as_deref() == Some(name) {
                *slot = None;
                true
            } else {
                false
            }
        };
        if lose {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: format!("lost create ack at {name}"),
            });
        }
        Ok(rev)
    }
    async fn doc_update(
        &self,
        name: &str,
        value: Value,
        revision: hgl_ai_kit::Revision,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
        let res = self.inner.doc_update(name, value, revision).await?;
        let lose = {
            let mut slot = self.lose_update_ack.lock().unwrap();
            if slot.as_deref() == Some(name) {
                *slot = None;
                true
            } else {
                false
            }
        };
        if lose {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: format!("lost update ack at {name}"),
            });
        }
        Ok(res)
    }
    async fn doc_delete(
        &self,
        name: &str,
        revision: hgl_ai_kit::Revision,
    ) -> hgl_ai_kit::hub::Result<()> {
        self.inner.doc_delete(name, revision).await
    }
    async fn doc_watch(&self, name: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revisions> {
        self.inner.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> hgl_ai_kit::hub::Result<Vec<String>> {
        self.inner.doc_keys(prefix).await
    }
}

/// F1: schema-valid readings failing fold/validation return Refused and never block other accounts.
#[tokio::test]
async fn f1_invalid_schema_valid_readings_are_refused_without_blocking() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    for (idx, (host, profile, observed_at)) in [
        ("Host.A", None, "20261218T160000Z"),
        ("host-a", Some("Max_1"), "20261218T160000Z"),
        ("host-a", None, "20261399T000000Z"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = reading(host, &format!("bad-{idx}"), observed_at);
        r.profile = profile.map(str::to_owned);
        let mut d = reading_draft(&r);
        d.body = strip_nulls(d.body);
        let sent = bridge_of(&bus, "host-a")
            .publish(d.id(format!("f1-bad-{idx}")))
            .await
            .unwrap();
        let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
        assert!(
            matches!(
                svc.handle(&ctx, &msg).await,
                hgl_ai_kit::Handled::Refused(_)
            ),
            "case {idx} should be refused"
        );
    }

    let ok_r = reading("host-a", "f1-good", "20261218T160000Z");
    let mut d = reading_draft(&ok_r);
    d.body = strip_nulls(d.body);
    let sent = bridge_of(&bus, "host-a")
        .publish(d.id("f1-good"))
        .await
        .unwrap();
    let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg).await, hgl_ai_kit::Handled::Done);
    assert!(
        hub.doc_get(&usage_doc_name(Runtime::Codex, &ok_r.account))
            .await
            .unwrap()
            .is_some()
    );
}

/// F2: once Pending journal exists, cut errors or lost update acks retry to Done, never Refused.
#[tokio::test]
async fn f2_rewrite_retries_hub_errors_after_pending_journal() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    let r = reading("host-f2", "f2-acct", "20261218T160000Z");
    let rec = record_from(&r, 10);
    let target = rec.doc_name();
    hub.doc_create(&target, serde_json::to_value(&rec).unwrap())
        .await
        .unwrap();

    // Cut on the target write.
    bus.cut(&target, 0);
    let (req1, ov1) = rewrite_req("ov-f2-target", "codex", &r.account, 0.0, "20261218T200000Z");
    assert!(svc.way_or_later(&ctx, &req1, &ov1).await.is_none());
    assert!(matches!(
        svc.way(&ctx, &req1, &ov1).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let j1 = hub
        .doc_get(&rewrite_doc_name("ov-f2-target"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(j1.value["state"], "done");

    // Cut on the second journal write (after Pending create and target update).
    bus.cut(&rewrite_doc_name("ov-f2-journal"), 1);
    let (req2, ov2) = rewrite_req(
        "ov-f2-journal",
        "codex",
        &r.account,
        5.0,
        "20261218T210000Z",
    );
    assert!(svc.way_or_later(&ctx, &req2, &ov2).await.is_none());
    assert!(matches!(
        svc.way(&ctx, &req2, &ov2).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let j2 = hub
        .doc_get(&rewrite_doc_name("ov-f2-journal"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(j2.value["state"], "done");

    // Lost ack after committing target write, and after committing Done journal write.
    let fault_target = Arc::new(FaultHub {
        inner: Arc::new(hub.clone()),
        fail_get: std::sync::Mutex::new(None),
        lose_create_ack: std::sync::Mutex::new(None),
        lose_update_ack: std::sync::Mutex::new(Some(target.clone())),
    });
    let fctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: fault_target,
    };
    let (req3, ov3) = rewrite_req(
        "ov-f2-lost-target",
        "codex",
        &r.account,
        12.0,
        "20261218T220000Z",
    );
    assert!(svc.way_or_later(&fctx, &req3, &ov3).await.is_none());
    assert!(matches!(
        svc.way(&fctx, &req3, &ov3).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let j3 = hub
        .doc_get(&rewrite_doc_name("ov-f2-lost-target"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(j3.value["state"], "done");

    let j4_key = rewrite_doc_name("ov-f2-lost-journal");
    let fault_journal = Arc::new(FaultHub {
        inner: Arc::new(hub.clone()),
        fail_get: std::sync::Mutex::new(None),
        lose_create_ack: std::sync::Mutex::new(None),
        lose_update_ack: std::sync::Mutex::new(Some(j4_key.clone())),
    });
    let fctx2 = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: fault_journal,
    };
    let (req4, ov4) = rewrite_req(
        "ov-f2-lost-journal",
        "codex",
        &r.account,
        18.0,
        "20261218T230000Z",
    );
    assert!(svc.way_or_later(&fctx2, &req4, &ov4).await.is_none());
    assert!(matches!(
        svc.way(&fctx2, &req4, &ov4).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let j4 = hub.doc_get(&j4_key).await.unwrap().unwrap();
    assert_eq!(j4.value["state"], "done");
    let final_rec: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(final_rec.buckets[0].used_pct, 18.0);
}

/// F3: pending rewrite journals stopping *after* target write settle before another rewrite,
/// a reading past `until`, or startup can erase their evidence.
#[tokio::test]
async fn f3_pending_rewrite_after_target_write_never_replays_over_newer_state() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    // A previous version can still write an unindexed journal after startup.
    let running = hgl_ai_usage::start(ctx.hub.clone()).await.unwrap();
    running.stop().await.unwrap();

    // Case 1: rewrite A stops after target write; rewrite B runs; redelivered A cannot revert B.
    let r = reading("host-f3a", "f3-acct-a", "20261218T160000Z");
    let base = record_from(&r, 10);
    let target = base.doc_name();
    let before_val = serde_json::to_value(&base).unwrap();
    let before_rev = hub.doc_create(&target, before_val.clone()).await.unwrap();
    let a_buckets = vec![UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 10.0,
        resets_at: Some("20261218T200000Z".into()),
    }];
    let a_rec = apply_rewrite(&base, "ov-f3-a", &a_buckets).unwrap();
    let a_val = serde_json::to_value(&a_rec).unwrap();
    hub.doc_update(&target, a_val.clone(), before_rev)
        .await
        .unwrap();
    hub.doc_create(
        &rewrite_doc_name("ov-f3-a"),
        json!({
            "state": "pending",
            "target": target,
            "request_id": "ov-f3-a",
            "buckets": a_buckets,
            "before_rev": before_rev.0,
            "before": before_val,
            "after": a_val,
        }),
    )
    .await
    .unwrap();

    let (req_b, ov_b) = rewrite_req("ov-f3-b", "codex", &r.account, 90.0, "20261218T210000Z");
    assert!(matches!(
        svc.way(&ctx, &req_b, &ov_b).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let (req_a, ov_a) = rewrite_req("ov-f3-a", "codex", &r.account, 10.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req_a, &ov_a).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let after_a: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(after_a.buckets[0].used_pct, 90.0);
    assert_eq!(after_a.operator.unwrap().windows[0].request, "ov-f3-b");

    // Case 2: rewrite C stops after target write; reading past `until` prunes hold; redelivered C cannot restore it.
    let r2 = reading("host-f3b", "f3-acct-b", "20261218T160000Z");
    let base2 = record_from(&r2, 20);
    let target2 = base2.doc_name();
    let before2_val = serde_json::to_value(&base2).unwrap();
    let before2_rev = hub.doc_create(&target2, before2_val.clone()).await.unwrap();
    let c_buckets = vec![UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 10.0,
        resets_at: Some("20261218T200000Z".into()),
    }];
    let c_rec = apply_rewrite(&base2, "ov-f3-c", &c_buckets).unwrap();
    let c_val = serde_json::to_value(&c_rec).unwrap();
    hub.doc_update(&target2, c_val.clone(), before2_rev)
        .await
        .unwrap();
    hub.doc_create(
        &rewrite_doc_name("ov-f3-c"),
        json!({
            "state": "pending",
            "target": target2,
            "request_id": "ov-f3-c",
            "buckets": c_buckets,
            "before_rev": before2_rev.0,
            "before": before2_val,
            "after": c_val,
        }),
    )
    .await
    .unwrap();

    let mut past_until = reading("host-f3b", "f3-acct-b", "20261218T203000Z");
    past_until.buckets[0].used_pct = 55.0;
    past_until.buckets[0].resets_at = Some("20261219T013000Z".into());
    let mut d = reading_draft(&past_until);
    d.body = strip_nulls(d.body);
    let sent = bridge_of(&bus, "host-f3b")
        .publish(d.id("f3-past-until"))
        .await
        .unwrap();
    let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
    let mut msg_past = msg.clone();
    msg_past.place = Place::new("EVT", 25);
    assert_eq!(svc.handle(&ctx, &msg_past).await, hgl_ai_kit::Handled::Done);
    let (req_c, ov_c) = rewrite_req("ov-f3-c", "codex", &r2.account, 10.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req_c, &ov_c).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let after_c: UsageRecord =
        serde_json::from_value(hub.doc_get(&target2).await.unwrap().unwrap().value).unwrap();
    assert_eq!(after_c.buckets[0].used_pct, 55.0);
    assert!(after_c.operator.is_none());

    // Case 3: start() settles pending journals written before restart.
    let r3 = reading("host-f3c", "f3-acct-c", "20261218T160000Z");
    let base3 = record_from(&r3, 30);
    let target3 = base3.doc_name();
    let before3_val = serde_json::to_value(&base3).unwrap();
    let before3_rev = hub.doc_create(&target3, before3_val.clone()).await.unwrap();
    let d_buckets = vec![UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 7.0,
        resets_at: Some("20261218T200000Z".into()),
    }];
    let d_rec = apply_rewrite(&base3, "ov-f3-d", &d_buckets).unwrap();
    let d_val = serde_json::to_value(&d_rec).unwrap();
    hub.doc_update(&target3, d_val.clone(), before3_rev)
        .await
        .unwrap();
    hub.doc_create(
        &rewrite_doc_name("ov-f3-d"),
        json!({
            "state": "pending",
            "target": target3,
            "request_id": "ov-f3-d",
            "buckets": d_buckets,
            "before_rev": before3_rev.0,
            "before": before3_val,
            "after": d_val,
        }),
    )
    .await
    .unwrap();
    let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
    let settled_j = hub
        .doc_get(&rewrite_doc_name("ov-f3-d"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled_j.value["state"], "done");
    running.stop().await.unwrap();
}

/// F4: after forget, the next reading at a newer place starts with no prior fold state.
#[tokio::test]
async fn f4_forget_clears_fold_state_for_next_reading_through_handle() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    // Clock-ahead 100% reading with exhaustion, operator hold and forecast.
    let mut bad = reading("host-f4", "f4-acct", "20270101T000000Z");
    bad.buckets[0].used_pct = 100.0;
    bad.buckets[0].resets_at = Some("20270102T000000Z".into());
    bad.exhaustion = vec![UsageExhaustion {
        scope: "all".into(),
        window: "5h".into(),
        observed_at: "20270101T000000Z".into(),
        resets_at: "20270102T000000Z".into(),
        plan: None,
    }];
    let mut d = reading_draft(&bad);
    d.body = strip_nulls(d.body);
    let sent1 = bridge_of(&bus, "host-f4")
        .publish(d.id("f4-bad"))
        .await
        .unwrap();
    let msg1 = hub.fetch(&sent1.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg1).await, hgl_ai_kit::Handled::Done);

    // Add an operator hold and forecast on the stored record before forgetting.
    let target = usage_doc_name(Runtime::Codex, &bad.account);
    let (mut stored, rev) = store::load_record(&hub, &target).await.unwrap().unwrap();
    stored.forecast.push(hgl_ai_usage::ForecastEntry {
        scope: "all".into(),
        window: "5h".into(),
        spent_at: "20270101T120000Z".into(),
    });
    stored.operator = Some(OperatorHold {
        windows: vec![OperatorWindow {
            scope: "all".into(),
            window: "5h".into(),
            until: "20270102T000000Z".into(),
            request: "ov-f4".into(),
            place: sent1.place.seq,
        }],
        limit_reached: vec![],
    });
    hub.doc_update(&target, serde_json::to_value(&stored).unwrap(), rev)
        .await
        .unwrap();

    assert_eq!(
        store::forget_account(&hub, &bad.account).await.unwrap(),
        [format!("codex.{}", bad.account)]
    );

    // Replaying the forgotten reading at its own place is ignored.
    assert_eq!(svc.handle(&ctx, &msg1).await, hgl_ai_kit::Handled::Done);
    assert!(store::read_records(&hub).await.unwrap().is_empty());

    // A fresh reading at a newer place with an earlier observed_at succeeds with clean state.
    let mut good = reading("host-f4", "f4-acct", "20261218T120000Z");
    good.buckets[0].used_pct = 5.0;
    let mut d2 = reading_draft(&good);
    d2.body = strip_nulls(d2.body);
    let sent2 = bridge_of(&bus, "host-f4")
        .publish(d2.id("f4-good"))
        .await
        .unwrap();
    let msg2 = hub.fetch(&sent2.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg2).await, hgl_ai_kit::Handled::Done);

    let recs = store::read_records(&hub).await.unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].observed_at, "20261218T120000Z");
    assert_eq!(recs[0].buckets[0].used_pct, 5.0);
    assert!(recs[0].exhaustion.is_empty());
    assert!(recs[0].operator.is_none());
    assert!(recs[0].forecast.is_empty());
}

/// F5: supersede propagates hub errors and skips only unreadable/invalid sibling records.
#[tokio::test]
async fn f5_supersede_propagates_hub_error_and_skips_invalid_sibling() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");

    let old = record_from(&reading("host-f5", "f5-old", "20261218T160000Z"), 1);
    let cur = record_from(&reading("host-f5", "f5-cur", "20261218T170000Z"), 2);
    hub.doc_create(&old.doc_name(), serde_json::to_value(&old).unwrap())
        .await
        .unwrap();
    hub.doc_create(&cur.doc_name(), serde_json::to_value(&cur).unwrap())
        .await
        .unwrap();
    hub.doc_create(
        &usage_doc_name(Runtime::Codex, "deadbeef0000"),
        json!({"not": "a record"}),
    )
    .await
    .unwrap();

    let fault = FaultHub {
        inner: Arc::new(hub.clone()),
        fail_get: std::sync::Mutex::new(Some(old.doc_name())),
        lose_create_ack: std::sync::Mutex::new(None),
        lose_update_ack: std::sync::Mutex::new(None),
    };
    assert!(store::supersede(&fault, &cur).await.is_err());

    // Without the hub error, the invalid sibling is skipped and `old` is marked replaced.
    assert_eq!(store::supersede(&hub, &cur).await.unwrap(), [old.key()]);
}

/// F6: a late evt.usage.override never lifts a forgotten record's place over its tombstone.
#[tokio::test]
async fn f6_late_override_event_does_not_unforget_a_forgotten_record() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    let r = reading("host-f6", "f6-acct", "20261218T160000Z");
    let rec = record_from(&r, 10);
    let target = rec.doc_name();
    hub.doc_create(&target, serde_json::to_value(&rec).unwrap())
        .await
        .unwrap();

    let (req, ov) = rewrite_req("ov-f6", "codex", &r.account, 0.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    assert_eq!(
        store::forget_account(&hub, &r.account).await.unwrap(),
        [format!("codex.{}", r.account)]
    );

    let ov_evt = Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": "evt-ov-f6",
                "kind": "evt.usage.override",
                "v": 1,
                "time": "20261218T170001Z",
                "sender": "usage"
            },
            "body": {
                "request": "ov-f6",
                "by": "operator",
                "way": "rewrite",
                "item": { "runtime": "codex", "id": r.account },
                "reason": "test rewrite",
                "outcome": "done"
            }
        }))
        .unwrap(),
        Place::new("EVT", 15),
    )
    .unwrap();
    assert_eq!(svc.handle(&ctx, &ov_evt).await, hgl_ai_kit::Handled::Done);

    let stored: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(stored.place, 10);
    assert!(store::read_records(&hub).await.unwrap().is_empty());
}

/// F2 (round 2): create ack lost then re-read fails; redelivery of pending journal after
/// target write with cut on journal; redelivery of done journal with failed read; and
/// create failure when absent retries cleanly.
#[tokio::test]
async fn f2_round2_create_lost_ack_and_redelivery_retry_to_done() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();

    let r = reading("host-f2r2", "f2r2-acct", "20261218T160000Z");
    let base = record_from(&r, 10);
    let target = base.doc_name();
    let base_val = serde_json::to_value(&base).unwrap();
    let base_rev = hub.doc_create(&target, base_val.clone()).await.unwrap();

    // Case 1: initial read fails AND the next delivery loses the create ack -> still finishes Done.
    let j1_key = rewrite_doc_name("ov-f2r2-create-lost");
    let fault_create = Arc::new(FaultHub {
        inner: Arc::new(hub.clone()),
        fail_get: std::sync::Mutex::new(Some(j1_key.clone())),
        lose_create_ack: std::sync::Mutex::new(Some(j1_key.clone())),
        lose_update_ack: std::sync::Mutex::new(None),
    });
    let ctx1 = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: fault_create,
    };
    let (req1, ov1) = rewrite_req(
        "ov-f2r2-create-lost",
        "codex",
        &r.account,
        22.0,
        "20261218T200000Z",
    );
    assert!(svc.way_or_later(&ctx1, &req1, &ov1).await.is_none());
    assert!(svc.way_or_later(&ctx1, &req1, &ov1).await.is_none());
    assert!(matches!(
        svc.way(&ctx1, &req1, &ov1).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let j1 = hub.doc_get(&j1_key).await.unwrap().unwrap();
    assert_eq!(j1.value["state"], "done");
    let rec1: UsageRecord =
        serde_json::from_value(hub.doc_get(&target).await.unwrap().unwrap().value).unwrap();
    assert_eq!(rec1.buckets[0].used_pct, 22.0);

    // Case 1b: create cut without committing -> re-read finds None -> retries create to Done.
    let j1b_key = rewrite_doc_name("ov-f2r2-create-cut");
    bus.cut(&j1b_key, 0);
    let ctx_plain = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };
    let (req1b, ov1b) = rewrite_req(
        "ov-f2r2-create-cut",
        "codex",
        &r.account,
        25.0,
        "20261218T203000Z",
    );
    assert!(svc.way_or_later(&ctx_plain, &req1b, &ov1b).await.is_none());
    assert!(matches!(
        svc.way(&ctx_plain, &req1b, &ov1b).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    assert_eq!(
        hub.doc_get(&j1b_key).await.unwrap().unwrap().value["state"],
        "done"
    );

    // Case 2: redelivery with own journal pending after target write and cut on journal write.
    let cur = store::load_record(&hub, &target).await.unwrap().unwrap();
    let cur_val = serde_json::to_value(&cur.0).unwrap();
    let b2 = vec![UsageBucket {
        scope: "all".into(),
        window: "5h".into(),
        used_pct: 33.0,
        resets_at: Some("20261218T210000Z".into()),
    }];
    let a2_rec = apply_rewrite(&cur.0, "ov-f2r2-pending", &b2).unwrap();
    let a2_val = serde_json::to_value(&a2_rec).unwrap();
    hub.doc_update(&target, a2_val.clone(), cur.1)
        .await
        .unwrap();
    let j2_key = rewrite_doc_name("ov-f2r2-pending");
    hub.doc_create(
        &j2_key,
        json!({
            "state": "pending",
            "target": target,
            "request_id": "ov-f2r2-pending",
            "buckets": b2,
            "before_rev": base_rev.0,
            "before": cur_val,
            "after": a2_val,
        }),
    )
    .await
    .unwrap();
    bus.cut(&j2_key, 0);
    let (req2, ov2) = rewrite_req(
        "ov-f2r2-pending",
        "codex",
        &r.account,
        33.0,
        "20261218T210000Z",
    );
    assert!(svc.way_or_later(&ctx_plain, &req2, &ov2).await.is_none());
    assert!(matches!(
        svc.way(&ctx_plain, &req2, &ov2).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    assert_eq!(
        hub.doc_get(&j2_key).await.unwrap().unwrap().value["state"],
        "done"
    );

    // Case 3: redelivery with own journal already Done and one failed doc_get on that journal.
    let fault_done = Arc::new(FaultHub {
        inner: Arc::new(hub.clone()),
        fail_get: std::sync::Mutex::new(Some(j2_key.clone())),
        lose_create_ack: std::sync::Mutex::new(None),
        lose_update_ack: std::sync::Mutex::new(None),
    });
    let ctx3 = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: fault_done,
    };
    assert!(svc.way_or_later(&ctx3, &req2, &ov2).await.is_none());
    assert!(matches!(
        svc.way(&ctx3, &req2, &ov2).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
}

/// F7: one unreadable rewrite journal is skipped during scan so other accounts and start()
/// still proceed, while reading that request's own journal directly still errors.
#[tokio::test]
async fn f7_unreadable_rewrite_journal_does_not_block_other_accounts_or_start() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };

    // Unreadable journal missing `request_id` for account X.
    hub.doc_create(
        &rewrite_doc_name("ov-f7-corrupt"),
        json!({
            "state": "pending",
            "target": "doc.usage.account.codex.aaaaaaaaaaaa",
            "buckets": [],
            "before_rev": 1,
            "before": {},
            "after": {}
        }),
    )
    .await
    .unwrap();

    // Reading account Y succeeds.
    let y = reading("host-f7", "acct-y", "20261218T160000Z");
    let mut d = reading_draft(&y);
    d.body = strip_nulls(d.body);
    let sent = bridge_of(&bus, "host-f7")
        .publish(d.id("f7-y"))
        .await
        .unwrap();
    let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &msg).await, hgl_ai_kit::Handled::Done);
    assert!(
        hub.doc_get(&usage_doc_name(Runtime::Codex, &y.account))
            .await
            .unwrap()
            .is_some()
    );

    // start() succeeds despite the unreadable journal.
    let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
    running.stop().await.unwrap();

    // Rewriting with the corrupt journal's own request id still refuses with the read error.
    let (req, ov) = rewrite_req(
        "ov-f7-corrupt",
        "codex",
        "aaaaaaaaaaaa",
        10.0,
        "20261218T200000Z",
    );
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Refused(ref why) if why.contains("ov-f7-corrupt")
    ));
}

/// A hub and the service on it.
fn fixture() -> (MemoryHub, impl Hub + Clone, UsageService, hgl_ai_kit::Ctx) {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect("usage");
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };
    (bus, hub, UsageService::default(), ctx)
}

/// Publish `r` as its host's bridge and give it to the service; returns its stream place.
async fn give(
    bus: &MemoryHub,
    svc: &UsageService,
    ctx: &hgl_ai_kit::Ctx,
    r: &AccountReading,
    id: &str,
) -> u64 {
    let mut d = reading_draft(r);
    d.body = strip_nulls(d.body);
    let sent = bridge_of(bus, &r.host).publish(d.id(id)).await.unwrap();
    let msg = ctx.hub.fetch(&sent.id).await.unwrap().unwrap();
    assert_eq!(svc.handle(ctx, &msg).await, hgl_ai_kit::Handled::Done);
    sent.place.seq
}

async fn stored(hub: &dyn Hub, r: &AccountReading) -> UsageRecord {
    store::load_record(hub, &usage_doc_name(r.runtime, &r.account))
        .await
        .unwrap()
        .unwrap()
        .0
}

/// hgl-ai#2984, failure 1: a host's clock ran a day ahead and was corrected. The next
/// reading has an earlier `observed_at` and a later place, and it counts.
#[tokio::test]
async fn a_corrected_clock_does_not_freeze_the_figures() {
    let (bus, hub, svc, ctx) = fixture();

    let mut ahead = reading("host-1", "clock", "20261219T120000Z");
    ahead.buckets[0].used_pct = 100.0;
    ahead.buckets[0].resets_at = Some("20261218T120500Z".into());
    let first = give(&bus, &svc, &ctx, &ahead, "clock-ahead").await;
    assert_eq!(stored(&hub, &ahead).await.buckets[0].used_pct, 100.0);

    let mut corrected = reading("host-1", "clock", "20261218T121000Z");
    corrected.buckets[0].used_pct = 5.0;
    let second = give(&bus, &svc, &ctx, &corrected, "clock-right").await;
    let held = stored(&hub, &corrected).await;
    assert_eq!(held.buckets[0].used_pct, 5.0);
    assert_eq!(held.collected_at, "20261218T121000Z");
    assert_eq!(held.place, second);
    assert!(held.exhaustion.is_empty());

    // The first reading given again (redelivered or unskipped) keeps its place: no change.
    let again = hub.fetch("clock-ahead").await.unwrap().unwrap();
    assert_eq!(again.place.seq, first);
    assert_eq!(svc.handle(&ctx, &again).await, hgl_ai_kit::Handled::Done);
    assert_eq!(stored(&hub, &corrected).await, held);

    // Another login of the same vendor account, idle since before: its older figures have
    // the later place and still do not replace the newer ones.
    let mut idle = reading("host-2", "clock", "20261218T090000Z");
    idle.buckets[0].used_pct = 77.0;
    give(&bus, &svc, &ctx, &idle, "clock-idle").await;
    assert_eq!(stored(&hub, &corrected).await, held);
}

/// hgl-ai#2984, failure 2: a login goes back to an account whose newest rollout is older
/// than that of the account it left. The account signed in now is the current one.
#[tokio::test]
async fn an_account_signed_in_again_with_an_older_observation_is_current() {
    let (bus, hub, svc, ctx) = fixture();

    let mut x = reading("host-1", "login-x", "20261218T120000Z");
    x.buckets[0].used_pct = 100.0;
    let mut y = reading("host-1", "login-y", "20261218T090000Z");
    y.buckets[0].used_pct = 5.0;
    give(&bus, &svc, &ctx, &x, "x-1").await;
    // The second reading of y has the same observed_at: no turn has run on it yet.
    for id in ["y-1", "y-2"] {
        let place = give(&bus, &svc, &ctx, &y, id).await;
        let held = stored(&hub, &y).await;
        assert_eq!(held.replaced_by, None, "{id}");
        assert_eq!(held.place, place, "{id}");
        assert_eq!(
            stored(&hub, &x).await.replaced_by.as_deref(),
            Some(y.account.as_str()),
            "{id}"
        );
    }

    // The reading of x given again changes neither.
    let before = (stored(&hub, &x).await, stored(&hub, &y).await);
    let again = hub.fetch("x-1").await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &again).await, hgl_ai_kit::Handled::Done);
    assert_eq!((stored(&hub, &x).await, stored(&hub, &y).await), before);

    // A rewrite of x has a later place than y's last reading. It is no report of the login:
    // y given again stays current.
    let (req, ov) = rewrite_req("ov-x", "codex", &x.account, 0.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let (mut lifted, rev) = store::load_record(&hub, &usage_doc_name(x.runtime, &x.account))
        .await
        .unwrap()
        .unwrap();
    assert!(advance_override_place(&mut lifted, "ov-x", 50));
    hub.doc_update(
        &lifted.doc_name(),
        serde_json::to_value(&lifted).unwrap(),
        rev,
    )
    .await
    .unwrap();
    let again = hub.fetch("y-2").await.unwrap().unwrap();
    assert_eq!(svc.handle(&ctx, &again).await, hgl_ai_kit::Handled::Done);
    assert_eq!(stored(&hub, &y).await.replaced_by, None);
}

/// The override's own event, as the kit publishes it after a `rewrite` that was done.
fn override_event(request: &str, r: &AccountReading, place: u64) -> Message {
    Message::decode(
        &serde_json::to_vec(&json!({
            "env": {
                "id": format!("evt-{request}"),
                "kind": "evt.usage.override",
                "v": 1,
                "time": "20261218T170001Z",
                "sender": "usage"
            },
            "body": {
                "request": request,
                "by": "operator",
                "way": "rewrite",
                "item": { "runtime": r.runtime, "id": r.account },
                "reason": "test rewrite",
                "outcome": "done"
            }
        }))
        .unwrap(),
        Place::new("EVT", place),
    )
    .unwrap()
}

/// hgl-ai#2985: a rewrite made after `forget` holds against the next reading, and brings
/// back no hold or exhaustion that was forgotten.
#[tokio::test]
async fn a_rewrite_after_forget_holds() {
    let (bus, hub, svc, ctx) = fixture();
    let bucket = |window: &str, used_pct: f64, resets_at: &str| UsageBucket {
        scope: "all".into(),
        window: window.into(),
        used_pct,
        resets_at: Some(resets_at.into()),
    };
    let mut r = reading("host-1", "forgot", "20261218T160000Z");
    r.buckets = vec![
        bucket("5h", 100.0, "20261218T200000Z"),
        bucket("week", 30.0, "20261221T000000Z"),
    ];
    r.exhaustion = vec![UsageExhaustion {
        scope: "all".into(),
        window: "month".into(),
        observed_at: "20261218T160000Z".into(),
        resets_at: "20270101T000000Z".into(),
        plan: None,
    }];
    r.limit_reached = Some("primary".into());
    give(&bus, &svc, &ctx, &r, "forgot-1").await;
    // An earlier hold on the week is forgotten with the record.
    let (rec, rev) = store::load_record(&hub, &usage_doc_name(r.runtime, &r.account))
        .await
        .unwrap()
        .unwrap();
    let week = [bucket("week", 99.0, "20261221T000000Z")];
    let held = apply_rewrite(&rec, "ov-week", &week).unwrap();
    hub.doc_update(&rec.doc_name(), serde_json::to_value(&held).unwrap(), rev)
        .await
        .unwrap();
    store::forget_account(&hub, &r.account).await.unwrap();
    assert!(store::read_records(&hub).await.unwrap().is_empty());

    let (req, ov) = rewrite_req("ov-5h", "codex", &r.account, 0.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let shown = store::read_records(&hub).await.unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].buckets[0].used_pct, 0.0);
    assert!(shown[0].exhaustion.is_empty());
    assert_eq!(shown[0].operator.as_ref().unwrap().windows.len(), 1);
    let event = override_event("ov-5h", &r, 5);
    assert_eq!(svc.handle(&ctx, &event).await, hgl_ai_kit::Handled::Done);
    assert_eq!(stored(&hub, &r).await.place, 5);

    // The vendor still says 100% inside the hold, at a place after the override's.
    for n in 0..5 {
        let mut other = reading("host-9", &format!("fill-{n}"), "20261218T160000Z");
        other.login = format!("codex-{n}");
        give(&bus, &svc, &ctx, &other, &format!("fill-{n}")).await;
    }
    r.observed_at = "20261218T170000Z".into();
    r.exhaustion.clear();
    let place = give(&bus, &svc, &ctx, &r, "forgot-2").await;
    let after = stored(&hub, &r).await;
    assert_eq!(after.place, place);
    assert_eq!(after.buckets[0].used_pct, 0.0);
    assert_eq!(after.buckets[1].used_pct, 30.0);
    assert!(after.exhaustion.is_empty());
    assert_eq!(after.limit_reached, None);
    assert_eq!(after.operator.unwrap().windows[0].request, "ov-5h");

    // A forget after the rewrite still wins.
    store::forget_account(&hub, &r.account).await.unwrap();
    assert!(
        !store::read_records(&hub)
            .await
            .unwrap()
            .iter()
            .any(|x| x.account == r.account)
    );
}

/// hgl-ai#2985: the service stops between two writes of a rewrite made after `forget`. The
/// restart finishes it once. A `forget` made while it was stopped came later and wins.
#[tokio::test]
async fn a_rewrite_after_forget_survives_a_restart_between_its_writes() {
    for (n, (point, forget_again)) in [("target", false), ("target", true), ("done", false)]
        .into_iter()
        .enumerate()
    {
        let (bus, hub, svc, ctx) = fixture();
        let r = reading("host-1", &format!("stop-{n}"), "20261218T160000Z");
        give(&bus, &svc, &ctx, &r, "stop-1").await;
        store::forget_account(&hub, &r.account).await.unwrap();

        // Stop the service at the write: it is held there and dropped, as a crash would.
        let (req, ov) = rewrite_req("ov-stop", "codex", &r.account, 0.0, "20261218T200000Z");
        let gate = bus.gate(&match point {
            "target" => format!("put:{}", usage_doc_name(r.runtime, &r.account)),
            _ => format!("wrote:{}", usage_doc_name(r.runtime, &r.account)),
        });
        {
            let way = svc.way(&ctx, &req, &ov);
            tokio::pin!(way);
            tokio::select! {
                biased;
                _ = &mut way => panic!("the rewrite was not stopped"),
                () = gate.reached() => {}
            }
        }
        let journal = hub.doc_get(&rewrite_doc_name("ov-stop")).await.unwrap();
        assert_eq!(journal.unwrap().value["state"], "pending", "{point}");
        if forget_again {
            store::forget_account(&hub, &r.account).await.unwrap();
        }

        let mut revisions = Vec::new();
        for _ in 0..2 {
            let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
            running.stop().await.unwrap();
            let journal = hub.doc_get(&rewrite_doc_name("ov-stop")).await.unwrap();
            assert_eq!(journal.unwrap().value["state"], "done", "{point}");
            let (rec, rev) = store::load_record(&hub, &usage_doc_name(r.runtime, &r.account))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rec.buckets[0].used_pct, 0.0);
            assert_eq!(rec.operator.unwrap().windows.len(), 1);
            revisions.push(rev);
        }
        assert_eq!(revisions[0], revisions[1], "{point}: finished once");
        let shown = store::read_records(&hub).await.unwrap().len();
        assert_eq!(shown, usize::from(!forget_again), "{point}");
    }
}

/// hgl-ai#2985: `supersede` passes over a forgotten account, so a rewrite that brings one
/// back marks it where its login has moved to another account since.
#[tokio::test]
async fn a_rewrite_after_forget_does_not_bring_back_an_account_its_login_left() {
    let (bus, hub, svc, ctx) = fixture();
    let left = reading("host-1", "left", "20261218T160000Z");
    let current = reading("host-1", "current", "20261218T161000Z");
    give(&bus, &svc, &ctx, &left, "left-1").await;
    store::forget_account(&hub, &left.account).await.unwrap();
    give(&bus, &svc, &ctx, &current, "current-1").await;
    assert_eq!(stored(&hub, &left).await.replaced_by, None);

    let (req, ov) = rewrite_req("ov-left", "codex", &left.account, 0.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    assert_eq!(
        stored(&hub, &left).await.replaced_by.as_deref(),
        Some(current.account.as_str())
    );
    assert_eq!(stored(&hub, &current).await.replaced_by, None);
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// hgl-ai#2986: `override` alone lists the ways, and an order that is wrong is a usage
/// error before anything is sent: this hub has no usage service, and would not answer.
#[tokio::test]
async fn override_is_checked_before_it_is_sent() {
    let (bus, _hub, _svc, _ctx) = fixture();
    let op = bus.connect("operator");
    let run = async |line: &str| command::run(&op, &words(line)).await;
    let listed = run("usage override").await.unwrap();
    assert_eq!(listed.value, json!(["rewrite", "skip", "unskip"]));
    assert_eq!(listed.text, "rewrite\nskip\nunskip\n");

    let rewrite = "override rewrite codex.0a1b2c3d4e5f";
    let five = "--bucket all 5h 0 20261218T200000Z";
    let long = "x".repeat(129);
    for (line, why) in [
        ("override rewrite".to_owned(), "needs a way and an item"),
        (
            "override end 0a1b2c3d4e5f --reason r".into(),
            "is not a way of usage",
        ),
        (format!("{rewrite} {five}"), "needs --reason"),
        (
            format!("{rewrite} {five} --reason"),
            "--reason needs a value",
        ),
        (
            format!("{rewrite} {five} --reason a --reason b"),
            "given twice",
        ),
        (format!("{rewrite} --reason r"), "needs --bucket"),
        (
            format!("{rewrite} --reason r --bucket all 5h 0"),
            "needs SCOPE WINDOW",
        ),
        (
            format!("{rewrite} --reason r --bucket all 5h 101 20261218T200000Z"),
            "from 0 to 100",
        ),
        (
            format!("{rewrite} --reason r --bucket all 5h NaN 20261218T200000Z"),
            "from 0 to 100",
        ),
        (
            format!("{rewrite} --reason r --bucket all 5h 0 20:00"),
            "invalid UTC stamp",
        ),
        (
            format!("{rewrite} --reason r --bucket all 5h 0 20261399T000000Z"),
            "invalid UTC stamp",
        ),
        (
            format!("{rewrite} --reason r {five} {five}"),
            "all 5h is given twice",
        ),
        (
            format!("{rewrite} --reason r {five} --id no.id"),
            "is not a request id",
        ),
        (
            format!("{rewrite} --reason r {five} --thread {long}"),
            "1 to 128 characters",
        ),
        (
            format!("{rewrite} --reason r {five} --force"),
            "unexpected argument",
        ),
        (
            format!("override rewrite gpt.0a1b2c3d4e5f --reason r {five}"),
            "unknown runtime",
        ),
        (
            format!("override rewrite codex.XYZ --reason r {five}"),
            "invalid account",
        ),
        ("override skip evt-1".into(), "needs --reason"),
        (
            "override skip evt.1 --reason r".into(),
            "is not a message id",
        ),
        (
            format!("override skip evt-1 --reason r {five}"),
            "unexpected argument",
        ),
    ] {
        let err = run(&line).await.unwrap_err();
        assert_eq!(exit_code_for(&err), 2, "{line}: {err:#}");
        assert!(format!("{err:#}").contains(why), "{line}: {err:#}");
    }
    // A reason of spaces is none.
    let mut blank = words(&format!("{rewrite} {five} --reason"));
    blank.push("  ".into());
    assert_eq!(
        exit_code_for(&command::run(&op, &blank).await.unwrap_err()),
        2
    );
}

/// hgl-ai#2986: the ways through the running service, sent as the operator.
#[tokio::test]
async fn override_reaches_the_service_and_says_what_it_did() {
    let (bus, hub, svc, ctx) = fixture();
    bus.only("req.usage.override", &["operator"]);
    let op = bus.connect("operator");
    let run = async |line: &str| command::run(&op, &words(line)).await;
    let r = reading("host-1", "cli-way", "20261218T160000Z");
    let account = r.account.clone();
    give(&bus, &svc, &ctx, &r, "cli-way-1").await;
    let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();

    // By its fingerprint alone, with the thread and the id passed on.
    let done = run(&format!(
        "override rewrite {account} --bucket all 5h 7.5 20261218T200000Z \
         --bucket all week 40 20261221T000000Z --reason stale --thread th-9 --id ov-cli"
    ))
    .await
    .unwrap();
    assert_eq!(
        done.text,
        format!("rewrite codex.{account} done (ov-cli)\n")
    );
    assert_eq!(done.value["state"], "done");
    let held = stored(&hub, &r).await;
    let used: Vec<_> = held.buckets.iter().map(|b| b.used_pct).collect();
    assert_eq!(used, [7.5, 40.0]);
    let record = hub
        .doc_get("doc.usage.override.ov-cli")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.value["thread"], "th-9");
    assert_eq!(record.value["reason"], "stale");
    assert_eq!(record.value["by"], "operator");

    // The service's refusal, and an account that no record or more than one has.
    let five = "--bucket all 5h 0 20261218T200000Z --reason r";
    let refused = run(&format!(
        "override rewrite kimi.{account} {five} --id ov-no"
    ))
    .await
    .unwrap_err();
    assert_eq!(exit_code_for(&refused), 1);
    let why = format!("{refused:#}");
    assert!(why.contains("no usage record for kimi."), "{why}");
    let none = run(&format!("override rewrite 0a1b2c3d4e5f {five}"))
        .await
        .unwrap_err();
    assert!(
        format!("{none:#}").contains("no usage record of"),
        "{none:#}"
    );
    let mut twin = r.clone();
    twin.runtime = Runtime::Claude;
    let twin = record_from(&twin, 1);
    hub.doc_create(&twin.doc_name(), serde_json::to_value(&twin).unwrap())
        .await
        .unwrap();
    let two = run(&format!("override rewrite {account} {five}"))
        .await
        .unwrap_err();
    let why = format!("{two:#}");
    assert!(
        why.contains(&format!("claude.{account}, codex.{account}")),
        "{why}"
    );

    // A message that the unit cannot get past is set aside, and given again once mended.
    let stuck = reading("host-1", "cli-stuck", "20261218T160000Z");
    let name = usage_doc_name(stuck.runtime, &stuck.account);
    let junk = hub
        .doc_create(&name, json!({"not": "a record"}))
        .await
        .unwrap();
    let mut holds = hub.doc_watch("doc.usage.stuck.evt-stuck").await.unwrap();
    let mut d = reading_draft(&stuck);
    d.body = strip_nulls(d.body);
    bridge_of(&bus, "host-1")
        .publish(d.id("evt-stuck"))
        .await
        .unwrap();
    while holds.next().await.unwrap().unwrap().value["hold"] != "stuck" {}
    let skipped = run("override skip evt-stuck --reason junk").await.unwrap();
    assert!(
        skipped.text.starts_with("skip evt-stuck done ("),
        "{}",
        skipped.text
    );
    hub.doc_update(
        &name,
        serde_json::to_value(record_from(&stuck, 1)).unwrap(),
        junk,
    )
    .await
    .unwrap();
    let given = run("override unskip evt-stuck --reason mended")
        .await
        .unwrap();
    assert!(
        given.text.starts_with("unskip evt-stuck done ("),
        "{}",
        given.text
    );
    assert!(stored(&hub, &stuck).await.place > 1);
    running.stop().await.unwrap();
}

/// hgl-ai#2987: a bridge reports its own host's logins only. Another host's is refused and
/// writes nothing, and leaves that host's own account as it was.
#[tokio::test]
async fn a_reading_from_another_hosts_bridge_is_refused() {
    let (bus, hub, svc, ctx) = fixture();
    let own = reading("host-b", "own", "20261218T160000Z");
    give(&bus, &svc, &ctx, &own, "own-1").await;
    let before = stored(&hub, &own).await;

    // The same login name and user, on an account that host-b's bridge never reported.
    let forged = reading("host-b", "forged", "20261218T170000Z");
    let mut d = reading_draft(&forged);
    d.body = strip_nulls(d.body);
    let sent = bridge_of(&bus, "host-a")
        .publish(d.id("forged-1"))
        .await
        .unwrap();
    let msg = hub.fetch(&sent.id).await.unwrap().unwrap();
    assert_eq!(msg.env.sender, "bridge.host-a");
    assert_eq!(
        svc.handle(&ctx, &msg).await,
        hgl_ai_kit::Handled::Refused("wrong bridge host".into())
    );
    assert_eq!(
        hub.doc_keys("doc.usage.").await.unwrap(),
        [before.doc_name()]
    );
    assert_eq!(stored(&hub, &own).await, before);

    // A sender that is no host's bridge is refused as well.
    let mut anyone = msg.clone();
    anyone.env.sender = "bridge".into();
    assert_eq!(
        svc.handle(&ctx, &anyone).await,
        hgl_ai_kit::Handled::Refused("missing bridge host".into())
    );
}

/// hgl-ai#2987: `usage label` in its own process, just before the service creates the
/// account's first document, finds no document to update. The label, set or taken off, is
/// in the document all the same; also where the service stops right after the create.
#[tokio::test]
async fn a_label_changed_during_the_first_write_is_in_the_document() {
    for (n, (before, after, stop)) in [
        (None, Some("max-1"), false),
        (Some("old"), None, false),
        (None, Some("max-1"), true),
    ]
    .into_iter()
    .enumerate()
    {
        let (bus, hub, svc, ctx) = fixture();
        let r = reading("host-1", &format!("label-{n}"), "20261218T160000Z");
        if before.is_some() {
            store::write_label(&hub, &r.account, before).await.unwrap();
        }
        let mut d = reading_draft(&r);
        d.body = strip_nulls(d.body);
        bridge_of(&bus, "host-1")
            .publish(d.id("label-1"))
            .await
            .unwrap();
        let msg = hub.fetch("label-1").await.unwrap().unwrap();

        let name = usage_doc_name(r.runtime, &r.account);
        // Held with the label it has read, before it creates the document.
        let read = bus.gate(&format!("get:{}", label_doc_name(&r.account)));
        let label = async {
            read.reached().await;
            assert!(hub.doc_get(&name).await.unwrap().is_none());
            store::write_label(&hub, &r.account, after).await.unwrap();
            // The next read of the document is the one after its create.
            let created = stop.then(|| bus.gate(&format!("get:{name}")));
            read.open();
            match created {
                Some(created) => created.reached().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            handled = svc.handle(&ctx, &msg) => {
                assert!(!stop);
                assert_eq!(handled, hgl_ai_kit::Handled::Done);
            }
            // Stopped after the create: the reading is given again.
            () = label => {
                assert_eq!(stored(&hub, &r).await.label, None);
                assert_eq!(svc.handle(&ctx, &msg).await, hgl_ai_kit::Handled::Done);
            }
        }
        assert_eq!(stored(&hub, &r).await.label.as_deref(), after, "case {n}");
    }
}

/// hgl-ai#4622: a 5-hour window was spent, then the account's figures changed.
#[test]
fn exhaustion_ends_with_the_plan_or_the_window_it_was_of() {
    let bucket = |window: &str, used_pct: f64, resets_at: &str| UsageBucket {
        scope: "all".into(),
        window: window.into(),
        used_pct,
        resets_at: Some(resets_at.into()),
    };
    let five = |used_pct| bucket("5h", used_pct, "20261218T200000Z");
    let week = || bucket("week", 30.0, "20261221T000000Z");
    let fold = |prev: &UsageRecord, r: &AccountReading, place| match fold_reading(
        Some(prev),
        r,
        place,
        None,
    )
    .unwrap()
    {
        FoldOutcome::Write(rec) => *rec,
        other => panic!("{other:?}"),
    };
    let mut spent = reading("host-1", "plan", "20261218T160000Z");
    spent.buckets = vec![five(100.0), week()];
    let first = record_from(&spent, 1);
    // Held once as an entry of its own, no longer only as the bucket at 100%.
    let mut low = reading("host-1", "plan", "20261218T160500Z");
    low.buckets = vec![five(10.0), week()];
    let second = fold(&first, &low, 2);
    assert_eq!(second.exhaustion.len(), 1);

    let unread = "Current session: nearly there";
    let cases = [
        (
            "same plan, window named",
            Some("pro"),
            vec![five(10.0), week()],
            None,
            true,
        ),
        ("unknown plan", None, vec![five(10.0), week()], None, true),
        ("window gone", Some("pro"), vec![week()], None, false),
        (
            "plan changed",
            Some("max"),
            vec![five(10.0), week()],
            None,
            false,
        ),
        ("both", Some("max"), vec![week()], None, false),
        ("no windows read", Some("pro"), vec![], None, true),
        (
            "a line unread",
            Some("pro"),
            vec![week()],
            Some(unread),
            true,
        ),
        (
            "plan changed, the window's line unread",
            Some("max"),
            vec![week()],
            Some(unread),
            true,
        ),
    ];
    for (name, plan, buckets, line, stands) in cases {
        for prev in [&first, &second] {
            let mut next = reading("host-1", "plan", "20261218T161000Z");
            next.plan = plan.map(Into::into);
            next.buckets = buckets.clone();
            next.unparsed = line.map(Into::into).into_iter().collect();
            let after = fold(prev, &next, 3);
            assert_eq!(after.exhaustion.len(), usize::from(stands), "{name}");
            // It does not come back with the reading after.
            next.observed_at = "20261218T161500Z".into();
            next.collected_at = next.observed_at.clone();
            let later = fold(&after, &next, 4);
            assert_eq!(later.exhaustion.len(), usize::from(stands), "{name}, later");
        }
    }

    // Another window's exhaustion stands, and so does one that the new reading gives.
    let mut both = spent.clone();
    both.buckets[1].used_pct = 100.0;
    let mut next = reading("host-1", "plan", "20261218T161000Z");
    next.buckets = vec![week()];
    let after = fold(&record_from(&both, 1), &next, 2);
    assert_eq!(after.exhaustion.len(), 1);
    assert_eq!(after.exhaustion[0].window, "week");
    next.plan = Some("max".into());
    next.exhaustion = vec![UsageExhaustion {
        scope: "all".into(),
        window: "week".into(),
        observed_at: "20261218T161000Z".into(),
        resets_at: "20261221T000000Z".into(),
        plan: None,
    }];
    let after = fold(&record_from(&both, 1), &next, 2);
    next.exhaustion[0].plan = Some("max".into());
    assert_eq!(after.exhaustion, next.exhaustion);
}

/// hgl-ai#4622: an exhaustion is an entry of its own for each scope, window, plan as read
/// and reset. None is merged with another, and each ends at its own reset, or with a
/// reading of its scope and window that names another plan than its known one.
#[test]
fn each_exhaustion_stands_and_ends_by_itself() {
    // An entry left after a step: scope, plan, hour of the reset.
    type Entry<'a> = (&'a str, Option<&'a str>, u32);
    // Time, plan, scope, percent used, hour of the reset, entries after it.
    type Step<'a> = (&'a str, Option<&'a str>, &'a str, f64, u32, Vec<Entry<'a>>);
    let (pro, max) = (Some("pro"), Some("max"));
    let cases: [(&str, Vec<Step>); 7] = [
        (
            "review 1: readings of another scope in between",
            vec![
                ("1600", pro, "all", 100.0, 20, vec![]),
                ("1605", pro, "spark", 5.0, 20, vec![("all", pro, 20)]),
                ("1610", pro, "all", 10.0, 20, vec![("all", pro, 20)]),
                ("1615", pro, "spark", 5.0, 20, vec![("all", pro, 20)]),
                ("2000", pro, "all", 10.0, 23, vec![]),
            ],
        ),
        (
            "review 1: a change after readings without a plan",
            vec![
                ("1600", pro, "all", 100.0, 20, vec![]),
                ("1605", None, "all", 10.0, 20, vec![("all", pro, 20)]),
                ("1610", None, "all", 10.0, 20, vec![("all", pro, 20)]),
                ("1615", max, "all", 10.0, 20, vec![]),
            ],
        ),
        (
            "review 2: another scope spent under an unknown plan",
            vec![
                ("1600", pro, "all", 100.0, 20, vec![]),
                ("1605", None, "spark", 100.0, 20, vec![("all", pro, 20)]),
                (
                    "1610",
                    max,
                    "spark",
                    10.0,
                    20,
                    vec![("all", pro, 20), ("spark", None, 20)],
                ),
                ("1615", max, "all", 10.0, 20, vec![("spark", None, 20)]),
                ("2000", max, "spark", 10.0, 23, vec![]),
            ],
        ),
        (
            "review 3: an unknown plan with an earlier reset",
            vec![
                ("1600", pro, "all", 100.0, 20, vec![]),
                ("1605", None, "all", 100.0, 19, vec![("all", pro, 20)]),
                (
                    "1610",
                    None,
                    "all",
                    10.0,
                    19,
                    vec![("all", None, 19), ("all", pro, 20)],
                ),
                ("1615", max, "all", 10.0, 19, vec![("all", None, 19)]),
                ("1900", max, "all", 10.0, 23, vec![]),
            ],
        ),
        (
            "an unknown plan with the same reset",
            vec![
                ("1600", None, "all", 100.0, 20, vec![]),
                ("1605", pro, "all", 100.0, 20, vec![("all", None, 20)]),
                (
                    "1610",
                    pro,
                    "all",
                    10.0,
                    20,
                    vec![("all", None, 20), ("all", pro, 20)],
                ),
                ("1615", max, "all", 10.0, 20, vec![("all", None, 20)]),
            ],
        ),
        (
            "one plan with two resets, and the same one read twice",
            vec![
                ("1600", pro, "all", 100.0, 19, vec![]),
                ("1605", pro, "all", 100.0, 19, vec![("all", pro, 19)]),
                ("1610", pro, "all", 100.0, 20, vec![("all", pro, 19)]),
                (
                    "1615",
                    pro,
                    "all",
                    10.0,
                    20,
                    vec![("all", pro, 19), ("all", pro, 20)],
                ),
                ("1900", pro, "all", 10.0, 20, vec![("all", pro, 20)]),
            ],
        ),
        (
            "spent again under the new plan",
            vec![
                ("1600", pro, "all", 100.0, 20, vec![]),
                ("1605", max, "all", 100.0, 20, vec![]),
                ("1610", max, "all", 10.0, 20, vec![("all", max, 20)]),
            ],
        ),
    ];
    for (name, steps) in cases {
        let mut rec: Option<UsageRecord> = None;
        for (place, (at, plan, scope, used_pct, reset, entries)) in (1..).zip(steps) {
            let mut next = reading("host-1", "entries", &format!("20261218T{at}00Z"));
            next.plan = plan.map(Into::into);
            next.buckets[0].scope = scope.into();
            next.buckets[0].used_pct = used_pct;
            next.buckets[0].resets_at = Some(format!("20261218T{reset}0000Z"));
            let after = match fold_reading(rec.as_ref(), &next, place, None).unwrap() {
                FoldOutcome::Write(rec) => *rec,
                other => panic!("{other:?}"),
            };
            // The record's own plan is always the reading's.
            assert_eq!(after.plan.as_deref(), plan, "{name}, {at}");
            let left: Vec<_> = after
                .exhaustion
                .iter()
                .map(|e| (e.scope.clone(), e.plan.clone(), e.resets_at.clone()))
                .collect();
            let wanted: Vec<_> = entries
                .into_iter()
                .map(|(scope, plan, reset)| {
                    let reset = format!("20261218T{reset}0000Z");
                    (scope.to_owned(), plan.map(str::to_owned), reset)
                })
                .collect();
            assert_eq!(left, wanted, "{name}, {at}");
            rec = Some(after);
        }
    }
}

/// hgl-ai#4622: an operator's figure of 100% is no exhaustion, and leaves no plan behind.
#[test]
fn a_reading_without_a_plan_in_a_hold_has_no_plan() {
    let first = record_from(&reading("host-1", "held-plan", "20261218T160000Z"), 1);
    let mut full = first.buckets.clone();
    full[0].used_pct = 100.0;
    let held = apply_rewrite(&first, "ov-full", &full).unwrap();
    let mut next = reading("host-1", "held-plan", "20261218T160500Z");
    next.plan = None;
    let after = match fold_reading(Some(&held), &next, 2, None).unwrap() {
        FoldOutcome::Write(rec) => *rec,
        other => panic!("{other:?}"),
    };
    assert_eq!(after.buckets[0].used_pct, 100.0);
    assert!(after.exhaustion.is_empty());
    assert_eq!(after.plan, None);
}

/// The reading `r`, published as its host's bridge and not yet given to the service.
async fn sent(bus: &MemoryHub, r: &AccountReading, id: &str) -> Message {
    let mut d = reading_draft(r);
    d.body = strip_nulls(d.body);
    let bridge = bridge_of(bus, &r.host);
    bridge.publish(d.id(id)).await.unwrap();
    bridge.fetch(id).await.unwrap().unwrap()
}

fn stuck_on(handled: hgl_ai_kit::Handled) -> String {
    match handled {
        hgl_ai_kit::Handled::Stuck(why) => why,
        other => panic!("not stuck: {other:?}"),
    }
}

/// Put `value` where the record of `r` is.
async fn spoil(hub: &dyn Hub, r: &AccountReading, value: Value) {
    store::update_cas(hub, &usage_doc_name(r.runtime, &r.account), |_| {
        Ok(Some(value.clone()))
    })
    .await
    .unwrap();
}

/// hgl-ai#4778: a fault in the window that a rewrite names, or in a field that holds no work
/// off, stops each reading of the account. The rewrite mends it, keeps every other hold and
/// spent window, and the readings go on.
#[tokio::test]
async fn a_rewrite_mends_a_record_and_keeps_the_other_holds() {
    for (n, (at, junk)) in [
        ("/buckets/0/used_pct", json!(150)),
        ("/label", json!("-not a label")),
        ("/limit_reached", json!("")),
    ]
    .into_iter()
    .enumerate()
    {
        let (bus, hub, svc, ctx) = fixture();
        let bucket = |window: &str, used_pct: f64, resets_at: &str| UsageBucket {
            scope: "all".into(),
            window: window.into(),
            used_pct,
            resets_at: Some(resets_at.into()),
        };
        let mut r = reading("host-1", &format!("mend-{n}"), "20261218T160000Z");
        r.buckets = vec![
            bucket("5h", 20.0, "20261218T200000Z"),
            bucket("week", 10.0, "20261221T000000Z"),
            bucket("month", 10.0, "20270101T000000Z"),
        ];
        r.exhaustion = vec![UsageExhaustion {
            scope: "all".into(),
            window: "month".into(),
            observed_at: "20261218T160000Z".into(),
            resets_at: "20270101T000000Z".into(),
            plan: None,
        }];
        give(&bus, &svc, &ctx, &r, "mend-1").await;
        // The operator stopped the week.
        let stop = [bucket("week", 100.0, "20261221T000000Z")];
        let held = apply_rewrite(&stored(&hub, &r).await, "ov-week", &stop).unwrap();
        let mut value = serde_json::to_value(held).unwrap();
        value["label"] = json!("max-1");
        value["limit_reached"] = json!("primary");
        *value.pointer_mut(at).unwrap() = junk;
        spoil(&hub, &r, value.clone()).await;

        r.observed_at = "20261218T163000Z".into();
        r.exhaustion.clear();
        let held_up = sent(&bus, &r, "mend-2").await;
        let command = format!("hgl-ai usage override rewrite codex.{}", r.account);
        let why = stuck_on(svc.handle(&ctx, &held_up).await);
        assert!(why.contains(&command), "{why}");
        let shown = command::run(&hub, &["show".into()]).await.unwrap();
        assert!(shown.text.contains(&command), "{}", shown.text);
        assert_eq!(
            shown.value["unreadable"],
            json!([format!("codex.{}", r.account)])
        );

        let (req, ov) = rewrite_req("ov-mend", "codex", &r.account, 5.0, "20261218T200000Z");
        let hgl_ai_kit::WayOutcome::Done(changed) = svc.way(&ctx, &req, &ov).await else {
            panic!("case {n}: the rewrite was refused");
        };
        assert_eq!(changed.before, Some(value));
        assert_eq!(svc.handle(&ctx, &held_up).await, hgl_ai_kit::Handled::Done);
        let record = stored(&hub, &r).await;
        assert_eq!(record.place, held_up.place.seq);
        let figures: Vec<_> = record
            .buckets
            .iter()
            .map(|b| (b.window.as_str(), b.used_pct))
            .collect();
        assert_eq!(figures.len(), 3, "{figures:?}");
        assert!(figures.contains(&("5h", 5.0)), "{figures:?}");
        assert!(figures.contains(&("week", 100.0)), "{figures:?}");
        assert!(figures.contains(&("month", 10.0)), "{figures:?}");
        assert_eq!(record.exhaustion.len(), 1);
        assert_eq!(record.exhaustion[0].window, "month");
        let holds = &record.operator.as_ref().unwrap().windows;
        let mut requests: Vec<_> = holds.iter().map(|w| w.request.as_str()).collect();
        requests.sort_unstable();
        assert_eq!(requests, ["ov-mend", "ov-week"]);
    }
}

/// hgl-ai#4778: where a rewrite cannot tell what else holds the account it is refused, and
/// says what is left. Neither it nor `forget` changes the record.
#[tokio::test]
async fn a_record_that_no_rewrite_can_mend_is_left_as_it_is() {
    let other = record_from(&reading("host-1", "other", "20261218T160000Z"), 1);
    for (n, junk) in [
        json!("junk"),
        json!({"not": "a record"}),
        serde_json::to_value(&other).unwrap(),
    ]
    .into_iter()
    .enumerate()
    {
        let (bus, hub, svc, ctx) = fixture();
        let r = reading("host-1", &format!("junk-{n}"), "20261218T160000Z");
        spoil(&hub, &r, junk.clone()).await;
        let held_up = sent(&bus, &r, "junk-1").await;
        stuck_on(svc.handle(&ctx, &held_up).await);

        let (req, ov) = rewrite_req("ov-junk", "codex", &r.account, 5.0, "20261218T200000Z");
        let hgl_ai_kit::WayOutcome::Refused(why) = svc.way(&ctx, &req, &ov).await else {
            panic!("case {n}: the rewrite was not refused");
        };
        assert!(why.contains("no way drops the record yet"), "{why}");
        assert!(why.contains("hgl-ai usage override skip MESSAGE"), "{why}");
        let forget = ["forget".into(), r.account.clone()];
        command::run(&hub, &forget).await.unwrap_err();
        let name = usage_doc_name(r.runtime, &r.account);
        assert_eq!(hub.doc_get(&name).await.unwrap().unwrap().value, junk);
    }
}

/// hgl-ai#4778: a rewrite that a stop left unfinished, on a record that cannot be read now,
/// kept the service from its start. The start finishes it where it mends the record, and
/// refuses it where it cannot.
#[tokio::test]
async fn an_unfinished_rewrite_of_an_unreadable_record_does_not_stop_the_start() {
    for (n, mends) in [true, false].into_iter().enumerate() {
        let (_bus, hub, _svc, _ctx) = fixture();
        let r = reading("host-1", &format!("unfinished-{n}"), "20261218T160000Z");
        let mut junk = json!({"not": "a record"});
        if mends {
            junk = serde_json::to_value(record_from(&r, 1)).unwrap();
            junk["buckets"][0]["used_pct"] = json!(150);
        }
        spoil(&hub, &r, junk).await;
        hub.doc_create(
            &rewrite_doc_name("ov-unfinished"),
            json!({
                "state": "pending",
                "target": usage_doc_name(r.runtime, &r.account),
                "request_id": "ov-unfinished",
                "buckets": [{"scope": "all", "window": "5h", "used_pct": 5.0,
                    "resets_at": "20261218T200000Z"}],
                // The record moved since.
                "before_rev": 0,
                "before": {},
                "after": {},
            }),
        )
        .await
        .unwrap();

        let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
        running.stop().await.unwrap();
        let journal = hub
            .doc_get(&rewrite_doc_name("ov-unfinished"))
            .await
            .unwrap()
            .unwrap();
        if mends {
            assert_eq!(journal.value["state"], "done");
            assert_eq!(stored(&hub, &r).await.buckets[0].used_pct, 5.0);
        } else {
            assert_eq!(journal.value["state"], "refused");
        }
    }
}

/// hgl-ai#4778: a reading that names one window twice left the second figure in place, so the
/// account stayed spent after a rewrite that was done.
#[tokio::test]
async fn a_rewrite_replaces_each_figure_of_its_window() {
    let (bus, hub, svc, ctx) = fixture();
    let mut r = reading("host-1", "twice", "20261218T160000Z");
    r.buckets[0].used_pct = 100.0;
    let again = r.buckets[0].clone();
    r.buckets.push(again);
    give(&bus, &svc, &ctx, &r, "twice-1").await;
    assert_eq!(stored(&hub, &r).await.buckets.len(), 2);
    let (req, ov) = rewrite_req("ov-twice", "codex", &r.account, 5.0, "20261218T200000Z");
    assert!(matches!(
        svc.way(&ctx, &req, &ov).await,
        hgl_ai_kit::WayOutcome::Done(_)
    ));
    let held = stored(&hub, &r).await;
    assert_eq!((held.buckets.len(), held.buckets[0].used_pct), (1, 5.0));
    // Nor does the next one inside the hold bring it back.
    r.observed_at = "20261218T163000Z".into();
    give(&bus, &svc, &ctx, &r, "twice-2").await;
    let held = stored(&hub, &r).await;
    assert_eq!((held.buckets.len(), held.buckets[0].used_pct), (1, 5.0));
}

/// hgl-ai#4778: usage's own label and forgotten marker hold up no figures when they cannot
/// be read, and their commands set them again.
#[tokio::test]
async fn an_unreadable_label_or_marker_does_not_hold_up_a_reading() {
    let (bus, hub, svc, ctx) = fixture();
    let mut r = reading("host-1", "marks", "20261218T160000Z");
    let marker = format!("doc.usage.forgotten.{}", r.account);
    for name in [label_doc_name(&r.account), marker] {
        hub.doc_create(&name, json!("junk")).await.unwrap();
    }
    give(&bus, &svc, &ctx, &r, "marks-1").await;
    assert_eq!(stored(&hub, &r).await.label, None);

    store::write_label(&hub, &r.account, Some("max-1"))
        .await
        .unwrap();
    r.observed_at = "20261218T163000Z".into();
    give(&bus, &svc, &ctx, &r, "marks-2").await;
    assert_eq!(stored(&hub, &r).await.label.as_deref(), Some("max-1"));
    store::forget_account(&hub, &r.account).await.unwrap();
    assert!(store::read_records(&hub).await.unwrap().is_empty());
}

/// hgl-ai#4778: a login whose clock ran ahead reported a shared account and is gone, so the
/// other login's readings do not count. `usage show` names `forget`, and then they do.
#[tokio::test]
async fn forget_gets_past_an_observation_ahead_of_the_clock() {
    let clock = Arc::new(ScriptedClock::new(parse_stamp("20261218T170000Z").unwrap()));
    let bus = MemoryHub::new(clock);
    let hub = bus.connect("usage");
    let svc = UsageService::default();
    let ctx = hgl_ai_kit::Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };
    let ahead = reading("host-1", "shared", "20270101T000000Z");
    give(&bus, &svc, &ctx, &ahead, "ahead-1").await;
    let mut right = reading("host-2", "shared", "20261218T165000Z");
    right.buckets[0].used_pct = 5.0;
    give(&bus, &svc, &ctx, &right, "right-1").await;
    assert_eq!(stored(&hub, &right).await.host, "host-1");

    let shown = command::run(&hub, &["show".into()]).await.unwrap();
    let command = format!("`hgl-ai usage forget {}`", right.account);
    assert!(shown.text.contains(&command), "{}", shown.text);
    command::run(&hub, &["forget".into(), right.account.clone()])
        .await
        .unwrap();
    give(&bus, &svc, &ctx, &right, "right-2").await;
    let held = stored(&hub, &right).await;
    assert_eq!(
        (held.host.as_str(), held.buckets[0].used_pct),
        ("host-2", 5.0)
    );
}

/// hgl-ai#4778: `usage show` says which window keeps work off an account, also where its own
/// figure is low, and names the rewrite.
#[test]
fn show_names_what_is_spent_and_the_way_past_it() {
    let now = parse_stamp("20261218T170000Z").unwrap();
    let mut rec = record_from(&reading("host-1", "spent", "20261218T165000Z"), 1);
    let command = format!("hgl-ai usage override rewrite {}", rec.key());
    assert!(!hgl_ai_usage::table(std::slice::from_ref(&rec), now).contains(&command));
    rec.exhaustion = vec![
        UsageExhaustion {
            scope: "all".into(),
            window: "5h".into(),
            observed_at: "20261218T160000Z".into(),
            resets_at: "20261218T200000Z".into(),
            plan: None,
        },
        UsageExhaustion {
            scope: "all".into(),
            window: "5h".into(),
            observed_at: "20261218T160500Z".into(),
            resets_at: "20261218T200000Z".into(),
            plan: Some("pro".into()),
        },
    ];
    let shown = hgl_ai_usage::table(std::slice::from_ref(&rec), now);
    assert_eq!(
        shown
            .matches("spent: all 5h until 20261218T200000Z")
            .count(),
        1,
        "{shown}"
    );
    assert!(shown.contains(&command), "{shown}");

    // A full window keeps work off until a reading, also after its reset.
    rec.exhaustion.clear();
    rec.buckets[0].used_pct = 100.0;
    rec.buckets[0].resets_at = Some("20261218T165500Z".into());
    let shown = hgl_ai_usage::table(&[rec], now);
    assert!(
        shown.contains("spent: all 5h: its reset 20261218T165500Z has passed"),
        "{shown}"
    );
    assert!(shown.contains(&command), "{shown}");
}

fn fail_read(ctx: &hgl_ai_kit::Ctx, key: &str) -> Arc<FaultHub> {
    Arc::new(FaultHub {
        inner: ctx.hub.clone(),
        fail_get: std::sync::Mutex::new(Some(key.into())),
        lose_create_ack: std::sync::Mutex::new(None),
        lose_update_ack: std::sync::Mutex::new(None),
    })
}

#[tokio::test]
async fn failed_journal_read_defers_the_same_request_and_releases_the_writer() {
    let (bus, hub, svc, mut ctx) = fixture();
    let r = reading("host-a", "rewrite", "20261218T160000Z");
    give(&bus, &svc, &ctx, &r, "initial").await;
    let (req, ov) = rewrite_req("defer", "codex", &r.account, 5.0, "20261218T200000Z");
    let key = rewrite_doc_name(&req.env.id);
    let fault = fail_read(&ctx, &key);
    ctx.hub = fault.clone();
    // A single failed read suffices to detect a retry inside the handler.
    assert!(svc.way_or_later(&ctx, &req, &ov).await.is_none());
    assert!(hub.doc_get(&key).await.unwrap().is_none());
    let mut other = reading("host-b", "other", "20261218T161000Z");
    other.login = "codex-b".into();
    give(&bus, &svc, &ctx, &other, "other-reading").await;

    let target = usage_doc_name(r.runtime, &r.account);
    *fault.lose_update_ack.lock().unwrap() = Some(target.clone());
    assert!(svc.way_or_later(&ctx, &req, &ov).await.is_none());
    let written = hub.doc_get(&target).await.unwrap().unwrap();
    assert_eq!(
        hub.doc_get(&key).await.unwrap().unwrap().value["state"],
        "pending"
    );
    *fault.fail_get.lock().unwrap() = Some(key.clone());
    assert!(svc.way_or_later(&ctx, &req, &ov).await.is_none());
    assert!(matches!(
        svc.way_or_later(&ctx, &req, &ov).await,
        Some(hgl_ai_kit::WayOutcome::Done(_))
    ));
    assert_eq!(
        hub.doc_get(&target).await.unwrap().unwrap().revision,
        written.revision
    );
    assert_eq!(
        hub.doc_get(&key).await.unwrap().unwrap().value["state"],
        "done"
    );
}

#[tokio::test]
async fn a_reading_skips_another_accounts_finished_rewrite() {
    let (bus, _, svc, mut ctx) = fixture();
    let r = reading("host-a", "rewritten", "20261218T160000Z");
    give(&bus, &svc, &ctx, &r, "initial").await;
    let (req, ov) = rewrite_req("finished", "codex", &r.account, 5.0, "20261218T200000Z");
    assert!(matches!(
        svc.way_or_later(&ctx, &req, &ov).await,
        Some(hgl_ai_kit::WayOutcome::Done(_))
    ));
    let fault = fail_read(&ctx, &rewrite_doc_name(&req.env.id));
    ctx.hub = fault.clone();
    let mut other = reading("host-b", "other", "20261218T161000Z");
    other.login = "codex-b".into();
    give(&bus, &svc, &ctx, &other, "other-reading").await;
    assert!(fault.fail_get.lock().unwrap().is_some());
}

#[tokio::test]
async fn losing_the_account_cas_settles_the_winners_lost_ack_before_rebase() {
    let (bus, hub, svc, ctx) = fixture();
    let r = reading("host-a", "competing", "20261218T160000Z");
    give(&bus, &svc, &ctx, &r, "initial").await;
    let target = usage_doc_name(r.runtime, &r.account);
    let (a, first) = rewrite_req("first", "codex", &r.account, 5.0, "20261218T200000Z");
    let (b, second) = rewrite_req("second", "codex", &r.account, 90.0, "20261218T210000Z");
    let fault = fail_read(&ctx, "unused");
    *fault.lose_update_ack.lock().unwrap() = Some(target.clone());
    let mut other = ctx.clone();
    other.hub = fault;
    let writer = UsageService::default();
    let gate = bus.gate(&format!("create:{}", rewrite_doc_name("first")));
    let one = writer.way_or_later(&other, &a, &first);
    tokio::pin!(one);
    tokio::select! {
        () = gate.reached() => {}
        _ = &mut one => panic!("first request passed its journal create"),
    }
    let update = bus.gate(&format!("put:{target}"));
    let two = svc.way_or_later(&ctx, &b, &second);
    tokio::pin!(two);
    tokio::select! {
        () = update.reached() => {}
        _ = &mut two => panic!("second request passed its account update"),
    }
    gate.open();
    assert!(one.await.is_none());
    update.open();
    assert!(matches!(two.await, Some(hgl_ai_kit::WayOutcome::Done(_))));
    let rev = hub.doc_get(&target).await.unwrap().unwrap().revision;
    assert!(matches!(
        writer.way_or_later(&ctx, &a, &first).await,
        Some(hgl_ai_kit::WayOutcome::Done(_))
    ));
    assert_eq!(stored(&hub, &r).await.buckets[0].used_pct, 90.0);
    assert_eq!(hub.doc_get(&target).await.unwrap().unwrap().revision, rev);
}
