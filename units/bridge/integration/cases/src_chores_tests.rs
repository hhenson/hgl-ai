/// A stopped process cannot answer. Expiry must collect its status
/// before returning to the caller that owns the reservation.
#[tokio::test(start_paused = true)]
async fn a_request_deadline_kills_and_reaps_the_group_leader() {
    use kit::Clock;
    use std::os::unix::process::ExitStatusExt;

    let mut child = Command::new("sh")
        .args(["-c", "kill -STOP $$"])
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let clock = kit::ScriptedClock::at_epoch();
    let until = clock.now() + tuning::beat();
    {
        let request = bounded_request(
            &clock,
            until,
            "follow",
            &mut child,
            async |child| {
                child.wait().await?;
                Ok(Value::Null)
            },
            terminate,
        );
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        clock.set(until);
        assert!(request.await.is_err());
    }
    assert!(child.id().is_none());
    assert_eq!(
        child.try_wait().unwrap().unwrap().signal(),
        Some(libc::SIGKILL)
    );
}
