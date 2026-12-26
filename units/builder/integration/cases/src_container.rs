#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;

    /// hgl-ai#3219: on macOS every failed read of the token looks like an exit.
    #[test]
    fn a_process_that_cannot_be_looked_at_has_not_exited() {
        let me = std::process::id();
        let token = Process::open(me).unwrap().start_token().unwrap();
        assert!(!shows_exit(me, token, None));
        assert!(!leader_gone(me, token));
        // Another process has the pid now.
        assert!(leader_gone(me, token.wrapping_add(1)));
    }

    #[cfg(feature = "integration")]
    #[test]
    fn a_process_that_has_exited_is_gone_before_and_after_it_is_reaped() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let sid = child.id();
        let token = crate::exec::launch::leader_token(sid).unwrap();
        assert!(!leader_gone(sid, token) && !shows_exit(sid, token, None));
        drop(child.stdin.take());
        // Its exit, without reaping it.
        // SAFETY: the child is this process's own, and `info` is a valid place to write.
        let exited = unsafe {
            let mut info = std::mem::zeroed::<libc::siginfo_t>();
            libc::waitid(
                libc::P_PID,
                sid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(exited, 0);
        assert!(shows_exit(sid, token, None));
        child.wait().unwrap();
        assert!(leader_gone(sid, token));
    }

    /// hgl-ai#3007: on a busy host one look at the processes can outlast the grace.
    #[test]
    fn a_look_longer_than_the_grace_still_kills_what_it_found() {
        use std::os::unix::process::ExitStatusExt as _;
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut signalled = Default::default();
        kill_found(&mut signalled, Duration::ZERO, || {
            vec![Process::open(child.id()).unwrap()]
        });
        assert!(signalled.contains(&child.id()));
        // Without the kill it ends by itself here, as its input closes.
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
