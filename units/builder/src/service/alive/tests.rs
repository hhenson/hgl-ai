use super::*;
use hgl_ai_kit::hub::memory::MemoryHub;

/// Both builders withdraw. After the scan reads B's sign at 11, B may sign again
/// at 12 before the caller checks whether it can answer for A (hgl-ai#5910).
async fn peer_after_scan(next: Option<Duration>) -> Option<StandIn> {
    let (hub, clock) = MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let a = hub.connect("builder.host-a");
    let b = hub.connect("builder.host-b");
    let op = hub.connect("operator");
    clock.advance(chrono::Duration::seconds(10));
    beat(&a, "host-a", 1, Duration::ZERO, false).await.unwrap();
    clock.advance(chrono::Duration::seconds(1));
    beat(&b, "host-b", 1, Duration::ZERO, false).await.unwrap();

    let scan = hub.gate("get:doc.builder.sign.host-b");
    let (peer, ()) = tokio::join!(stand_in(&op, "host-a"), async {
        scan.reached().await;
        if let Some(holds) = next {
            clock.advance(chrono::Duration::seconds(1));
            beat(&b, "host-b", 1, holds, false).await.unwrap();
        }
        scan.open();
    });
    peer.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_peer_cannot_stand_in() {
    assert!(peer_after_scan(None).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn repeating_a_withdrawal_does_not_make_a_stand_in() {
    assert!(peer_after_scan(Some(Duration::ZERO)).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_resumes_answering_can_stand_in() {
    let peer = peer_after_scan(Some(Duration::from_secs(60)))
        .await
        .unwrap();
    assert_eq!(peer.host, "host-b");
    assert!(peer.gone);
}
