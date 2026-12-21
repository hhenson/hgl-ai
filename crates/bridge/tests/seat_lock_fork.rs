#![cfg(unix)]

mod forked;

use forked::Forked;
use hgl_ai_bridge::lock::FileLock;

/// The seat lock is released when dropped, though a forked child still holds a copy
/// of its descriptor (#68).
#[test]
fn seat_lock_released_despite_a_forked_copy() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("seat.lock");
    let a = FileLock::try_exclusive(&p).unwrap().expect("free");
    let child = Forked::spawn();
    drop(a);
    let again = FileLock::try_exclusive(&p);
    child.finish();
    assert!(
        again.unwrap().is_some(),
        "the forked copy does not keep the seat"
    );
}
