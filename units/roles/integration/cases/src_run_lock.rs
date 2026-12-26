#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;

    fn lock(dir: &tempfile::TempDir) -> RunLock {
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        RunLock::new(&env, "host-a=demo=12").unwrap()
    }

    /// Whether this process runs `test` alone. If not, a child has now done so.
    ///
    /// What another test starts has a copy of each descriptor of this process until its
    /// exec. So where this process holds a lock, settling it would signal that test's child
    /// (hgl-ai#5173).
    fn alone(test: &str) -> bool {
        const ALONE: &str = "HGL_AI_TEST_ALONE";
        if std::env::var_os(ALONE).is_some_and(|v| v == test) {
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("run_lock::tests::{test}")])
            .env(ALONE, test)
            .output()
            .unwrap();
        // A name that matches no test passes too.
        let ran = String::from_utf8_lossy(&out.stdout).contains(" 1 passed;");
        assert!(out.status.success() && ran, "{test}: {out:?}");
        false
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_whose_holder_cannot_be_ended_is_in_use() {
        if !alone("a_lock_whose_holder_cannot_be_ended_is_in_use") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        // This process is never a member, so its other descriptor stands for a survivor.
        let held = runs.settle().await.unwrap();
        assert_eq!(runs.settle().await.err().unwrap().to_string(), "in-use");
        drop(held);
        runs.settle().await.unwrap();
    }

    #[test]
    fn a_signal_reaches_the_process_that_was_bound_or_none() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let bound = imp::bind(child.id() as i32).unwrap().unwrap();
        // It is ignored by default.
        assert!(bound.signal(libc::SIGWINCH));
        child.kill().unwrap();
        child.wait().unwrap();
        // The number is free for another one.
        assert!(!bound.signal(libc::SIGWINCH));
        #[cfg(target_os = "linux")]
        assert!(bound.gone());
    }

    /// hgl-ai#4880: the holder ends at TERM, and its child neither ends nor has the lock.
    #[tokio::test(start_paused = true)]
    async fn a_child_that_closed_the_lock_is_ended_after_its_holder() {
        if !alone("a_child_that_closed_the_lock_is_ended_after_its_holder") {
            return;
        }
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let idle = runs.settle().await.unwrap();
        let fd = idle.0.as_raw_fd();
        // `sh` may take no descriptor of two digits.
        let mut cmd = tokio::process::Command::new("bash");
        let child = format!("trap '' TERM; exec {fd}>&-; echo up; exec cat");
        cmd.args(["-c", &format!("({child}) <&0 & wait")])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        idle.give(&mut cmd).unwrap();
        let mut holder = cmd.spawn().unwrap();
        drop(cmd);
        let _open = holder.stdin.take().unwrap();
        let mut out = BufReader::new(holder.stdout.take().unwrap());
        let mut text = String::new();
        out.read_line(&mut text).await.unwrap();
        assert_eq!(text, "up\n");
        runs.settle().await.unwrap();
        // The pipe ends with the last process that has it.
        out.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "up\n");
    }
}
