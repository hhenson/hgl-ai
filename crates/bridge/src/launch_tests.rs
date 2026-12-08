//! Process integration with the bridge's real turn lock.

use std::time::Duration;

use hgl_ai_cap::Method;
use tokio::sync::watch;

use crate::lock::FileLock;
use crate::proc::{CmdSpec, Ended, Run, Stop, TurnLock, alive, run, testing::*};

#[tokio::test]
async fn time_limit_and_leftovers_die_before_run_returns() {
    for m in methods() {
        let d = tempfile::tempdir().unwrap();
        let lock = FileLock::turn(&d.path().join("turn.lock"))
            .unwrap()
            .unwrap();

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
    let lp = d.path().join("turn.lock");
    let lock = FileLock::turn(&lp).unwrap().unwrap();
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
    assert!(FileLock::turn(&lp).unwrap().is_none());
    tx.send(Stop::Now).unwrap();
    assert_eq!(h.await.unwrap().ended, Ended::Stopped);
    assert!(
        FileLock::turn_patiently(&lp).await.unwrap().is_some(),
        "released with the tree"
    );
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
    let lp = d.path().join("turn.lock");
    let lock = FileLock::turn(&lp).unwrap().unwrap();
    for (lock, out) in [(Some(&lock), "via-lock"), (None, "via-pipe")] {
        let mut spec = sh(&format!("test -p /dev/fd/0 && cat > {out}"), d.path());
        spec.input = input.clone();
        let r = run_plain(&spec, lock).await;
        assert!(r.ended.success(), "{:?}", r.ended);
        assert!(std::fs::read(d.path().join(out)).unwrap() == input, "{out}");
    }
    assert!(
        std::fs::read(&lp).unwrap() == input,
        "the lock holds the input"
    );
}
