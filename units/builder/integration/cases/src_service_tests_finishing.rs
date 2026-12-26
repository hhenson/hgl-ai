/// A process that was killed just before the start: it is known until the start has ended
/// its commands.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_start_forgets_a_killed_process_once_it_has_taken_over() {
    let (_memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let left = root.path().join("live/process.1.0");
    std::fs::create_dir_all(left.parent().unwrap()).unwrap();
    std::fs::write(&left, "").unwrap();
    let beside = worker.look_beside(h.as_ref()).await.unwrap();
    assert_eq!(beside.gone(), [1]);
    assert!(left.exists());
    let ownership = worker.start(h.clone()).await.unwrap();
    assert!(!left.exists());
    ownership.abort();
}
