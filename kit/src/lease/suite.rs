//! The lease cases from crates/bus/tests/live/lease.rs (96f595fd) on both hubs.
//! Kept beside the implementation to discard a refresh reply and to submit
//! a former writer's already prepared update directly at the CAS boundary.

use super::*;
use crate::Clock;
use crate::testing::hub_suite::Fixture;

const TTL: Duration = Duration::seconds(12);

pub(crate) async fn run(f: &dyn Fixture) {
    let a = f.connect("docs").await;
    let b = f.connect("docs").await;
    concurrent_acquirers(&a, &b).await;
    concurrent_writes(&a, &b).await;
    release_and_takeover(&a, &b).await;
    expiry_and_fencing(f, &a, &b).await;
    late_refresh_reply(f, &a, &b).await;
    write_after_lost_refresh_reply(f, &a, &b).await;
    same_holder_and_second(&a, &b).await;
}

async fn concurrent_writes(a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.race";
    let mut lease = lock_acquire(a.clone(), name, "writer", TTL).await.unwrap();
    let token = lease.revision();
    let other = encode(name, json!({"winner": 2}), lease.record()).unwrap();
    let (left, right) = tokio::join!(
        fenced_write(&mut lease, token, json!({"winner": 1})),
        b.doc_update(name, other, token)
    );
    let (revision, winner) = match (left, right) {
        (Ok(r), Err(HubError::Conflict { .. })) => (r, 1),
        (Err(LeaseError::LeaseLost { .. }), Ok(r)) => (r, 2),
        results => panic!("expected exactly one write: {results:?}"),
    };
    let doc = a.doc_get(name).await.unwrap().unwrap();
    assert_eq!(doc.revision, revision);
    assert_eq!(doc.value["winner"], winner);
}

async fn concurrent_acquirers(a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.land.alpha";
    let (ra, rb) = tokio::join!(
        lock_acquire(a.clone(), name, "first", TTL),
        lock_acquire(b.clone(), name, "second", TTL)
    );
    let (won, lost, loser) = match (ra, rb) {
        (Ok(l), Err(e)) => (l, e, "second"),
        (Err(e), Ok(l)) => (l, e, "first"),
        (Ok(_), Ok(_)) => panic!("both acquired {name}"),
        (Err(x), Err(y)) => panic!("neither acquired {name}: {x}, {y}"),
    };
    assert!(
        matches!(lost, LeaseError::Held { name: ref key, ref holder, since }
        if key == name && holder == &won.record().holder && holder != loser
            && since == won.record().acquired_at)
    );
    assert!(lost.to_string().contains("is held by"));
    let other = lock_acquire(a.clone(), "doc.docs.land.beta", "other", TTL)
        .await
        .unwrap();
    assert!(other.release().await.unwrap());
    assert!(won.release().await.unwrap());
    assert!(matches!(
        lock_acquire(a.clone(), "doc.docs.bad..name", "bad", TTL).await,
        Err(LeaseError::Hub(HubError::Invalid(_)))
    ));
}

async fn release_and_takeover(a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.release";
    assert_eq!(lock_get(a.as_ref(), name).await.unwrap(), None);
    let first = lock_acquire(a.clone(), name, "first", TTL).await.unwrap();
    let dead = first.record().clone();
    assert_eq!(
        lock_get(b.as_ref(), name).await.unwrap().as_ref(),
        Some(&dead)
    );
    assert!(first.release().await.unwrap());
    assert_eq!(lock_get(a.as_ref(), name).await.unwrap(), None);
    let second = lock_acquire(b.clone(), name, "second", TTL).await.unwrap();
    assert!(matches!(
        lock_take_over(a.clone(), name, "third", TTL, &dead).await,
        Err(LeaseError::Held { holder, .. }) if holder == "second"
    ));
    let (x, y) = tokio::join!(
        lock_take_over(a.clone(), name, "third", TTL, second.record()),
        lock_take_over(b.clone(), name, "fourth", TTL, second.record())
    );
    assert_ne!(x.is_ok(), y.is_ok(), "one takes it over");
    let third = x.or(y).unwrap();
    assert!(!second.release().await.unwrap());
    assert_eq!(
        lock_get(a.as_ref(), name).await.unwrap().as_ref(),
        Some(third.record())
    );
    assert!(third.release().await.unwrap());
}

async fn expiry_and_fencing(f: &dyn Fixture, a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.expiry";
    let initial = json!({"asks": []});
    a.doc_create(name, initial.clone()).await.unwrap();
    let mut old = lock_acquire(a.clone(), name, "old", TTL).await.unwrap();
    assert_eq!(old.value(), &initial);
    let generation = old.generation();
    for _ in 0..3 {
        f.clock().advance(TTL / 2);
        let before = old.revision();
        old.refresh().await.unwrap();
        assert!(old.revision() > before);
        assert_eq!(old.generation(), generation);
        assert!(matches!(
            lock_acquire(b.clone(), name, "new", TTL).await,
            Err(LeaseError::Held { .. })
        ));
    }
    let token = old.revision();
    let data = json!({"asks": [1]});
    let written = fenced_write(&mut old, token, data.clone()).await.unwrap();
    assert!(written > token);
    assert!(matches!(
        fenced_write(&mut old, token, json!({})).await,
        Err(LeaseError::Hub(HubError::Conflict { .. }))
    ));
    old.confirm().await.unwrap();
    let delayed = encode(name, json!({"asks": [2]}), old.record()).unwrap();

    f.clock().advance(TTL);
    assert_eq!(lock_get(a.as_ref(), name).await.unwrap(), None);
    assert!(matches!(
        old.refresh().await,
        Err(LeaseError::LeaseLost { .. })
    ));
    assert!(matches!(
        fenced_write(&mut old, written, json!({})).await,
        Err(LeaseError::LeaseLost { .. })
    ));
    let mut new = lock_acquire(b.clone(), name, "new", TTL).await.unwrap();
    assert!(new.generation() > written);
    assert_eq!(new.value(), &data);
    // Even a write already past confirm loses to acquisition alone.
    assert!(matches!(
        old.replace(delayed).await,
        Err(LeaseError::LeaseLost { .. })
    ));
    let token = new.revision();
    let next = json!({"done": true});
    let rev = fenced_write(&mut new, token, next.clone()).await.unwrap();
    assert!(!old.release().await.unwrap());
    assert_eq!(a.doc_get(name).await.unwrap().unwrap().revision, rev);
    assert!(new.release().await.unwrap());
    assert_eq!(a.doc_get(name).await.unwrap().unwrap().value, next);
}

async fn late_refresh_reply(f: &dyn Fixture, a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.late";
    let mut lease = lock_acquire(a.clone(), name, "first", TTL).await.unwrap();
    let before = lease.revision();
    f.clock().advance(TTL / 2);
    // Let the hub commit, then discard the reply as if the caller cancelled.
    let committed = lease.write_refresh().await.unwrap().0;
    assert!(committed > before);
    assert_eq!(lease.revision(), before);
    f.clock().advance(TTL / 2);
    lease.refresh().await.unwrap();
    assert!(lease.revision() > committed);
    assert_eq!(lease.record().until, f.clock().now() + TTL);
    assert!(matches!(
        lock_acquire(b.clone(), name, "second", TTL).await,
        Err(LeaseError::Held { .. })
    ));
    lease.write_refresh().await.unwrap();
    assert!(lease.release().await.unwrap());
    assert_eq!(lock_get(b.as_ref(), name).await.unwrap(), None);
}

async fn write_after_lost_refresh_reply(f: &dyn Fixture, a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.write-after-refresh";
    let mut lease = lock_acquire(a.clone(), name, "writer", TTL).await.unwrap();
    let token = lease.revision();
    f.clock().advance(TTL / 2);
    let (committed, renewed) = lease.write_refresh().await.unwrap();
    // The original deadline has passed. Only the unanswered refresh is live.
    f.clock().advance(TTL / 2);
    let written = fenced_write(&mut lease, token, json!({"count":1}))
        .await
        .unwrap();
    assert!(written > committed);
    assert_eq!(lease.record(), &renewed);
    let doc = b.doc_get(name).await.unwrap().unwrap();
    assert_eq!(doc.revision, written);
    assert_eq!(split(doc).unwrap(), (json!({"count":1}), Some(renewed)));
    assert!(matches!(
        fenced_write(&mut lease, token, json!({})).await,
        Err(LeaseError::Hub(HubError::Conflict { .. }))
    ));
    assert!(lease.release().await.unwrap());
}

async fn same_holder_and_second(a: &Arc<dyn Hub>, b: &Arc<dyn Hub>) {
    let name = "doc.docs.twin";
    let mut old = lock_acquire(a.clone(), name, "same", TTL).await.unwrap();
    assert_eq!(old.record().token.len(), 32);
    old.write_refresh().await.unwrap();
    let mut new = lock_take_over(b.clone(), name, "same", TTL, old.record())
        .await
        .unwrap();
    assert_eq!(new.record().acquired_at, old.record().acquired_at);
    assert_ne!(new.record().token, old.record().token);
    let token = old.revision();
    assert!(matches!(
        fenced_write(&mut old, token, json!({"stale": true})).await,
        Err(LeaseError::LeaseLost { .. })
    ));
    assert!(matches!(
        old.refresh().await,
        Err(LeaseError::LeaseLost { .. })
    ));
    new.refresh().await.unwrap();
    assert!(matches!(
        old.refresh().await,
        Err(LeaseError::LeaseLost { .. })
    ));
    assert!(!old.release().await.unwrap());
    assert_eq!(
        a.doc_get(name).await.unwrap().unwrap().revision,
        new.revision()
    );
    assert!(new.release().await.unwrap());
}
