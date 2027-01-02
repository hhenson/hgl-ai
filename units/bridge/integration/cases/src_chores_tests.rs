/// A stopped process cannot answer. Expiry must collect its status
/// before returning to the caller that owns the reservation.
#[tokio::test(start_paused = true)]
async fn a_request_deadline_kills_and_reaps_the_group_leader() {
    use kit::Clock;
    use std::os::unix::process::ExitStatusExt;

    let child = session("sh".into())
        .args(["-c", "kill -STOP $$"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut child = Some(child);
    let clock = kit::ScriptedClock::at_epoch();
    let until = clock.now() + tuning::beat();
    {
        let request = bounded_request(
            &clock,
            until,
            "follow",
            &mut child,
            async |child| {
                child.as_mut().unwrap().wait().await?;
                Ok(Value::Null)
            },
            async |slot| {
                Sessions::default()
                    .terminate("follow", slot, &kit::clock::UtcClock, tuning::beat())
                    .await
            },
        );
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        clock.set(until);
        assert!(request.await.is_err());
    }
    let mut child = child.unwrap();
    assert!(child.id().is_none());
    assert_eq!(
        child.try_wait().unwrap().unwrap().signal(),
        Some(libc::SIGKILL)
    );
}

/// Model roles starting Git in a second group. The descendant itself
/// holds the claim and signals readiness only once the lock is held.
#[tokio::test]
async fn a_follow_deadline_releases_the_nested_groups_claim() {
    use kit::standby::FileLock as PathLock;
    use std::os::unix::process::CommandExt;
    const MODE: &str = "BRIDGE_TEST_FOLLOW_GROUP";
    let exe = std::env::current_exe().unwrap();
    let case = "a_follow_deadline_releases_the_nested_groups_claim";
    match std::env::var(MODE).as_deref() {
        Ok("leader") => {
            let status = std::process::Command::new(exe)
                .arg(case)
                .env(MODE, "nested")
                .process_group(0)
                .status()
                .unwrap();
            panic!("nested group ended early {status}");
        }
        Ok("nested") => {
            let _claim = PathLock::try_lock(std::path::Path::new("claim"))
                .unwrap()
                .unwrap();
            let _ready = std::os::unix::net::UnixStream::connect("ready").unwrap();
            // SAFETY: stop only this test subprocess until cleanup kills it.
            unsafe {
                libc::raise(libc::SIGSTOP);
            }
        }
        _ => {
            for exited in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let ready = tokio::net::UnixListener::bind(dir.path().join("ready")).unwrap();
                // An exited leader can leave a descendant holding the pipe.
                let mut command = if exited {
                    let mut shell = session("sh".into());
                    shell
                        .args(["-c", r#""$@" &"#, "sh"])
                        .arg(&exe)
                        .env(MODE, "nested");
                    shell
                } else {
                    let mut leader = session(exe.clone());
                    leader.env(MODE, "leader");
                    leader
                };
                let mut child = command
                    .arg(case)
                    .current_dir(dir.path())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                if exited {
                    drop(ready.accept().await.unwrap());
                    let pid = child.id().unwrap();
                    // SAFETY: waitid writes the status of our own child and
                    // WNOWAIT leaves its PID reserved for cleanup.
                    let result = unsafe {
                        let mut info: libc::siginfo_t = std::mem::zeroed();
                        libc::waitid(
                            libc::P_PID,
                            pid as libc::id_t,
                            &mut info,
                            libc::WEXITED | libc::WNOWAIT,
                        )
                    };
                    assert_eq!(result, 0);
                } else {
                    tokio::select! {
                        connected=ready.accept()=>drop(connected.unwrap()),
                        status=child.wait()=>panic!("leader ended early {status:?}"),
                    }
                }
                let claim = dir.path().join("claim");
                assert!(!PathLock::is_free(&claim).unwrap());
                let (mut successor, _) = service::tests::maintenance().await;
                successor.opts.data_dir = dir.path().into();
                let task = json!({"repo":"demo","issue":40});
                let tree = seat::task_tree(&task, &successor.opts.host).unwrap();
                let admission = successor.trees().await.admission(&seat::author(&task), &[]);
                let lock = Arc::new(lock::alone(dir.path(), &tree).unwrap().unwrap());
                let sessions = Sessions::default();
                let active = sessions.register().unwrap();
                let (first, expired) = tokio::sync::oneshot::channel();
                let mut slot = Some(child);
                let clock = kit::ScriptedClock::at_epoch();
                let stop =
                    sessions.terminate("follow", &mut slot, &clock, chrono::Duration::zero());
                let retry = async {
                    assert!(!PathLock::is_free(&claim).unwrap());
                    assert!(admission.hold(&successor.bus).await.is_none());
                    let leader = sessions.leaders.lock().unwrap()["follow"].clone();
                    sessions
                        .retry("follow", &kit::clock::UtcClock, tuning::beat())
                        .await
                        .unwrap();
                    let mut held = leader.lock().await;
                    assert!(held.verified);
                    assert!(held.child.id().is_none());
                    assert!(held.child.try_wait().unwrap().is_some());
                };
                keep_reserved((lock, active), first, stop, retry).await;
                assert!(expired.await.unwrap().is_err());
                assert!(admission.hold(&successor.bus).await.unwrap().tree.is_some());
                assert!(PathLock::is_free(&claim).unwrap());
            }
        }
    }
}
