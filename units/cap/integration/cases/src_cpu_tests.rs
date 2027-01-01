/// The cases behind the integration feature: the release build's integration step.
#[cfg(all(feature = "integration", target_os = "linux"))]
mod integration {
    use super::*;
    use crate::{CapCommand, CapSpec, Method};
    use std::io::{BufRead as _, BufReader, Write as _};

    const RECHECK: Duration = Duration::from_secs(30);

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
            let helper = author.helper.as_mut();
            helper.map(|(helper, _)| helper.wait().unwrap().success())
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

    /// A user manager that does not answer holds up nothing: the look returns while its helper
    /// still runs. The next look ends that one, also where it has no weight to give, so the
    /// old weight cannot come later.
    #[test]
    fn a_look_waits_for_no_helper_and_the_next_one_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let set = |value: &str| {
            let text = format!("[cap]\nauthor_cpu_weight = {value}\n");
            std::fs::write(&file, text).unwrap();
        };
        // The setting is that of the slice again, or it is refused.
        for next in ["40", "0"] {
            let mut author = AuthorSlice::new("app-x.slice", Some(file.clone()));
            set("60");
            let stalled = |_: u32| {
                // Only a signal ends it: its input stays open.
                let mut cmd = Command::new("cat");
                cmd.stdin(Stdio::piped());
                cmd
            };
            author.look(RECHECK, || Some(40), stalled);
            let (helper, _) = author.helper.as_mut().unwrap();
            let input = helper.stdin.take();
            let pid = helper.id() as libc::pid_t;
            assert!(helper.try_wait().unwrap().is_none());
            // Between two looks it may go on.
            author.look(RECHECK, || Some(40), |_| panic!("too early"));
            assert!(author.helper.is_some());
            set(next);
            author.look(RECHECK * 2, || Some(40), |_| panic!("{next}"));
            if let Some((helper, _)) = author.helper.as_mut() {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(helper.wait().unwrap().signal(), Some(libc::SIGKILL));
                author.settle();
            }
            assert!(author.helper.is_none());
            assert_reaped(pid);
            drop(input);
        }
    }

    /// Where the kernel's weight is not known, a helper that did not start, or that failed,
    /// is followed by another at the next look. One that worked is not.
    #[test]
    fn an_unknown_weight_is_given_until_a_helper_has_worked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[cap]\nauthor_cpu_weight = 60\n").unwrap();
        let mut author = AuthorSlice::new("app-x.slice", Some(file));
        author.given = Some(40);
        let nowhere = dir.path().join("none");
        let helpers = [nowhere.to_str().unwrap(), "false", "true"];
        for (at, program) in (1..).zip(helpers) {
            let mut given = None;
            let give = |weight: u32| {
                given = Some(weight);
                Command::new(program)
            };
            author.look(RECHECK * at, || None, give);
            assert_eq!(given, Some(60), "{program}");
            if let Some((helper, _)) = &mut author.helper {
                helper.wait().unwrap();
            }
        }
        author.look(RECHECK * 4, || None, |_| panic!("it had worked"));
        assert_eq!(author.given, Some(60));
    }

    fn assert_reaped(pid: libc::pid_t) {
        // SAFETY: waitpid accepts a null status.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    /// P_ALL must run alone so it cannot collect another test's children.
    #[test]
    fn the_subreaper_leaves_the_weight_helper_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        const CASE: &str = "HGL_AI_CAP_WEIGHT_CASE";
        if std::env::var_os(CASE).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let script = |name: &str, body: &str| {
                let path = dir.path().join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            };
            // Stand in for the user manager. The scope leader has no descendants.
            script(
                "systemd-run",
                "trap 'exit 0' TERM; echo ready; read -r line",
            );
            script(
                "systemctl",
                r#"
case "$*" in
    "--user set-property --runtime app-hgl_ai_author.slice CPUWeight=40") exit 0 ;;
    "--user set-property --runtime app-hgl_ai_author.slice CPUWeight=60")
        trap '' TERM
        echo ready
        read -r line || exit 0 ;;
    *) exit 1 ;;
esac"#,
            );
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cpu::tests::integration::the_subreaper_leaves_the_weight_helper_to_its_owner",
                ])
                .env(CASE, "1")
                .env("PATH", dir.path())
                .env("HGL_AI_HOST_FILE", dir.path().join("host.toml"))
                .env_remove(crate::SLICE_ENV)
                .env_remove(POOLED_ENV)
                .env_remove(container::NONCE_ENV)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        // SAFETY: this isolated supervisor takes responsibility for all its children.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        assert!(author_run());
        let file = hgl_ai_kit::settings::default_path().unwrap();
        let set = |w| std::fs::write(&file, format!("[cap]\nauthor_cpu_weight = {w}\n")).unwrap();
        set(40);
        let mut author = AuthorSlice::start();
        assert_eq!(author.given, Some(40));
        set(60);
        author.recheck(RECHECK, None);
        let pid = author.helper_pid().unwrap();
        // Observe the exit between the look and the orphan sweep.
        // SAFETY: waitid writes the supplied siginfo and WNOWAIT preserves the zombie.
        unsafe {
            let mut info = std::mem::zeroed();
            assert_eq!(
                libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT),
                0
            );
        }
        crate::reap_adopted(0, Some(&mut author)).unwrap();
        assert_eq!(author.given, Some(60));
        author.recheck(RECHECK * 2, None);
        assert!(author.helper.is_none());

        set(40);
        let mut author = AuthorSlice::start();
        assert_eq!(author.given, Some(40));
        crate::set_scope_reporter(crate::support::binary()).unwrap();
        let spec = CapSpec::new(512 << 20).with_kill_after(Duration::from_secs(5));
        let mut child = CapCommand::new(spec, &Command::new("true"))
            .method(Method::Scope)
            .container_session()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = |pipe| {
            let mut line = String::new();
            BufReader::new(pipe).read_line(&mut line).unwrap();
            assert_eq!(line, "ready\n");
        };
        ready(child.take_stdout().unwrap());
        set(60);
        author.look(
            RECHECK,
            || Some(40),
            |weight| {
                let mut cmd = give(AUTHOR_SLICE, weight);
                cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
                cmd
            },
        );
        let (helper, _) = author.helper.as_mut().unwrap();
        ready(helper.stdout.take().unwrap());
        let _input = helper.stdin.take();
        let pid = helper.id();
        let membership = crate::Membership {
            subreaper: true,
            helper: author.helper_pid(),
        };
        let (members, _) = crate::tree_rss(child.id(), membership).unwrap();
        assert_eq!(members, [child.id()]);
        child.subreaper = true;
        child.author = Some(author);
        let flags = std::sync::atomic::AtomicU32::new(1 << libc::SIGTERM);
        let outcome = child.wait_with_signals(Some(&flags)).unwrap();
        assert!(outcome.forwarded && outcome.stopped && !outcome.killed);
        assert_eq!(outcome.command_status, 0);
        assert_reaped(pid as i32);
    }
}
