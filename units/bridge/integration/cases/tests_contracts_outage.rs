/// A turn that runs through an outage of the refresh goes on, and ends once.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_running_turn_survives_an_outage() {
    let mut h = H::new(json!([])).await;
    let release = h.opts.data_dir.join("release");
    let status = std::process::Command::new("mkfifo").arg(&release).status();
    assert!(status.unwrap().success());
    let program = h.opts.data_dir.join("waits");
    let text = format!(
        "#!/usr/bin/env bash\nread -r _ < '{}'\nexec '{}' \"$@\"\n",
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
    hub.stays(&h, 40).await;
    h.again(&hub);
    h.check_loop(&mut running).await;
    // Opening the pipe waits for the turn, so another thread does it.
    tokio::task::spawn_blocking(move || std::fs::write(release, "go\n").unwrap())
        .await
        .unwrap();
    h.ack(&place).await;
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
