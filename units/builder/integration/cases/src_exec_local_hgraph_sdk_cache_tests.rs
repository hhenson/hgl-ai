#[cfg(feature = "integration")]
#[test]
fn concurrent_jobs_install_once() {
    let (_tmp, c) = fixture();
    let start = std::sync::Barrier::new(2);
    let count = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                start.wait();
                c.install(TAG, &Cancel::default(), |stage, _, _| {
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tools(&c);
                    write(&c, &stage.join("sdk"));
                    Ok(SHA.into())
                })
                .unwrap();
            });
        }
    });
    assert_eq!(count.into_inner(), 1);
}
