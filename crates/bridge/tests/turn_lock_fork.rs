#![cfg(unix)]

mod forked;

use forked::Forked;
use hgl_ai_bridge::lock::{FileLock, Purpose, TurnLock};

/// The child keeps the turn lock after the parent drops it, until the child exits.
#[tokio::test(start_paused = true)]
async fn turn_lock_held_by_a_forked_child_after_drop() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path();
    let dir = root.join("w1/demo-1");
    let start = async || {
        let turn = FileLock::turn(root, &dir, Purpose::Start).await.unwrap();
        match turn {
            TurnLock::Taken(lock) => lock,
            TurnLock::Busy(why) => panic!("unexpected contention: {why}"),
        }
    };

    let lock = start().await;
    let child = Forked::spawn();
    drop(lock);
    let during = FileLock::try_turn(root, &dir);
    child.finish();
    assert!(
        during.unwrap().is_none(),
        "the child still holds the turn lock"
    );
    let _held = start().await;
}
