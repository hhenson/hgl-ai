//! Process integration with the bridge's real turn lock.

use std::time::Duration;

use hgl_ai_cap::Method;
use tokio::sync::watch;

use crate::lock::{FileLock, Purpose, TurnLock as Acquisition};
use crate::proc::{CmdSpec, Ended, Run, Stop, TurnLock, alive, run, testing::*};

async fn start(root: &std::path::Path) -> FileLock {
    match FileLock::turn(root, &root.join("w1/demo-1"), Purpose::Start)
        .await
        .unwrap()
    {
        Acquisition::Taken(lock) => lock,
        Acquisition::Busy(why) => panic!("unexpected contention: {why}"),
    }
}

#[tokio::test]
async fn the_published_slot_does_not_hold_a_finished_turn_lock() {
    let d = tempfile::tempdir().unwrap();
    let lock = start(d.path()).await;
    let slot = crate::proc::TreeSlot::default();
    let run = run(
        &sh("cat", d.path()),
        limits(10_000, Method::Rlimit),
        no_stop(),
        Some(&lock),
        &marker("published-lock"),
        Some(&slot),
        |_| {},
        None,
        None,
    )
    .await;
    assert!(run.ended.success());
    drop(lock);
    let next = start(d.path()).await;
    let published = slot.lock().unwrap();
    let file = published.as_ref().unwrap().lock.as_ref().unwrap();
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata().unwrap();
    assert_eq!(next.id(), Some((meta.dev(), meta.ino())));
}

#[cfg(target_os = "macos")]
#[test]
fn an_extended_acl_on_either_lock_directory_is_refused() {
    for name in ["clones", "clones/.locks"] {
        let d = tempfile::tempdir().unwrap();
        hgl_ai_config::work_locks::ensure(d.path()).unwrap();
        let dir = d.path().join(name);
        let status = std::process::Command::new("chmod")
            .args(["+a", "everyone allow readattr"])
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        let error = hgl_ai_config::work_locks::ensure(d.path()).unwrap_err();
        assert!(error.to_string().contains("has an extended ACL"), "{error}");
    }
}

/// Run the listing in the child so the parent inspector cannot be mistaken
/// for a fork of the bridge between fork and exec.
#[tokio::test]
async fn listing_child() {
    use std::io::Read as _;
    let Some(root) = std::env::var_os("HGL_TEST_LISTING_ROOT") else {
        return;
    };
    let parent: i32 = std::env::var("HGL_TEST_INSPECTOR")
        .unwrap()
        .parse()
        .unwrap();
    let lock = start(root.as_ref()).await;
    let tree = crate::proc::TreeId {
        lock: lock.listing_file(),
        lock_path: Some(lock.path().to_owned()),
        ..Default::default()
    };
    for (event, expected) in [("locked", !cfg!(target_os = "linux")), ("listed", false)] {
        eprintln!("{event}");
        std::io::stdin().read_exact(&mut [0]).unwrap();
        assert_eq!(crate::proc::members(&tree).contains(&parent), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn a_waiting_inspector_is_not_a_holder_at_turn_end() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("w1/demo-1");
    let path = FileLock::try_turn(d.path(), &dir)
        .unwrap()
        .unwrap()
        .path()
        .to_owned();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "launch_tests::listing_child", "--nocapture"])
        .env("HGL_TEST_LISTING_ROOT", d.path())
        .env("HGL_TEST_INSPECTOR", std::process::id().to_string())
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut events = BufReader::new(child.stderr.take().unwrap()).lines();
    let input = child.stdin.as_mut().unwrap();
    assert_eq!(events.next().unwrap().unwrap(), "locked");
    // Hold the inspector between open and flock. Linux must exclude it even
    // here. On Darwin lsof sees this plain open, but O_EXLOCK opens atomically.
    let inspector = std::fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    input.write_all(b"1").unwrap();
    assert_eq!(events.next().unwrap().unwrap(), "listed");
    drop(inspector);
    let mut inspection = std::pin::pin!(FileLock::turn(d.path(), &dir, Purpose::Inspect));
    assert!(futures::poll!(&mut inspection).is_pending());
    input.write_all(b"2").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(matches!(inspection.await.unwrap(), Acquisition::Taken(_)));
}

/// A child keeps the old descriptor open while the name is reused. A second
/// child holds only the file named by a legacy link.
#[tokio::test]
async fn replacing_the_checkout_does_not_replace_its_lock_or_its_holder() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("w1/demo-1");
    std::fs::create_dir_all(&dir).unwrap();
    let child = |file: std::fs::File| {
        Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(file)
            .spawn()
            .unwrap()
    };
    let outside = d.path().join("outside");
    let mut unrelated = child(std::fs::File::create(&outside).unwrap());
    let lock = start(d.path()).await;
    let id = lock.id();
    let mut stray = child(lock.share().unwrap());
    #[cfg(target_os = "linux")]
    let missing_proof = {
        let proof =
            crate::proc::child_flock_proof(&lock.listing_file().unwrap(), stray.id() as i32, 1);
        // Keep the exercised branch visible in successful gate logs.
        writeln!(std::io::stderr(), "turn lock child proof = {proof:?}").unwrap();
        proof == crate::proc::ChildProof::MissingPin
    };
    #[cfg(not(target_os = "linux"))]
    let missing_proof = {
        writeln!(std::io::stderr(), "turn lock child proof = lsof").unwrap();
        false
    };
    if missing_proof {
        let tree = crate::proc::TreeId {
            lock: lock.listing_file(),
            lock_path: Some(lock.path().to_owned()),
            ..Default::default()
        };
        assert!(!crate::proc::reap(&tree, Duration::ZERO, Duration::ZERO).await);
        assert!(stray.try_wait().unwrap().is_none());
    }
    drop(lock);
    std::fs::remove_dir(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(outside, dir.join("turn.lock")).unwrap();
    assert!(matches!(
        FileLock::turn(d.path(), &dir, Purpose::Start)
            .await
            .unwrap(),
        Acquisition::Busy(_)
    ));
    // A cleanup owed for a case variant has no claim on this stray, even
    // after its directory has gone. The exact name can still reap it.
    let reap = Purpose::Reap(Duration::from_secs(1));
    let alias = d.path().join("w1/Demo-1");
    std::fs::create_dir_all(&alias).unwrap();
    assert!(matches!(
        FileLock::turn(d.path(), &alias, reap).await.unwrap(),
        Acquisition::Busy(_)
    ));
    assert!(stray.try_wait().unwrap().is_none());
    let result = FileLock::turn(d.path(), &dir, reap).await.unwrap();
    let stray_status = stray.wait().unwrap();
    assert!(unrelated.wait().unwrap().success());
    match result {
        Acquisition::Taken(held) => {
            assert!(!missing_proof);
            assert_eq!(held.id(), id);
            assert!(!stray_status.success());
        }
        Acquisition::Busy(why) if missing_proof => {
            assert!(why.contains("holder not found"), "{why}");
            assert!(stray_status.success(), "cat exited on EOF without a signal");
        }
        Acquisition::Busy(why) => panic!("stray still holds the lock: {why}"),
    }
}

#[tokio::test]
async fn time_limit_and_leftovers_die_before_run_returns() {
    for m in methods() {
        let d = tempfile::tempdir().unwrap();
        let lock = start(d.path()).await;

        // 1. Time limit: a stuck command ends as `TimedOut` within the existing bounds.
        //    Does not require the child to finish spawning helpers before the 400 ms cap
        //    fires (a loaded builder can start a systemd scope slower than 400 ms;
        //    hgl-ai#928).
        let t = std::time::Instant::now();
        let r = run(
            &sh("trap '' TERM; exec sleep 60", d.path()),
            limits(400, m),
            no_stop(),
            Some(&lock),
            &marker(&format!("t3-timeout-{m:?}")),
            None,
            |_| {},
            None,
            None,
        )
        .await;
        assert_eq!(r.ended, Ended::TimedOut, "{m:?}");
        assert!(r.reaped, "{m:?}");
        assert!(t.elapsed() < Duration::from_secs(8), "{m:?}");

        // 2. Leftovers: a helper in its own session, one that ignores TERM, and the
        //    command itself all record their PIDs and signal `ready` before the run is
        //    stopped, so termination never races startup or `trap '' TERM` setup.
        let f = d.path().join("pids");
        let script = "\
set -e
mkfifo r1 r2
if command -v setsid >/dev/null 2>&1; then
  setsid sh -c 'echo $$ > p1; echo ok > r1; exec sleep 60' </dev/null >/dev/null 2>&1 &
else
  sh -c 'echo $$ > p1; echo ok > r1; exec sleep 60' </dev/null >/dev/null 2>&1 &
fi
sh -c 'trap \"\" TERM; echo $$ > p2; echo ok > r2; exec sleep 60' </dev/null >/dev/null 2>&1 &
read _ < r1
read _ < r2
cat p1 p2 > pids
echo $$ >> pids
echo ready
exec sleep 60
";
        let (tx, rx) = watch::channel(Stop::None);
        let mut stopped_at = None;
        let mut ready_pids = Vec::new();
        let r = run(
            &sh(script, d.path()),
            limits(60_000, m),
            rx,
            Some(&lock),
            &marker(&format!("t3-reap-{m:?}")),
            None,
            |line| {
                if line == "ready" {
                    ready_pids = pids(&f);
                    let distinct: std::collections::BTreeSet<i32> =
                        ready_pids.iter().copied().collect();
                    assert_eq!(
                        (ready_pids.len(), distinct.len()),
                        (3, 3),
                        "{m:?}: expected 3 distinct ready pids, got {ready_pids:?}"
                    );
                    for &p in &ready_pids {
                        assert!(alive(p), "{m:?}: {p} was not alive at ready");
                    }
                    stopped_at = Some(std::time::Instant::now());
                    let _ = tx.send(Stop::Now);
                }
            },
            None,
            None,
        )
        .await;
        let stopped_at = stopped_at.unwrap_or_else(|| {
            panic!(
                "{m:?}: command never reported ready (ended: {:?}, stderr: {})",
                r.ended, r.stderr_tail
            )
        });
        assert_eq!(r.ended, Ended::Stopped, "{m:?}");
        assert!(r.reaped, "{m:?}");
        assert!(stopped_at.elapsed() < Duration::from_secs(8), "{m:?}");
        let ps = pids(&f);
        assert_eq!(ps, ready_pids, "{m:?}");
        for p in ps {
            assert!(!alive(p), "{m:?}: {p} outlived the turn");
        }
    }
}

#[tokio::test]
async fn the_agent_holds_the_turn_lock_while_reading_from_a_pipe() {
    let d = tempfile::tempdir().unwrap();
    let lock = start(d.path()).await;
    let (tx, rx) = watch::channel(Stop::None);
    let p = d.path().to_path_buf();
    let h = tokio::spawn(async move {
        let r = run(
            &sh("cat; sleep 30", &p),
            limits(60_000, Method::Rlimit),
            rx,
            Some(&lock),
            &marker("t5"),
            None,
            |_| {},
            None,
            None,
        )
        .await;
        drop(lock);
        r
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        FileLock::try_turn(d.path(), &d.path().join("w1/demo-1"))
            .unwrap()
            .is_none()
    );
    tx.send(Stop::Now).unwrap();
    assert_eq!(h.await.unwrap().ended, Ended::Stopped);
    let _again = start(d.path()).await;
}

async fn run_plain(spec: &CmdSpec, lock: Option<&FileLock>) -> Run {
    run(
        spec,
        limits(10_000, Method::Rlimit),
        no_stop(),
        lock.map(|held| held as &dyn TurnLock),
        &marker("t8"),
        None,
        |_| {},
        None,
        None,
    )
    .await
}

#[tokio::test]
async fn the_input_arrives_on_stdin_through_the_turn_lock_or_a_pipe() {
    let d = tempfile::tempdir().unwrap();
    let input: Vec<u8> = (0..300_000u32)
        .flat_map(|i| format!("{i} \"é\"\n").into_bytes())
        .collect();
    let lock = start(d.path()).await;
    for (lock, out) in [(Some(&lock), "via-lock"), (None, "via-pipe")] {
        let mut spec = sh(&format!("test -p /dev/fd/0 && cat > {out}"), d.path());
        spec.input = input.clone();
        let r = run_plain(&spec, lock).await;
        assert!(r.ended.success(), "{:?}", r.ended);
        assert!(std::fs::read(d.path().join(out)).unwrap() == input, "{out}");
    }
    assert!(
        std::fs::read(lock.path()).unwrap() == input,
        "the lock holds the input"
    );
}
