//! Use only in single-test executables. A child inherits every open lock
//! in its process, including locks held by other test threads.

/// Holds inherited descriptors until the parent kills and reaps the child.
pub(super) struct Forked(libc::pid_t);

impl Forked {
    pub(super) fn spawn() -> Self {
        // SAFETY: the child calls only the async-signal-safe pause(2) until killed.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork");
        if pid == 0 {
            loop {
                // SAFETY: no arguments; waits for the parent's SIGKILL.
                unsafe { libc::pause() };
            }
        }
        Forked(pid)
    }

    pub(super) fn finish(self) {
        let mut st = 0;
        // SAFETY: the child forked above, killed and reaped here.
        unsafe {
            assert_eq!(libc::kill(self.0, libc::SIGKILL), 0);
            assert_eq!(libc::waitpid(self.0, &mut st, 0), self.0);
        }
        assert!(libc::WIFSIGNALED(st));
    }
}
