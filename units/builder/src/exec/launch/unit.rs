//! Local tree and checks run outside cap. Record them before opening the
//! same launch gate as cap. A lost reply has no cap report to prove exit.
use super::*;
use std::io::{Read, Seek, Write};

impl Launcher {
    pub(crate) fn settle_tree(&self) -> io::Result<()> {
        let tree = |d: &Dead| d.record.as_ref().is_none_or(|r| r.what == "tree");
        match &self.recorder {
            Some(r) => r.settle(self.host(), tree),
            None => self.observe(tree),
        }
    }

    pub(crate) fn unit_output(
        &self,
        what: &str,
        roots: &[&Path],
        command: &mut Command,
    ) -> io::Result<Output> {
        if self.recorder.is_none() {
            return command.stdin(Stdio::null()).output();
        }
        let build = crate::exec::build_stop();
        if build.stop.is_cancelled() {
            return Err(io::Error::other("build stopped"));
        }
        let mut launch = self.start(what, roots, &[])?;
        let mut stdout = tempfile::tempfile()?;
        let mut gated = gate(&launch.tag(command));
        gated
            .stdin(Stdio::piped())
            .stdout(stdout.try_clone()?)
            .stderr(Stdio::null());
        own_session(&mut gated);
        let mut child = gated.spawn()?;
        let sid = child.id();
        let pid = Arc::new(std::sync::Mutex::new(Some(sid)));
        let _signals = build_signals(&build, &pid);
        let mut permit = child.stdin.take().expect("gate pipe");
        let opened = leader_token(sid).and_then(|token| launch.open_unit(sid, token, &mut permit));
        drop(permit);
        let exit = wait_for_exit(&child);
        *pid.lock().unwrap() = None;
        if exit.is_ok() && build.stop.is_cancelled() {
            let session = container::Session {
                sid,
                leader: None,
                nonce: launch.nonce().expect("recorded unit"),
            };
            container::empty_child_session(&session, &child, GRACE);
        }
        let status = child.wait()?;
        exit?;
        opened?;
        // Tree and checks synchronously wait for their helpers. Require their
        // ordinary return AND an empty process group. A bounded sweep, a
        // signal exit or an incomplete process listing is never proof.
        launch.finish_unit(&build, status.code(), || group_gone(sid))?;
        stdout.rewind()?;
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(Output {
            status,
            stdout: bytes,
            stderr: Vec::new(),
        })
    }
}

fn group_gone(sid: u32) -> bool {
    let Ok(group) = i32::try_from(sid) else {
        return false;
    };
    // SAFETY: signal zero checks existence only. The leader has been reaped.
    group > 1
        && unsafe { libc::kill(-group, 0) } < 0
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

impl Launch {
    fn open_unit(&mut self, sid: u32, token: u64, permit: &mut impl Write) -> io::Result<()> {
        let (held, _) = self.recorded.as_mut().expect("recorded unit");
        held.set_container(Container::Session {
            sid: Some(sid),
            leader: Some(token),
        })?;
        // On any unwind or lost reply from here, Drop keeps the record.
        self.released = true;
        permit.write_all(b"go\n")
    }

    fn finish_unit(
        mut self,
        build: &crate::exec::BuildStop,
        code: Option<i32>,
        empty: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        let stopped = build.stop.is_cancelled();
        let proven = !stopped && code.is_some() && empty();
        let (held, recorder) = self.recorded.take().expect("recorded unit");
        recorder.release(held, proven);
        if stopped {
            return Err(io::Error::other("build stopped"));
        }
        if !proven {
            return Err(io::Error::other(
                "unit command may still have running children",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{BuildStop, Executor, local::Local};
    use crate::git::Git;

    #[test]
    fn an_unproven_tree_list_does_not_fence_checkout_release() {
        let dir = tempfile::tempdir().unwrap();
        let local = Local::new(dir.path().into(), Default::default(), Git::default())
            .recorded_with(Method::Rlimit)
            .unwrap();
        let launcher = local.unit_launcher().unwrap();
        let mut command = launcher.start("tree list", &[], &[]).unwrap();
        command.open_unit(u32::MAX, 1, &mut Vec::new()).unwrap();
        assert!(
            command
                .finish_unit(&BuildStop::default(), Some(0), || false)
                .is_err()
        );
        assert!(local.sweep_commands().is_err());
        local.settle(None).unwrap();
        local.settle_tree().unwrap();
    }

    #[test]
    fn an_unproven_tree_fences_the_checkout_here_and_after_takeover() {
        for stopped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let local = || {
                Local::new(dir.path().into(), Default::default(), Git::default())
                    .recorded_with(Method::Rlimit)
                    .unwrap()
            };
            let first = local();
            let launcher = first.unit_launcher().unwrap();
            let mut command = launcher.start("tree", &[Path::new("/")], &[]).unwrap();
            let nonce = command.nonce().unwrap().to_owned();
            let mut permit = Vec::new();
            command.open_unit(u32::MAX, 1, &mut permit).unwrap();
            assert_eq!(permit, b"go\n");
            let build = BuildStop::default();
            if stopped {
                build.stop.cancel();
            }
            // The sweep is over. Even a normal leader exit does not
            // suffice if the group still contains a writer.
            assert!(command.finish_unit(&build, Some(0), || false).is_err());
            assert!(first.settle_tree().is_err());
            assert!(first.settle(Some("/task")).is_err());
            drop(first);
            let next = local();
            let launcher = next.unit_launcher().unwrap();
            assert_eq!(launcher.take_over().unwrap().dead, 1);
            assert!(next.settle_tree().is_err());
            assert!(next.settle(Some("/task")).is_err());
            assert!(next.settle_outside(&[]).is_err());
            launcher.set_aside(&nonce).unwrap();
            next.settle_tree().unwrap();
            next.settle(Some("/task")).unwrap();
        }
    }

    #[test]
    fn a_lost_unit_after_the_permit_is_distinct_from_a_normal_return() {
        let dir = tempfile::tempdir().unwrap();
        let task = dir.path().join("task");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&task).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let start = || Launcher::with_cgroups(dir.path().join("records"), None);
        let first = start();
        let unit = || first.start("checks", &[&task], &[]).unwrap();
        let mut completed = unit();
        completed.open_unit(u32::MAX, 1, &mut io::sink()).unwrap();
        completed
            .finish_unit(&Default::default(), Some(1), || true)
            .unwrap();
        first.settle(Some(task.to_str().unwrap())).unwrap();
        let mut lost = unit();
        lost.open_unit(u32::MAX, 1, &mut io::sink()).unwrap();
        // Simulate process death, with no sweep or release.
        drop(lost.recorded.take());
        let next = start();
        assert_eq!(next.take_over().unwrap().dead, 1);
        assert!(next.settle(Some(task.to_str().unwrap())).is_err());
        next.settle(Some(other.to_str().unwrap())).unwrap();
    }
}
