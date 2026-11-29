//! Priority dispatch wakes promptly even when the inbox normally waits much longer.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_wakes_a_long_idle_fetch() {
    let mut h = harness();
    h.opts.fetch_wait = Duration::from_secs(20);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let seq = h.bus.push("w1", note(Kind::Assign, "w1", 7, "work"));
    tokio::time::timeout(Duration::from_secs(3), async {
        while h.bus.events(seq) != [Ev::Ack] {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sync must interrupt the idle fetch");
    stop(tx, j).await;
}
