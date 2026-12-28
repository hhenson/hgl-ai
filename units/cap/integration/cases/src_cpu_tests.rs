/// The cases behind the integration feature: the release build's integration step.
#[cfg(all(feature = "integration", target_os = "linux"))]
mod integration {
    use super::*;
    use crate::{CapCommand, CapSpec, Method};
    use std::io::{BufRead as _, BufReader, Write as _};

    /// The kernel's own figure for a common slice follows the file while a run in it lasts. The
    /// slice is one of this test alone, so no other run's share changes.
    #[test]
    fn the_kernel_has_the_weight_and_its_change_while_a_run_is_active() {
        if Method::detect() != Method::Scope {
            eprintln!("skipped: systemd-run --user --scope is not available here");
            return;
        }
        crate::set_scope_reporter(crate::support::binary()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let set = |value: &str| {
            let text = format!("[cap]\nauthor_cpu_weight = {value}\n");
            std::fs::write(&file, text).unwrap();
        };
        let id = std::process::id();
        let common = format!("app-hgl_ai_author_test_{id}.slice");
        set("40");
        let mut author = AuthorSlice::start_in(&common, Some(file.clone()));
        let spec = CapSpec {
            mem_bytes: 512 << 20,
            time: None,
            kill_after: Duration::from_secs(10),
            address_limit: true,
        };
        let own = crate::make_cap_slice(&format!("{id}_0_0"), &spec, Some(&common)).unwrap();
        let mut command = CapCommand::new(spec, &Command::new("cat"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        command.cap_slice = Some((own.clone(), Duration::from_secs(1)));
        let mut child = command.spawn().unwrap();
        // The answer shows that the command runs in its scope.
        let mut input = child.take_stdin().unwrap();
        input.write_all(b"ready\n").unwrap();
        let mut line = String::new();
        let mut output = BufReader::new(child.take_stdout().unwrap());
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");

        let group = crate::slice_group(&own).unwrap().unwrap();
        let weight = || {
            // The user manager applies a change after its answer, but before the next one.
            crate::slice_group(&own).unwrap();
            author_weight(&common, &group)
        };
        assert_eq!(weight(), Some(40));
        let mut looks = 0;
        let mut look = |author: &mut AuthorSlice| {
            looks += 1;
            author.recheck(RECHECK * looks, Some(&group));
            let helper = author.helper.take();
            helper.map(|mut helper| helper.wait().unwrap().success())
        };
        set("60");
        assert_eq!(look(&mut author), Some(true));
        assert_eq!(weight(), Some(60));
        // Another cap gave the slice something else.
        assert!(give(&common, 30).status().unwrap().success());
        assert_eq!(weight(), Some(30));
        set("0");
        assert_eq!(look(&mut author), None);
        assert_eq!(weight(), Some(30));
        set("60");
        assert_eq!(look(&mut author), Some(true));
        assert_eq!(weight(), Some(60));
        assert_eq!(look(&mut author), None);

        drop(input);
        assert_eq!(child.wait().unwrap().status, 0);
        crate::remove_slice(&common);
    }

    /// A user manager that does not answer holds up nothing: the look returns while its
    /// helper still runs, and the next look ends that one.
    #[test]
    fn a_look_does_not_wait_for_its_helper() {
        let mut author = AuthorSlice::new("app-x.slice", None);
        // Only a signal ends it: its input stays open.
        let mut stalled = Command::new("cat");
        author.ask(stalled.stdin(Stdio::piped()));
        let first = author.helper.as_mut().unwrap();
        let input = first.stdin.take();
        assert!(first.try_wait().unwrap().is_none());
        let pid = first.id();
        author.ask(&mut Command::new("true"));
        let second = author.helper.as_mut().unwrap();
        assert_ne!(second.id(), pid);
        assert!(second.wait().unwrap().success());
        let mut status = 0;
        // SAFETY: the first helper is an unreaped child of this process.
        let ended = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        assert_eq!(ended, pid as libc::pid_t);
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL);
        drop(input);
    }
}
