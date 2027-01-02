use super::*;
use crate::{base, job::example, soft_limit::Control};
use serde_json::json;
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
        self.plan_of(&job)
    }

    fn plan_of(&self, job: &Job) -> Result<Command> {
        self.plan_with_reads(job, &[])
    }

    fn plan_with_reads(&self, job: &Job, reads: &[&std::path::Path]) -> Result<Command> {
        self.plan_with(job, reads, &[])
    }

    fn plan_with(
        &self,
        job: &Job,
        reads: &[&std::path::Path],
        login_files: &[PathBuf],
    ) -> Result<Command> {
        let root = self.task.parent().unwrap();
        super::super::cap(
            &self.env,
            job,
            &self.task,
            (&self.task.join("src"), reads),
            (&root.join("session"), login_files),
            &root.join("binding"),
            None,
        )
    }
}

#[test]
fn cap_command_uses_the_kit_client_for_limit_and_time() {
    let p = Place::new();
    let cmd = p.plan("implementor").unwrap();
    let cmd = cmd.as_std();
    assert_eq!(cmd.get_program(), "hgl-ai");
    let args: Vec<_> = cmd
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .take_while(|arg| *arg != "--")
        .collect();
    assert_eq!(
        &args[..7],
        [
            "cap",
            &format!("{}B", 16u64 << 30),
            "--time",
            &format!("{}s", crate::soft_limit::HARD_SECS),
            "--soft-time",
            &format!("{}m", crate::soft_limit::SOFT_MINS),
            "--profile",
        ]
    );
    assert_eq!(args[7], "implementor");
    assert!(!args.contains(&"--expect") && !args.contains(&"--rank"));
}

#[test]
fn cap_grants_readable_access_to_the_spilled_prompt_history_dir() {
    let p = Place::new();
    let job = Job::parse(&example("assign")).unwrap();
    let hist = p.task.join("tmp/prompt-history/worker-impl");
    std::fs::create_dir_all(&hist).unwrap();
    let cmd = p.plan_with_reads(&job, &[hist.as_path()]).unwrap();
    let args: Vec<_> = cmd.as_std().get_args().collect();
    let pairs: Vec<_> = args.windows(2).collect();
    assert!(
        pairs
            .iter()
            .any(|w| w[0] == "--readable" && w[1] == hist.as_os_str()),
        "{args:?}"
    );
}

#[test]
fn cap_passes_login_files_as_grant_read_and_leaves_empty_unchanged() {
    let p = Place::new();
    let files = [
        PathBuf::from("/srv/agy-a/.gemini/antigravity-cli/antigravity-oauth-token-unified"),
        PathBuf::from("/srv/agy-a/.gemini/antigravity-cli/antigravity-oauth-token-unified-session"),
    ];
    for role in [
        "implementor",
        "reviewer",
        "debugger",
        "test-writer",
        "controller",
    ] {
        let mut job = Job::parse(&example("assign")).unwrap();
        job.role = role.into();
        let without = p.plan_with(&job, &[], &[]).unwrap();
        let without_args: Vec<_> = without
            .as_std()
            .get_args()
            .map(|a| a.to_os_string())
            .collect();
        assert!(
            !without_args.iter().any(|a| a == "--grant-read"),
            "{role}: {without_args:?}"
        );

        let with = p.plan_with(&job, &[], &files).unwrap();
        let with_args: Vec<_> = with.as_std().get_args().map(|a| a.to_os_string()).collect();
        let sep = with_args.iter().position(|a| a == "--").unwrap();
        let before = &with_args[..sep];
        let grants: Vec<PathBuf> = before
            .windows(2)
            .filter(|w| w[0] == "--grant-read")
            .map(|w| PathBuf::from(&w[1]))
            .collect();
        assert_eq!(grants, files, "{role}: {with_args:?}");

        let mut stripped = Vec::new();
        let mut i = 0;
        while i < with_args.len() {
            if i < sep && with_args[i] == "--grant-read" {
                i += 2;
            } else {
                stripped.push(with_args[i].clone());
                i += 1;
            }
        }
        assert_eq!(stripped, without_args, "{role}");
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
        assert_eq!(env("PATH"), root.join("bin"));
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

fn counted(cmd: &Command) -> [Option<String>; 2] {
    ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS"].map(|key| {
        let mut envs = cmd.as_std().get_envs();
        let (_, value) = envs.find(|(k, _)| *k == key)?;
        Some(value?.to_str().unwrap().to_owned())
    })
}

fn both(jobs: &str, threads: &str) -> [Option<String>; 2] {
    [Some(jobs.into()), Some(threads.into())]
}

/// The command of a new turn of `role` on `host`, which was given `rules` for its base.
async fn planned(
    p: &Place,
    seat: (&str, &str),
    rules: std::result::Result<Value, String>,
) -> Command {
    p.plan_of(&started(p, seat, rules).await).unwrap()
}

/// The job of that turn, once it has read the rules.
async fn started(
    p: &Place,
    (role, host): (&str, &str),
    rules: std::result::Result<Value, String>,
) -> Job {
    let mut job = Job::parse(&example("assign")).unwrap();
    job.role = role.into();
    job.binding.host = host.into();
    let (_replies, rx) = tokio::sync::mpsc::channel(1);
    let mut control = Control::new(&job, rx);
    // The host file has no address of a forge, so no layer is fetched.
    base::load(&p.env, &job, rules, &[], &mut control).await;
    drop(control);
    job
}

#[tokio::test]
async fn the_rules_figures_for_the_host_replace_the_host_file_s_at_each_turn() {
    let p = Place::new();
    let host = p.task.parent().unwrap().join("host.toml");
    fs::write(&host, "[roles]\ncargo_build_jobs=2\nrust_test_threads=7\n").unwrap();
    let author = ("implementor", "linux192");
    let mut rules = json!({"roles":{
        "cargo_build_jobs":{"linux192":1,"mac192":8},
        "rust_test_threads":{"linux192":3}}});
    let first = planned(&p, author, Ok(rules.clone())).await;
    assert_eq!(counted(&first), both("1", "3"));
    for (at, expected) in [("mac192", both("8", "7")), ("linux193", both("2", "7"))] {
        let other = planned(&p, ("implementor", at), Ok(rules.clone())).await;
        assert_eq!(counted(&other), expected, "{at}");
    }
    let reviewer = planned(&p, ("reviewer", "linux192"), Ok(rules.clone())).await;
    assert_eq!(counted(&reviewer), [None, None]);

    rules["roles"] = json!({"cargo_build_jobs":{"linux192":4,"mac192":8},"rust_test_threads":{}});
    let next = planned(&p, author, Ok(rules)).await;
    assert_eq!(counted(&next), both("4", "7"));
    assert_eq!(counted(&first), both("1", "3"));
}

#[tokio::test]
async fn without_a_usable_figure_the_host_file_s_count_or_the_default_holds() {
    let p = Place::new();
    let host = p.task.parent().unwrap().join("host.toml");
    let author = ("implementor", "linux192");
    let figures = |jobs: Value, threads: Value| {
        json!({"roles":{"cargo_build_jobs":{"linux192":jobs},
            "rust_test_threads":{"linux192":threads}}})
    };
    let most = figures(json!(256), Value::Null);
    let cmd = planned(&p, author, Ok(most)).await;
    assert_eq!(counted(&cmd), both("256", "4"));
    fs::write(&host, "[roles]\ncargo_build_jobs=2\nrust_test_threads=7\n").unwrap();
    for rules in [
        Err("denied".to_owned()),
        Ok(Value::Null),
        Ok(json!({})),
        Ok(figures(json!(0), json!(257))),
        Ok(figures(json!("1"), json!(1.5))),
    ] {
        let cmd = planned(&p, author, rules.clone()).await;
        assert_eq!(counted(&cmd), both("2", "7"), "{rules:?}");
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
fn an_author_of_a_repository_that_is_switched_off_gets_no_cargo_directory() {
    let p = Place::new();
    let root = p.task.parent().unwrap();
    let set = |repo: &str| {
        let table = format!("[roles]\nauthor_cargo = {{ {repo} = false }}\n");
        fs::write(root.join("host.toml"), table).unwrap();
    };
    set("demo");
    let cmd = p.plan("implementor").unwrap();
    assert_eq!(counted(&cmd), [None, None]);
    let cmd = cmd.as_std();
    for key in ["CARGO_HOME", "CARGO_TARGET_DIR"] {
        assert!(!cmd.get_envs().any(|(k, _)| k == key), "{key}");
    }
    let grants = cmd.get_args().filter(|a| *a == "--writable").count();
    assert_eq!(grants, 2, "the checkout and the session");
    assert!(!p.task.join("tmp").exists());
    // Of another repository nothing changes.
    set("other");
    p.plan("implementor").unwrap();
    assert!(p.task.join("tmp/author-cargo/target").is_dir());
}

#[test]
fn a_switch_during_the_turn_leaves_the_sandbox_as_the_prompt_said() {
    let p = Place::new();
    let host = p.task.parent().unwrap().join("host.toml");
    let job = Job::parse(&example("assign")).unwrap();
    assert!(job.author_cargo(&Limits::read(&p.env)));
    fs::write(&host, "[roles]\nauthor_cargo = { demo = false }\n").unwrap();
    let cmd = p.plan_of(&job).unwrap();
    assert!(counted(&cmd).iter().all(Option::is_some));
    assert_eq!(counted(&p.plan("implementor").unwrap()), [None, None]);
}

/// Whether the sandbox of the turn has the Cargo directories, which has to be its one answer.
fn compiles(p: &Place, job: &Job) -> bool {
    let cmd = p.plan_of(job).unwrap();
    let has = cmd.as_std().get_envs().any(|(k, _)| k == "CARGO_HOME");
    assert_eq!(job.author_cargo(&Limits::read(&p.env)), has);
    has
}

#[tokio::test]
async fn the_rule_for_the_host_and_repository_goes_before_the_host_file() {
    let p = Place::new();
    let host = p.task.parent().unwrap().join("host.toml");
    let author = ("implementor", "linux192");
    let rule = |rows: Value| Ok(json!({"roles":{"author_cargo":rows}}));
    for own in [None, Some(true), Some(false)] {
        if let Some(own) = own {
            let table = format!("[roles]\nauthor_cargo = {{ demo = {own} }}\n");
            fs::write(&host, table).unwrap();
        }
        let own = own.unwrap_or(true);
        for (rules, expected) in [
            (rule(json!({"linux192":{"demo":true}})), true),
            (rule(json!({"linux192":{"demo":false}})), false),
            // One for another host or repository says nothing here.
            (rule(json!({"mac192":{"demo":!own}})), own),
            (rule(json!({"linux192":{"other":!own}})), own),
            (rule(json!({"linux192":{"demo":"no"}})), own),
            (Ok(json!({})), own),
            (Ok(Value::Null), own),
            (Err("denied".to_owned()), own),
        ] {
            let job = started(&p, author, rules.clone()).await;
            assert_eq!(compiles(&p, &job), expected, "{own}: {rules:?}");
        }
    }
}

#[tokio::test]
async fn a_rule_that_changes_during_a_turn_holds_from_the_next() {
    let p = Place::new();
    let author = ("implementor", "linux192");
    let rule = |on: bool| Ok(json!({"roles":{"author_cargo":{"linux192":{"demo":on}}}}));
    for before in [true, false] {
        let runs = started(&p, author, rule(before)).await;
        assert_eq!(compiles(&p, &runs), before);
        let next = started(&p, author, rule(!before)).await;
        assert_eq!(compiles(&p, &next), !before);
        assert_eq!(compiles(&p, &runs), before);
    }
}

#[tokio::test]
async fn the_rules_say_whether_a_builder_has_a_place_for_the_author_s_builds() {
    let p = Place::new();
    let slots = |of: Value| Ok(json!({"builder":{"test_slots":of}}));
    for (rules, places, own) in [
        (Ok(json!({})), Some(false), Some(false)),
        (
            slots(json!({"host-a":{"demo":0,"other":2}})),
            Some(false),
            Some(false),
        ),
        (
            slots(json!({"host-a":{"demo":0},"host-b":{"demo":1}})),
            Some(true),
            Some(false),
        ),
        (slots(json!({"host-a":{"demo":1}})), Some(true), Some(true)),
        (Err("denied".to_owned()), None, None),
    ] {
        let job = Job::parse(&example("assign")).unwrap();
        let (_replies, rx) = tokio::sync::mpsc::channel(1);
        let mut control = Control::new(&job, rx);
        base::load(&p.env, &job, rules, &[], &mut control).await;
        assert_eq!(job.build_places(), places);
        assert_eq!(job.own_places.get().copied(), own);
    }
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
