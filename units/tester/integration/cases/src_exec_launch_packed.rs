#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::{
        cap::{CapSpec, Method},
        exec::{Cancel, StepRun, launch::Launcher},
    };
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    struct Pack {
        dir: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Pack {
        /// A workspace beside a directory with a program of its own. Each
        /// program leaves `ran` in its working directory.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path().canonicalize().unwrap();
            let (root, outside) = (at.join("pack"), at.join("outside"));
            for base in [&root.join("units/demo"), &outside] {
                fs::create_dir_all(base.join("tests")).unwrap();
                let program = base.join("tests/check");
                fs::write(&program, "#!/bin/sh\ntouch ran\n").unwrap();
                fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
            }
            fs::create_dir(root.join("artifacts")).unwrap();
            Self { dir, root, outside }
        }

        fn archive(&self, from: &Path, name: &str, entries: &[&str]) {
            let mut tar = Command::new("/usr/bin/tar");
            tar.current_dir(from)
                .arg("-cf")
                .arg(self.root.join("artifacts").join(name))
                .args(entries);
            let made = super::super::start_child(&mut tar).and_then(|mut child| child.wait());
            assert!(made.unwrap().success());
        }

        fn run(&self, script: &str) -> StepRun {
            let launcher = Launcher::recorded(self.dir.path().join("records"), Method::Rlimit);
            let mut launch = launcher.start("step", &[&self.root]).unwrap();
            launch.packed = true;
            launch.run_piped(
                &command(&self.root, script, &Default::default()).unwrap(),
                CapSpec::new(1 << 30),
                &self.dir.path().join("log"),
                &Cancel::default(),
            )
        }

        fn refused(&self, script: &str) {
            let run = self.run(script);
            assert!(
                run.launched.is_none() && run.exit.is_none() && run.error.is_some(),
                "{script}: {run:?}"
            );
            for dir in [&self.outside, &self.root, &self.root.join("units/demo")] {
                assert!(!dir.join("ran").exists(), "{script}: ran in {dir:?}");
            }
        }
    }

    #[test]
    fn links_out_of_the_workspace_cannot_supply_a_directory_or_program() {
        let p = Pack::new();
        symlink(&p.outside, p.root.join("away")).unwrap();
        symlink("../outside/tests/check", p.root.join("program")).unwrap();
        for script in ["cd ./away && tests/check", "away/tests/check", "./program"] {
            p.refused(script);
        }
    }

    /// hgl-ai#3897: the builder left a tar out, and nobody could tell which.
    #[test]
    fn a_file_of_run_that_is_missing_is_named() {
        let p = Pack::new();
        let missing =
            |path: &str| format!("test command could not start: {path} of `run` is missing");
        for (script, path) in [
            (
                "tar -xf artifacts/build/tests.tar && cd units/demo && tests/check",
                "artifacts/build/tests.tar",
            ),
            ("cd units/other && tests/check", "units/other"),
            (
                "cd units/demo/tests/check && tests/check",
                "the directory units/demo/tests/check",
            ),
            ("units/demo/tests/check/more", "units/demo/tests/check/more"),
            (
                "cd units/demo && tests/gone --list",
                "units/demo/tests/gone",
            ),
            ("units/demo/tests/gone", "units/demo/tests/gone"),
        ] {
            let run = p.run(script);
            assert_eq!(run.error, Some(missing(path)), "{script}");
            assert!(run.absent, "{script}");
            p.refused(script);
        }
        // It is there, and what it needs is not.
        let program = p.root.join("units/demo/tests/check");
        fs::write(&program, "#!/no/such/shell\n").unwrap();
        let run = p.run("units/demo/tests/check");
        assert!(!run.absent);
        let error = run.error.unwrap();
        let start = "test command could not start: units/demo/tests/check: ";
        assert!(error.starts_with(start), "{error}");
        // A program's own words are no evidence.
        let fake = "#!/bin/sh\necho tester-packed-absent=fake >&2\nexit 125\n";
        fs::write(&program, fake).unwrap();
        let run = p.run("units/demo/tests/check");
        assert_eq!((run.exit, run.error, run.absent), (Some(125), None, false));
    }

    #[test]
    fn unpacking_stays_in_the_workspace() {
        let p = Pack::new();
        // Each archive unpacks a link that leads out, one of them dangling.
        for (name, target) in [
            ("abs", p.outside.as_path()),
            ("up", Path::new("../missing")),
        ] {
            symlink(target, p.root.join("link")).unwrap();
            p.archive(&p.root, name, &["link"]);
            fs::remove_file(p.root.join("link")).unwrap();
            p.refused(&format!(
                "tar -xf artifacts/{name} && units/demo/tests/check"
            ));
            fs::remove_file(p.root.join("link")).unwrap();
        }
        // A link already there must not redirect the entries below its name.
        let source = p.dir.path().join("source");
        fs::create_dir_all(source.join("link")).unwrap();
        fs::write(source.join("link/planted"), []).unwrap();
        p.archive(&source, "below", &["link/planted"]);
        symlink(&p.outside, p.root.join("link")).unwrap();
        p.refused("tar -xf artifacts/below && units/demo/tests/check");
        assert!(!p.outside.join("planted").exists());
    }

    #[test]
    fn a_start_in_flight_cannot_keep_a_written_program_busy() {
        use super::super::{STARTING, start_child};
        use std::{io::Read, os::unix::process::CommandExt};
        let p = Pack::new();
        let program = p.root.join("units/demo/tests/check");
        let writer = fs::OpenOptions::new().append(true).open(&program);
        let (mut forked, tell) = io::pipe().unwrap();
        let (wait, go) = io::pipe().unwrap();
        std::thread::scope(|s| {
            // A child that stays between its fork and its exec until told.
            s.spawn(|| {
                let mut child = Command::new("/bin/sh");
                child.args(["-c", ":"]);
                // SAFETY: read and write are async signal safe.
                unsafe {
                    child.pre_exec(move || {
                        rustix::io::write(&tell, b"f")?;
                        rustix::io::read(&wait, &mut [0])?;
                        Ok(())
                    });
                }
                assert!(start_child(&mut child).unwrap().wait().unwrap().success());
            });
            forked.read_exact(&mut [0]).unwrap();
            drop(writer);
            let started = Command::new(&program).current_dir(&p.outside).status();
            // The next start waits for this lock.
            let in_flight = STARTING.try_write().is_err();
            // The child holds its own end of `go`: tell it before any assertion.
            rustix::io::write(&go, b"g").unwrap();
            assert!(in_flight);
            if cfg!(target_os = "linux") {
                let busy = started.unwrap_err();
                assert_eq!(busy.kind(), io::ErrorKind::ExecutableFileBusy);
            }
            let run = p.run("cd units/demo && tests/check");
            assert_eq!(run.exit, Some(0), "{run:?}");
        });
        assert!(p.root.join("units/demo/ran").is_file());
    }

    /// `spawn` can return before the exec has closed the child's files (hgl-ai#3753).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_holds_no_written_program_when_it_execs() {
        use super::super::{STARTING, let_go_of_writers, start_child};
        use std::{io::Read, os::unix::process::CommandExt};
        let p = Pack::new();
        let program = p.root.join("units/demo/tests/check");
        let writer = fs::OpenOptions::new().append(true).open(&program);
        let (mut forked, tell) = io::pipe().unwrap();
        let (wait, go) = io::pipe().unwrap();
        let mut child = Command::new("/bin/sh");
        child.args(["-c", ":"]);
        let_go_of_writers(&mut child);
        // SAFETY: read and write are async signal safe.
        unsafe {
            child.pre_exec(move || {
                rustix::io::write(&tell, b"f")?;
                rustix::io::read(&wait, &mut [0])?;
                Ok(())
            });
        }
        std::thread::scope(|s| {
            // It stays between its last step and its exec until told. Until then it has a
            // copy of each file open at its fork. A start in flight would wait for its
            // own pipe to close there, and the start below for that one, without end.
            let alone = STARTING.write().unwrap_or_else(|e| e.into_inner());
            let held = s.spawn(move || child.spawn().unwrap().wait().unwrap());
            forked.read_exact(&mut [0]).unwrap();
            drop(alone);
            drop(writer);
            let mut run = Command::new(&program);
            let started = start_child(run.current_dir(&p.outside)).and_then(|mut c| c.wait());
            // The child holds its own end of `go`: tell it before any assertion.
            rustix::io::write(&go, b"g").unwrap();
            assert!(held.join().unwrap().success());
            assert!(started.unwrap().success());
        });
    }

    #[test]
    fn a_dangling_link_counts_by_where_its_target_would_be() {
        let p = Pack::new();
        let boundary = Boundary::new(&p.root).unwrap();
        let demo = p.root.join("units/demo");
        symlink(p.root.join("later"), demo.join("later")).unwrap();
        let link = demo.join("link");
        // One that leads to itself has no target, so it is no way out.
        // Below `later` the parent is that of the target, not of the link.
        for (target, inside) in [
            (p.root.join("new/file"), true),
            (p.root.join("../pack/new"), true),
            (PathBuf::from("later/new"), true),
            (PathBuf::from("later/../new"), true),
            (PathBuf::from("later/../../new"), false),
            (PathBuf::from("../../../new"), false),
            (p.outside.join("new"), false),
            (PathBuf::from("link/new"), true),
            (PathBuf::from("new/../link"), true),
            (PathBuf::from("later/../units/demo/later"), true),
        ] {
            symlink(&target, &link).unwrap();
            let got = boundary.check_link(&link, &mut Ends::new());
            assert_eq!(got.is_ok(), inside, "{target:?}: {got:?}");
            fs::remove_file(&link).unwrap();
        }
        // A long chain has an end. Each link names the one before it twice,
        // so following every mention would never finish.
        symlink("new", demo.join("l0")).unwrap();
        for n in 1..100 {
            let target = format!("missing/../l{0}/../l{0}", n - 1);
            symlink(target, demo.join(format!("l{n}"))).unwrap();
        }
        boundary.check_links().unwrap();
        // The archive can supply what an absolute link of the pack waits for.
        let source = p.dir.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("later"), []).unwrap();
        p.archive(&source, "late", &["later"]);
        let run = p.run("tar -xf artifacts/late && units/demo/tests/check");
        assert_eq!(run.exit, Some(0), "{run:?}");
    }

    #[test]
    fn links_within_the_workspace_still_run() {
        let p = Pack::new();
        symlink("demo", p.root.join("units/alias")).unwrap();
        symlink("tests/check", p.root.join("units/demo/program")).unwrap();
        symlink("later", p.root.join("units/demo/dangling")).unwrap();
        p.archive(&p.root, "all", &["units"]);
        fs::remove_dir_all(p.root.join("units")).unwrap();
        let run = p.run("tar -xf artifacts/all && cd units/alias && ./program && tests/check");
        assert_eq!(run.exit, Some(0), "{run:?}");
        assert!(run.launched.is_some());
        assert!(p.root.join("units/demo/ran").is_file());
    }

    #[test]
    fn same_exit_from_setup_and_final_program_has_distinct_evidence() {
        let p = Pack::new();
        let program = p.root.join("units/demo/exit");
        fs::write(&program, "#!/bin/sh\nexit \"$1\"\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        for code in [0, 1] {
            let result = p.run(&format!("cd units/demo && ./exit {code} && ./exit 1"));
            assert_eq!(result.exit, Some(1), "{result:?}");
            assert_eq!(result.packed_final_missing, code == 1);
        }
    }

    #[test]
    fn normal_exit_137_stays_apart_from_sigkill() {
        use std::io::Write;
        let p = Pack::new();
        for (name, body, want_code, want_signal, want_exit) in [
            ("exit137", "exit 137", Some(137), None, 137),
            ("sigkill", "kill -KILL $$", None, Some(libc::SIGKILL), 137),
            ("sigterm", "kill -TERM $$", Some(143), None, 143),
        ] {
            let program = p.root.join("units/demo/tests").join(name);
            fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let script = format!("units/demo/tests/{name}");
            let mut child = command(&p.root, &script, &Default::default())
                .unwrap()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.as_mut().unwrap().write_all(b"run\n").unwrap();
            drop(child.stdin.take());
            let out = child.wait_with_output().unwrap();
            let expect = format!("{FINAL_STARTED}\n{EXIT}{want_exit}\n");
            let st = out.status;
            assert_eq!(out.stdout, b"R", "{name}");
            assert_eq!(out.stderr, expect.as_bytes(), "{name}");
            assert_eq!(st.code(), want_code, "{name}: {st:?}");
            assert_eq!(st.signal(), want_signal, "{name}: {st:?}");
            // The launcher still accepts the packed exit proof when the
            // helper itself re-raises SIGKILL.
            let run = p.run(&script);
            assert_eq!(run.exit, Some(want_exit), "{name}");
            assert_eq!(run.error, None, "{name}");
            assert_eq!(run.limit, None, "{name}");
            assert!(run.launched.is_some(), "{name}");
        }
    }
}
