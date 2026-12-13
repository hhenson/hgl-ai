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
        let tree = procs::macos::StepTree::new(launch.nonce().unwrap())?;
        let mut cmd = run.command("/usr/bin/env")?;
        // Orphan the worker and clear its environment. Either an error or
        // closing stdin releases both readers, even if membership is broken.
        cmd.current_dir(&work).args([
            "-i",
            "/bin/sh",
            "-c",
            r#"
            exec 3<&0
            ( /usr/bin/env -i /bin/sh -c 'trap "" TERM; echo $$; read line; exit 0' <&3 & )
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
        child.track_step(launch.tree.take().unwrap());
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
        self.tree.verify(self.child.id(), self.worker)
    }
}

pub fn probe(port: u16) -> io::Result<()> {
    let a = Probe::start(port, 1 << 30)?;
    let b = Probe::start(port, 1 << 30)?;
    a.verify()?;
    b.verify()?;
    for mut p in [a, b] {
        drop(p.child.take_stdin());
        if p.child.wait()?.status != 0 {
            return Err(io::Error::other("profile probe failed"));
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use super::*;

    fn pair() -> (Probe, Probe) {
        let a = Probe::start(3128, 1 << 30).unwrap();
        let b = Probe::start(3128, 1).unwrap();
        a.verify().unwrap();
        b.verify().unwrap();
        (a, b)
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn limit_kills_only_the_over_budget_tree() {
        probe(3128).unwrap();
        let (mut peer, large) = pair();
        let outcome = large.child.wait().unwrap();
        assert!(outcome.memory_limit && outcome.peak_bytes.unwrap() > 1);
        assert_eq!(outcome.oom_kills, 2);
        assert!(procs::get(large.worker).is_none_or(|p| p.zombie));
        peer.verify().unwrap();
        drop(peer.child.take_stdin());
        assert_eq!(peer.child.wait().unwrap().status, 0);
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn sibling_failure_stops_and_drains_the_other_tree() {
        let (busy, failed) = pair();
        assert!(failed.child.wait().unwrap().memory_limit);
        busy.child.stopper().stop();
        let outcome = busy.child.wait().unwrap();
        assert!(outcome.stopped && !outcome.memory_limit);
        assert!(procs::get(busy.worker).is_none_or(|p| p.zombie));
    }

    // The leader exits successfully while its orphan is still holding the
    // read end. WNOWAIT lets the watchdog reap it after the final sweep.
    fn orphan(cap: u64) -> Probe {
        let probe = Probe::spawn(3128, cap, "exit").unwrap();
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
        assert!(procs::get(probe.worker).is_some_and(|p| !p.zombie));
        probe
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn cleanup_observes_stop_deadline_and_worker_rss() {
        let p = orphan(1 << 30);
        p.child.stopper().stop();
        let out = p.child.wait().unwrap();
        assert_eq!(out.command_status, 0);
        assert!(out.stopped);
        assert!(procs::get(p.worker).is_none_or(|p| p.zombie));
        let timed = orphan(1 << 30);
        assert!(timed.child.wait_with_deadline(|_| true).unwrap().time_limit);
        let large = orphan(1);
        let out = large.child.wait().unwrap();
        assert!(out.memory_limit && out.peak_bytes.unwrap() > 1);
    }

    #[test]
    #[ignore = "needs the unconfined macOS builder account"]
    fn takeover_recovers_the_profile_after_its_leader_exited() {
        let mut p = orphan(1 << 30);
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
        assert_eq!(takeover.proven, 1);
        assert!(procs::get(p.worker).is_none_or(|p| p.zombie));
        assert!(launcher.records().unwrap().dead().unwrap().is_empty());
        assert_eq!(p.child.wait().unwrap().status, 0);
    }
}
