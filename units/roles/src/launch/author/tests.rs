use super::*;
use crate::job::{Job, example};
use std::{fs, os::unix::fs::symlink};

struct Place {
    _keep: tempfile::TempDir,
    env: Env,
    task: PathBuf,
}

impl Place {
    fn new() -> Self {
        let keep = tempfile::tempdir().unwrap();
        let root = keep.path().canonicalize().unwrap();
        let task = root.join("task");
        fs::create_dir_all(task.join("src")).unwrap();
        fs::create_dir(root.join("scratch")).unwrap();
        let env = [
            ("PATH".into(), root.join("bin").into()),
            ("HOME".into(), root.join("login").into()),
            ("TMPDIR".into(), root.join("scratch").into()),
            ("XDG_STATE_HOME".into(), root.join("state").into()),
            ("HGL_AI_HOST_FILE".into(), root.join("host.toml").into()),
            ("CARGO_HOME".into(), root.join("foreign").into()),
            ("CARGO_TARGET_DIR".into(), root.join("foreign").into()),
        ]
        .into();
        Self {
            _keep: keep,
            env,
            task,
        }
    }

    // Inspect cap's argument list and environment without starting any command.
    fn plan(&self, role: &str) -> Result<Command> {
        let mut job = Job::parse(&example("assign")).unwrap();
        job.role = role.into();
        let root = self.task.parent().unwrap();
        super::super::cap(
            &self.env,
            &job,
            &self.task,
            (&self.task.join("src"), None),
            &root.join("session"),
            &root.join("binding"),
            None,
        )
    }
}

#[test]
fn the_author_keeps_both_caches_and_takes_the_current_host_counts() {
    let p = Place::new();
    let root = p.task.parent().unwrap();
    let host = root.join("host.toml");
    let cargo = p.task.join("tmp/author-cargo");
    let home = cargo.join("home");
    let target = cargo.join("target");
    let plan = |jobs: &str, threads: &str| {
        let cmd = p.plan("implementor").unwrap();
        let cmd = cmd.as_std();
        let env = |key: &str| cmd.get_envs().find(|(k, _)| *k == key).unwrap().1.unwrap();
        assert_eq!(env("CARGO_BUILD_JOBS"), jobs);
        assert_eq!(env("RUST_TEST_THREADS"), threads);
        assert_eq!(env("CARGO_HOME"), home);
        assert_eq!(env("CARGO_TARGET_DIR"), target);
        assert_eq!(env("TMPDIR"), p.task.join("tmp"));
        let bins: Vec<_> = env::split_paths(env("PATH")).collect();
        assert_eq!(bins, [root.join("bin"), root.join("login/.cargo/bin")]);
        let args: Vec<_> = cmd.get_args().collect();
        let grants: Vec<_> = args
            .windows(2)
            .filter(|w| w[0] == "--writable")
            .map(|w| PathBuf::from(w[1]))
            .collect();
        assert_eq!(
            grants,
            [
                p.task.join("src"),
                root.join("session"),
                home.clone(),
                target.clone()
            ]
        );
    };
    plan("4", "4");
    for cache in [&home, &target] {
        fs::write(cache.join("kept"), "first").unwrap();
    }
    fs::write(&host, "[roles]\ncargo_build_jobs=2\nrust_test_threads=7\n").unwrap();
    plan("2", "7");
    for bad in ["cargo_build_jobs=0", "rust_test_threads=-1"] {
        fs::write(&host, format!("[roles]\n{bad}\n")).unwrap();
        plan("2", "7");
    }
    for cache in [&home, &target] {
        assert_eq!(fs::read_to_string(cache.join("kept")).unwrap(), "first");
    }
}

#[test]
fn other_roles_get_no_author_grants_or_cargo_environment() {
    let p = Place::new();
    for role in ["reviewer", "debugger", "test-writer", "controller"] {
        let cmd = p.plan(role).unwrap();
        let cmd = cmd.as_std();
        assert!(
            !cmd.get_args()
                .any(|a| Path::new(a).starts_with(p.task.join("tmp")))
        );
        for key in [
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_JOBS",
            "RUST_TEST_THREADS",
        ] {
            assert!(!cmd.get_envs().any(|(k, _)| k == key));
        }
    }
    assert!(!p.task.join("tmp").exists());
}

#[test]
fn every_link_in_the_cargo_path_is_refused_before_launch() {
    for rel in [
        "tmp",
        "tmp/author-cargo",
        "tmp/author-cargo/home",
        "tmp/author-cargo/target",
    ] {
        let p = Place::new();
        let link = p.task.join(rel);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(p.task.join("src"), &link).unwrap();
        let error = p.plan("implementor").unwrap_err().to_string();
        assert!(error.contains("real directory"), "{rel}: {error}");
        assert_eq!(fs::read_dir(p.task.join("src")).unwrap().count(), 0);
    }
}

#[test]
fn host_scratch_and_a_different_device_are_refused() {
    let mut p = Place::new();
    p.env
        .insert("TMPDIR".into(), p.task.parent().unwrap().into());
    let error = p.plan("implementor").unwrap_err().to_string();
    assert!(error.contains("host temporary directory"), "{error}");
    assert!(!p.task.join("tmp").exists());
    let other = p.task.metadata().unwrap().dev() ^ 1;
    let error = directory(&p.task, other).unwrap_err().to_string();
    assert!(error.contains("different filesystem"), "{error}");
}
