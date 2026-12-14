//! Startup canary and builder-account regressions. Use the deployed profile,
//! the same marker grant as Local, and the watchdog's membership checks.
use super::*;
use hgl_ai_cap::{CapChild, procs};
use std::io::BufRead;

struct Probe {
    child: CapChild,
    worker: u32,
    tree: procs::macos::StepTree,
    _launch: Launch,
    _profile: hgl_ai_seatbelt::Launch,
    _dir: tempfile::TempDir,
}

impl Probe {
    fn start(port: u16, cap: u64) -> io::Result<Self> {
        Self::spawn(port, cap, "wait")
    }

    fn spawn(port: u16, cap: u64, action: &str) -> io::Result<Self> {
        #[cfg(all(test, feature = "integration-tests"))]
        tests::environment();
        let home = hgl_ai_seatbelt::service_home()?;
        let dir = tempfile::tempdir_in(&home)?;
        let root = dir.path();
        let work = root.join("work");
        std::fs::create_dir(&work)?;
        let roots = hgl_ai_seatbelt::StepRoots {
            cache: root.join("cache"),
            fetch: root.join("fetch"),
            rustup_home: hgl_ai_seatbelt::fetch_env::rustup_home(&home),
        };
        let mut run = hgl_ai_seatbelt::Launch::builder_step_in(
            &work,
            &work,
            &home,
            &root.join("log"),
            &roots,
            port,
            false,
        )?;
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[&work])?;
        launch.track_profile(&mut run)?;
        let tree = launch.tree.take().unwrap();
        let mut cmd = run.command("/usr/bin/env")?;
        // Orphan the worker and clear its environment. Either an error or
        // closing stdin releases both readers, even if membership is broken.
        cmd.current_dir(&work).args([
            "-i",
            "/bin/sh",
            "-c",
            r#"
            trap "" WINCH || exit 1
            exec 3<&0
            ( /usr/bin/env -i /bin/sh -c 'trap "" TERM WINCH || exit 1; echo $$; read line; exit 0' <&3 & )
            echo ready
            exec 1>&-
            if [ "$1" = wait ]; then read line; fi
            exit 0
        "#,
            "probe",
            action,
        ]);
        let spec = CapSpec::new(cap)
            .with_address_limit(false)
            .with_kill_after(Duration::ZERO);
        let mut child = CapCommand::new(spec, &cmd)
            .method(Method::Rlimit)
            .container_session()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        // In the takeover fixture only the successor owns the sweep. It
        // removes the files before the test parent reaps the exited leader.
        if action != "takeover" {
            child.track_step(tree.clone());
        }
        let mut output = io::BufReader::new(child.take_stdout().unwrap());
        let mut lines = [String::new(), String::new()];
        for line in &mut lines {
            output.read_line(line)?;
        }
        lines.sort();
        let worker = lines[0].trim().parse().map_err(io::Error::other)?;
        if lines[1].trim() != "ready" {
            return Err(io::Error::other("step worker did not start"));
        }
        #[cfg(all(test, feature = "integration-tests"))]
        eprintln!(
            "probe action={action} cap={cap} method={:?}\n{}",
            child.method(),
            tree.diagnostics(child.id(), worker)
        );
        Ok(Self {
            child,
            worker,
            tree,
            _launch: launch,
            _profile: run,
            _dir: dir,
        })
    }

    fn verify(&self) -> io::Result<()> {
        let result = self.tree.verify(self.child.id(), self.worker);
        #[cfg(all(test, feature = "integration-tests"))]
        eprintln!(
            "verify exact pair, RSS and audit-token SIGWINCH leader={} worker={} result={result:?}",
            self.child.id(),
            self.worker
        );
        result
    }
}

pub fn probe(port: u16) -> io::Result<()> {
    let a = Probe::start(port, 1 << 30)?;
    let b = Probe::start(port, 1 << 30)?;
    a.verify()?;
    b.verify()?;
    for mut p in [a, b] {
        drop(p.child.take_stdin());
        let result = p.child.wait();
        #[cfg(all(test, feature = "integration-tests"))]
        eprintln!("startup wait={result:?} worker={:?}", procs::get(p.worker));
        let outcome = result?;
        if outcome.status != 0 {
            return Err(io::Error::other(format!(
                "profile probe failed: {outcome:?}"
            )));
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use super::*;

    pub(super) fn environment() {
        // Print only values the probe depends on, before setup or assertions.
        // SAFETY: these process identity queries have no preconditions.
        let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
        eprintln!(
            "probe uid={uid} euid={euid} confined={:?} cwd={:?} HOME={:?} TMPDIR={:?} parent={:?}",
            hgl_ai_seatbelt::probe::is_confined(),
            std::env::current_dir(),
            std::env::var_os("HOME"),
            std::env::var_os("TMPDIR"),
            procs::get(std::os::unix::process::parent_id())
        );
    }

    fn pair() -> (Probe, Probe) {
        let a = Probe::start(3128, 1 << 30).unwrap();
        let b = Probe::start(3128, 1).unwrap();
        a.verify().unwrap();
        b.verify().unwrap();
        (a, b)
    }

    fn wait(p: Probe) -> hgl_ai_cap::CapOutcome {
        let result = p.child.wait();
        eprintln!("wait={result:?} worker={:?}", procs::get(p.worker));
        let outcome = result.unwrap();
        assert!(procs::get(p.worker).is_none_or(|p| p.zombie));
        outcome
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn limit_kills_only_the_over_budget_tree() {
        probe(3128).unwrap();
        let (mut peer, large) = pair();
        let outcome = wait(large);
        assert!(outcome.memory_limit && outcome.peak_bytes.unwrap() > 1);
        assert_eq!(outcome.oom_kills, 2);
        peer.verify().unwrap();
        drop(peer.child.take_stdin());
        assert_eq!(wait(peer).status, 0);
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn sibling_failure_stops_and_drains_the_other_tree() {
        let (busy, failed) = pair();
        assert!(wait(failed).memory_limit);
        busy.child.stopper().stop();
        let outcome = wait(busy);
        assert!(outcome.stopped && !outcome.memory_limit);
    }

    // The leader exits successfully while its orphan is still holding the
    // read end. WNOWAIT lets the watchdog reap it after the final sweep.
    fn orphan(cap: u64, action: &str) -> Probe {
        let probe = Probe::spawn(3128, cap, action).unwrap();
        // SAFETY: valid output buffer for waitid on our unreaped child.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            assert_eq!(
                libc::waitid(
                    libc::P_PID,
                    probe.child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT
                ),
                0
            );
        }
        eprintln!(
            "after exit: {}",
            probe.tree.diagnostics(probe.child.id(), probe.worker)
        );
        assert!(procs::get(probe.worker).is_some_and(|p| !p.zombie));
        probe
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn cleanup_observes_stop_deadline_and_worker_rss() {
        let p = orphan(1 << 30, "exit");
        p.child.stopper().stop();
        let out = wait(p);
        assert_eq!(out.command_status, 0);
        assert!(out.stopped);
        let timed = orphan(1 << 30, "exit");
        let result = timed.child.wait_with_deadline(|_| true);
        eprintln!("deadline={result:?} worker={:?}", procs::get(timed.worker));
        assert!(result.unwrap().time_limit);
        assert!(procs::get(timed.worker).is_none_or(|p| p.zombie));
        let large = orphan(1, "exit");
        let out = wait(large);
        assert!(out.memory_limit && out.peak_bytes.unwrap() > 1);
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn takeover_recovers_the_profile_after_its_leader_exited() {
        let mut p = orphan(1 << 30, "takeover");
        let launcher = Launcher::recorded(p._dir.path().join("records"), Method::Rlimit);
        let (mut held, _) = p._launch.recorded.take().unwrap();
        held.set_container(Container::Profile {
            sid: p.child.id(),
            leader: 0,
            cap_bytes: 1 << 30,
        })
        .unwrap();
        drop(held);
        let takeover = launcher.take_over().unwrap();
        eprintln!("takeover={takeover:?} worker={:?}", procs::get(p.worker));
        assert_eq!(takeover.proven, 1);
        assert_eq!(takeover.killed, 1);
        assert!(procs::get(p.worker).is_none_or(|p| p.zombie));
        assert!(launcher.records().unwrap().dead().unwrap().is_empty());
        assert_eq!(p.child.wait().unwrap().status, 0);
    }
}
