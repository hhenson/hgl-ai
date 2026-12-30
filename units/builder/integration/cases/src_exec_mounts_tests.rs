#[cfg(feature = "integration")]
#[test]
fn child_setup_errno_and_signal_reach_the_parent() {
    let cache = Mutex::new(None);
    // SAFETY: both callbacks use only raw errno handling or kill/getpid.
    unsafe {
        let err = decide(&cache, || {
            super::super::launch::trial_mounts(|| {
                trial_status(Err(SetupError::Mount(io::Error::from_raw_os_error(
                    libc::EIO,
                ))))
            })
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        let err = decide(&cache, || {
            super::super::launch::trial_mounts(|| {
                libc::kill(libc::getpid(), libc::SIGKILL);
                Ok(0)
            })
        })
        .unwrap_err();
        assert!(err.to_string().contains("signal: 9"), "{err}");
    }
    assert_eq!(*cache.lock().unwrap(), None);
}
