#[cfg(feature = "integration")]
mod tests {
    use super::*;
    use crate::{CapCommand, CapSpec, Method};
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::process::CommandExt;

    struct Run {
        dir: tempfile::TempDir,
        groups: PathBuf,
        supervisor: String,
        original: Value,
    }

    impl Run {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let groups = dir.path().canonicalize().unwrap().join("task.run.groups");
            fs::write(groups.with_extension("lock"), "this-run").unwrap();
            // SAFETY: getpgrp takes no arguments.
            let supervisor = unsafe { libc::getpgrp() }.to_string();
            let original = json!({
                "boot": hgl_ai_kit::way::boot_id().unwrap(),
                "groups": { (supervisor.clone()): [{"pid": 42, "token": 123}] }
            });
            fs::write(&groups, original.to_string()).unwrap();
            Self {
                dir,
                groups,
                supervisor,
                original,
            }
        }

        fn command(&self) -> Command {
            let mut cmd = Command::new("/bin/sh");
            cmd.env(GROUPS, &self.groups)
                .env(RUN, "this-run")
                .current_dir(self.dir.path())
                .args([
                    "-c",
                    r#"
                    echo "$$" > started
                    test -z "${HGL_AI_RUN_GROUPS+x}" || exit 1
                    test "$HGL_AI_RUN" = this-run || exit 2
                    cat task.run.groups > observed
                "#,
                ]);
            cmd
        }

        fn cap(&self) -> CapCommand {
            CapCommand::new(
                CapSpec::new(1 << 30).with_address_limit(false),
                &self.command(),
            )
            .method(Method::Rlimit)
            .container_session()
        }

        fn refused(&self) {
            let before = fs::read(&self.groups).unwrap();
            assert!(self.cap().spawn().is_err());
            assert_eq!(fs::read(&self.groups).unwrap(), before);
            assert!(!self.dir.path().join("started").exists());
        }
    }

    #[test]
    fn no_setting_needs_no_run() {
        let mut cmd = Command::new("unused");
        cmd.env_remove(GROUPS).env_remove(RUN);
        assert!(prepare(&mut cmd).unwrap().is_none());
    }

    #[test]
    fn command_observes_both_groups_at_exec() {
        let run = Run::new();
        let child = run.cap().spawn().unwrap();
        let group = child.id().to_string();
        assert_ne!(group, run.supervisor);
        File::open(run.groups.with_extension("register"))
            .unwrap()
            .try_lock()
            .unwrap();
        assert_eq!(child.wait().unwrap().status, 0);
        let pid = fs::read_to_string(run.dir.path().join("started")).unwrap();
        assert_eq!(pid.trim(), group);
        let observed = fs::read(run.dir.path().join("observed")).unwrap();
        let mut expected = run.original;
        expected["groups"][group] = json!([]);
        assert_eq!(
            serde_json::from_slice::<Value>(&observed).unwrap(),
            expected
        );
    }

    #[test]
    fn dropping_registration_unlocks_even_with_a_duplicate_descriptor() {
        let run = Run::new();
        let record = prepare(&mut run.command()).unwrap().unwrap();
        let duplicate = record._lock.0.try_clone().unwrap();
        let temporary = record._temporary.to_path_buf();
        drop(record);
        assert!(!temporary.exists());
        File::open(run.groups.with_extension("register"))
            .unwrap()
            .try_lock()
            .unwrap();
        drop(duplicate);
    }

    #[test]
    fn missing_run_files_report_registration_failure() {
        for extension in ["lock", "groups"] {
            let run = Run::new();
            fs::remove_file(run.groups.with_extension(extension)).unwrap();
            let Err(error) = run.cap().spawn() else {
                panic!("launched without the run {extension} file");
            };
            let (code, message) = crate::exec_error(&error);
            assert_eq!(code, 126);
            assert!(message.contains("cannot register run groups"), "{message}");
            assert!(!run.dir.path().join("started").exists());
        }
    }

    #[test]
    fn recovery_lock_excludes_launch() {
        let run = Run::new();
        let lock = File::create(run.groups.with_extension("register")).unwrap();
        lock.try_lock().unwrap();
        run.refused();
    }

    #[test]
    fn wrong_run_boot_or_supervisor_refuses_launch() {
        let run = Run::new();
        fs::write(run.groups.with_extension("lock"), "another-run").unwrap();
        run.refused();
        assert!(!run.groups.with_extension("register").exists());
        fs::write(run.groups.with_extension("lock"), "this-run").unwrap();
        let mut stale = run.original.clone();
        stale["boot"] = json!("earlier");
        fs::write(&run.groups, stale.to_string()).unwrap();
        run.refused();
        let mut missing = run.original.clone();
        missing["groups"] = json!({});
        fs::write(&run.groups, missing.to_string()).unwrap();
        run.refused();
    }

    #[test]
    fn failed_child_write_prevents_exec_and_preserves_record() {
        let run = Run::new();
        let mut cmd = run.command();
        let mut record = prepare(&mut cmd).unwrap().unwrap();
        record.file = File::open(&record._temporary).unwrap();
        // SAFETY: only setsid and the same signal-safe publish as in spawn_confined.
        unsafe {
            cmd.pre_exec(move || {
                let group = libc::setsid();
                if group < 0 {
                    return Err(io::Error::last_os_error());
                }
                record.publish(group)
            });
        }
        assert_eq!(cmd.spawn().unwrap_err().raw_os_error(), Some(libc::EBADF));
        assert!(!run.dir.path().join("started").exists());
        let saved = fs::read(run.groups).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&saved).unwrap(),
            run.original
        );
    }
}
