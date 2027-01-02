//! Watch regressions for hgl-ai#8793: bucket recreation, unseen changes before `cause()`,
//! and store restores.

use std::sync::Arc;
use std::task::Poll;

use async_trait::async_trait;
use futures::StreamExt as _;
use serde_json::json;

use super::*;
use crate::clock::Time;
use crate::hub::memory::MemoryClient;
use crate::hub::{Deliveries, Doc, Revisions, SendReceipt, StreamState};

/// Point 2: recreating the watched unit's bucket and writing a new value at revision 1
/// while the lane is stopped must be reported on restart, not skipped as the same revision.
#[tokio::test]
async fn a_watch_sees_a_change_at_the_same_revision_after_bucket_recreation() {
    let (hub, _) = MemoryHub::scripted();
    let other = hub.connect("other");
    let name = "doc.other.seen";
    let first = other.doc_create(name, json!("A")).await.unwrap();
    assert_eq!(first, Revision(1));

    let a = lane(&hub, "a").await;
    let watch = Effect::Watch {
        tag: "t".into(),
        doc: name.into(),
    };
    a.commit(&(), vec![watch]).await.unwrap();
    a.wait().await.unwrap();
    let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
        panic!("expected initial value A");
    };
    assert_eq!((doc.revision, doc.value), (Revision(1), json!("A")));
    a.done().await.unwrap();
    drop(a);

    hub.remake_stream("KV_doc_other");
    let second = other.doc_create(name, json!("B")).await.unwrap();
    assert_eq!(second, Revision(1));

    let a = lane(&hub, "a").await;
    let mut waiting = Box::pin(a.wait());
    assert!(
        matches!(futures::poll!(&mut waiting), Poll::Ready(Ok(()))),
        "watch skipped value B at revision 1 after bucket recreation"
    );
    let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
        panic!("expected new value B");
    };
    assert_eq!((doc.revision, doc.value), (Revision(1), json!("B")));
    a.done().await.unwrap();

    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
    let a = lane(&hub, "a").await;
    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
}

/// If a document is recreated between `wait()` seeing a deletion and `cause()` reading the
/// live value, `Watched.seen` must advance to what `cause()` delivered so a subsequent
/// deletion or empty bucket recreation is not missed forever.
#[tokio::test]
async fn a_deletion_after_a_recreate_delivered_by_cause_is_not_missed() {
    for remake_empty in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let other = hub.connect("other");
        let name = "doc.other.seen";
        let rev1 = other.doc_create(name, json!("A")).await.unwrap();

        let a = lane(&hub, "a").await;
        let watch = Effect::Watch {
            tag: "t".into(),
            doc: name.into(),
        };
        a.commit(&(), vec![watch]).await.unwrap();
        a.wait().await.unwrap();
        assert!(matches!(
            a.cause().await.unwrap(),
            Some(Cause::Changed { .. })
        ));
        a.done().await.unwrap();

        // `wait()` sees the deletion (`seen = Revision(0)`), then `other` creates B before
        // `cause()` runs so the step is delivered B.
        other.doc_delete(name, rev1).await.unwrap();
        a.wait().await.unwrap();
        let rev2 = other.doc_create(name, json!("B")).await.unwrap();
        let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
            panic!("expected value B");
        };
        assert_eq!((doc.revision, doc.value), (rev2, json!("B")));
        a.done().await.unwrap();

        // Now B disappears before the next `wait()`.
        if remake_empty {
            hub.remake_stream("KV_doc_other");
        } else {
            other.doc_delete(name, rev2).await.unwrap();
        }
        let mut waiting = Box::pin(a.wait());
        assert!(
            matches!(futures::poll!(&mut waiting), Poll::Ready(Ok(()))),
            "watch missed deletion after cause() delivered B (remake_empty={remake_empty})"
        );
        let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
            panic!("expected deletion");
        };
        assert!(doc.is_deleted());
        a.done().await.unwrap();
    }
}

/// Hub wrapper serving a restored snapshot of one watched document at its original bucket
/// creation time and revision (as after restoring NATS store files while stopped).
struct RestoredDocHub {
    inner: MemoryClient,
    doc: Doc,
    stream: StreamState,
}

#[async_trait]
impl Hub for RestoredDocHub {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn host(&self) -> Option<&str> {
        self.inner.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.inner.clock()
    }
    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        self.inner.publish(event).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.inner.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.inner.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.inner.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.inner.requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.inner.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.inner.answer(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.inner.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.inner.fetch(id).await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        if of == self.doc.name {
            return Ok(self.stream.clone());
        }
        self.inner.stream_state(of).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.inner.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        if name == self.doc.name {
            return Ok(Some(self.doc.clone()));
        }
        self.inner.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.inner.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.inner.doc_create(name, value).await
    }
    async fn doc_create_new(&self, name: &str, value: Value) -> Result<Revision> {
        self.inner.doc_create_new(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.inner.doc_update(name, value, revision).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.inner.doc_delete(name, revision).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        if name == self.doc.name {
            let snapshot = self.doc.clone();
            return Ok(futures::stream::once(async move { Ok(snapshot) })
                .chain(futures::stream::pending())
                .boxed());
        }
        self.inner.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.inner.doc_keys(prefix).await
    }
}

/// If `other` updates A (rev 1) to B (rev 2) between `wait()` and `cause()`, `cause()`
/// delivers B and must update `Watched.seen` to B so restoring the store to the rev-1 A
/// snapshot while stopped is reported on restart, not skipped as already seen.
#[tokio::test]
async fn a_store_restore_to_an_earlier_revision_after_cause_is_not_missed() {
    let (hub, _) = MemoryHub::scripted();
    let other = hub.connect("other");
    let name = "doc.other.seen";
    let rev1 = other.doc_create(name, json!("A")).await.unwrap();
    let snapshot_doc = other.doc_get(name).await.unwrap().unwrap();
    let snapshot_stream = other.stream_state(name).await.unwrap();

    let a = lane(&hub, "a").await;
    let watch = Effect::Watch {
        tag: "t".into(),
        doc: name.into(),
    };
    a.commit(&(), vec![watch]).await.unwrap();
    // `wait()` sees A (rev 1), then `other` updates to B (rev 2) before `cause()` runs.
    a.wait().await.unwrap();
    let rev2 = other.doc_update(name, json!("B"), rev1).await.unwrap();
    let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
        panic!("expected value B");
    };
    assert_eq!((doc.revision, doc.value), (rev2, json!("B")));
    a.done().await.unwrap();
    drop(a);

    // Restart against the store restored to the rev-1 A snapshot (same bucket creation time).
    let restored = Arc::new(RestoredDocHub {
        inner: hub.connect("worker"),
        doc: snapshot_doc,
        stream: snapshot_stream,
    });
    let a = Lane::open(restored, "worker", "a").await.unwrap();
    let mut waiting = Box::pin(a.wait());
    assert!(
        matches!(futures::poll!(&mut waiting), Poll::Ready(Ok(()))),
        "watch skipped restored rev-1 A snapshot after cause() delivered rev-2 B"
    );
    let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
        panic!("expected restored value A");
    };
    assert_eq!((doc.revision, doc.value), (rev1, json!("A")));
    a.done().await.unwrap();
    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
}
