//! Keep this test in its own executable. A sibling test's fork can inherit
//! the owner and prompt locks and hold them past every paused-time retry.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;

use hgl_ai_bridge::lock::{FileLock, Purpose, TurnLock};

#[tokio::test(start_paused = true)]
async fn turn_lock_releases_on_last_drop() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path();
    let dir = root.join("w1/demo-7");
    let path = FileLock::try_turn(root, &dir)
        .unwrap()
        .unwrap()
        .path()
        .to_owned();
    assert!(hgl_ai_config::work_locks::is_turn_lock(
        path.file_name().unwrap().to_str().unwrap()
    ));
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!dir.exists());
    std::fs::write(&path, "stale").unwrap();

    let start = async || {
        let turn = FileLock::turn(root, &dir, Purpose::Start).await.unwrap();
        match turn {
            TurnLock::Taken(lock) => lock,
            TurnLock::Busy(why) => panic!("unexpected contention: {why}"),
        }
    };
    let lock = start().await;
    assert_eq!(
        path.metadata().unwrap().len(),
        0,
        "taking a turn lock empties it"
    );
    assert!(lock.id().is_some());
    let mut stdin = lock.input(b"the prompt\n").unwrap();
    let mut got = String::new();
    stdin.read_to_string(&mut got).unwrap();
    assert_eq!(got, "the prompt\n", "the descriptor reads the input");
    assert!(stdin.write_all(b"child write").is_err());

    let shared = lock.share().unwrap();
    drop(lock);
    assert!(
        FileLock::try_turn(root, &dir).unwrap().is_none(),
        "the shared descriptors still hold it"
    );
    drop((shared, stdin));
    let _held = start().await;
    assert_eq!(path.metadata().unwrap().len(), 0, "emptied again");
}
