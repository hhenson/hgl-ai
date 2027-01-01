#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    /// Passes at the one step that the adaptor never ends, and says which that was. No
    /// clock is read.
    struct Driven {
        closes: bool,
        step: &'static str,
    }

    impl Deadline for Driven {
        fn readable(&mut self, _: RawFd) -> io::Result<bool> {
            self.step = "output";
            // Where the adaptor closes its output, the read itself waits for that.
            Ok(self.closes)
        }
        fn passed(&mut self) -> bool {
            self.step = "exit";
            true
        }
        fn late(&self) -> anyhow::Error {
            anyhow::anyhow!("ended at its {}", self.step)
        }
    }

    #[test]
    fn a_sign_in_whose_adaptor_stays_is_ended() {
        let example: Value = serde_json::from_str(include_str!(
            "../../../../contracts/seat/cmd.seat.login.v1.examples/ok/device.json"
        ))
        .unwrap();
        let said = format!(
            "echo '{}'; echo '{}'",
            example["lines"][0], example["result"]
        );
        for (closes, close, ended) in [
            (false, "", "ended at its output"),
            (true, "exec >&-; ", "ended at its exit"),
        ] {
            let dir = OwnedDir::new("login-stays").unwrap();
            // It holds both ends of the pipe that it reads, so that read never ends.
            let script = format!(
                "echo $$ > \"$1/pid\"; mkfifo \"$1/never\"; exec 3<>\"$1/never\"; \
                 {said}; {close}read -r _ <&3"
            );
            let path = dir.path().to_str().unwrap();
            let cmd = Cmd::new("/bin/sh").args(["-c", &script, "sh", path]);
            let step = || Driven { closes, step: "" };
            let error = interact(cmd, "claude-b", false, step).unwrap_err();
            assert_eq!(error.to_string(), ended);
            // It is gone and reaped: this process has no such child any more.
            let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
            let pid = pid.trim().parse().unwrap();
            // SAFETY: a null status is allowed, and WNOHANG does not wait.
            let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
            let why = io::Error::last_os_error().raw_os_error();
            assert_eq!((waited, why), (-1, Some(libc::ECHILD)), "{ended}");
        }
    }
}
