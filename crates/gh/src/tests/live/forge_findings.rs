//! FORGE-5's finding records in a live hub (hgl-ai#833): the Forgejo provider's store is
//! the hub's state bucket. A thread seen by two processes at once has one record; a close
//! made on a stale revision is refused; a restarted process reads the resolution back.
//! Scope: live NATS JetStream.

use super::*;
use crate::forge::forgejo::findings::{self, FindingStore, Resolved, ThreadKey};

fn key(thread: u64) -> ThreadKey {
    ThreadKey {
        forge: "https://forge.example.test/forge/api/v1".into(),
        repo: "org-alpha/alpha".into(),
        pr: 7,
        thread,
    }
}

#[tokio::test]
async fn finding_records_open_once_and_close_once_in_a_live_hub() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let t = key(101);
    // Two processes see the thread at once: one record, the same marker for both.
    let (ra, rb) = tokio::join!(
        findings::ensure_open(&a as &dyn FindingStore, &t),
        findings::ensure_open(&b as &dyn FindingStore, &t)
    );
    let ((ra, rev), (rb, _)) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ra.marker, rb.marker);
    assert!(ra.resolved.is_none());
    assert!(a.state_get(&t.key()).await.unwrap().is_some());
    // A claim at the revision read wins; a second at the same revision is refused.
    let mut claimed = ra.clone();
    claimed.pending = Some(findings::Pending {
        owner: findings::nonce(),
        head: HEAD.into(),
        reply: findings::reply_digest("fixed"),
        at: 0,
        login: None,
        text: None,
    });
    let rev2 = findings::replace(&a, &t, &claimed, rev)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        findings::replace(&b, &t, &claimed, rev).await.unwrap(),
        None
    );
    // Closed once; a restarted process reads it closed.
    claimed.pending = None;
    claimed.resolved = Some(Resolved {
        head: HEAD.into(),
        covered: 101,
    });
    assert!(
        findings::replace(&a, &t, &claimed, rev2)
            .await
            .unwrap()
            .is_some()
    );
    drop(a);
    let c = bus(&h).await;
    let (back, _) = findings::read(&c, &t).await.unwrap().unwrap();
    assert!(
        back.covers(101) && !back.covers(102),
        "a later comment opens it again"
    );
    assert_eq!(back.resolved.unwrap().head, HEAD);
    // Another thread's record is another key.
    assert_ne!(key(102).key(), t.key());
    assert!(findings::read(&c, &key(102)).await.unwrap().is_none());
}
