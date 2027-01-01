/// A turn that runs through an outage of the refresh goes on, and ends once. Its command
/// is a real process, which the outage finds before it has started roles. So Tokio's clock
/// runs: a paused one could pass a deadline while the system has yet to run the process.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_running_turn_survives_an_outage() {
    let mut h = H::new(json!([])).await;
    let release = h.opts.data_dir.join("release");
    let status = std::process::Command::new("mkfifo").arg(&release).status();
    assert!(status.unwrap().success());
    // Open at both ends, so neither this open nor the write waits for the process, however
    // late it starts. What is written stays in the pipe for it.
    let mut gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&release)
        .unwrap();
    let program = h.opts.data_dir.join("waits");
    let text = format!(
        "#!/usr/bin/env bash\nread -r _ < '{}' || exit 1\nexec '{}' \"$@\"\n",
        release.display(),
        h.opts.roles.display()
    );
    std::fs::write(&program, text).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    h.opts.roles = program;
    let hub = Away::new(&h, false);
    let mut running = h.start_on(&hub).await;
    let place = h.send("long").await;
    h.state("busy", None).await;
    h.check_loop(&mut running).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    h.beat();
    // The injected hub clock passes the entire control seat lease.
    hub.stays(&h, 122).await;
    h.again(&hub);
    h.check_loop(&mut running).await;
    // The hub went and came back while the turn had yet to reach roles.
    assert!(hub.went());
    assert!(h.roles.runs().is_empty());
    assert_eq!(h.events("evt.bridge.turn").len(), 1);
    std::io::Write::write_all(&mut gate, b"go\n").unwrap();
    h.until_without_crash(|hub| hub.events(&place).contains(&Ev::Ack))
        .await;
    let turns = h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].body["outcome"], "clean");
    assert_eq!(h.roles.runs().len(), 1);
    running.stop().await.unwrap();
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_has_one_turn_through_an_outage_at_any_call() {
    an_outage_at_any_call(false).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_has_one_turn_though_the_answer_to_any_call_is_lost() {
    an_outage_at_any_call(true).await;
}
