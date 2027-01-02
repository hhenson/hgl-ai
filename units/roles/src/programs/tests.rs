use super::*;
use crate::{job::example, prompt, review::tests::scope};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink};

const SHA: &str = "4f1d2c3b4a5968778695a4b3c2d1e0f901234567";

struct Place {
    _keep: tempfile::TempDir,
    root: PathBuf,
    task: PathBuf,
    session: PathBuf,
    env: Env,
}

fn make_executable(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Place {
    fn new() -> Self {
        let keep = tempfile::tempdir().unwrap();
        let root = keep.path().canonicalize().unwrap();
        let task = root.join("task");
        let session = root.join("session");
        fs::create_dir_all(task.join("src")).unwrap();
        fs::create_dir(&session).unwrap();
        fs::create_dir(root.join("scratch")).unwrap();
        let env = [
            ("PATH".into(), root.join("bin").into()),
            ("HOME".into(), root.join("login").into()),
            ("TMPDIR".into(), root.join("scratch").into()),
            ("HGL_AI_HOST_FILE".into(), root.join("host.toml").into()),
        ]
        .into();
        Self {
            _keep: keep,
            root,
            task,
            session,
            env,
        }
    }

    /// A row that is there, with its program in a directory of its own.
    fn row(&self, name: &str) -> Value {
        let dir = self.root.join("programs").join(name);
        make_executable(&dir.join("bin").join(name));
        json!({"name":name,"for":format!("Runs {name}."),"dir":dir,
            "file":format!("bin/{name}"),"main_sha":SHA,"built_at":"20261219T070000Z"})
    }

    fn job(&self, request: &str, rows: Option<Value>) -> Job {
        let mut request = example(request);
        if let Some(rows) = rows {
            request["programs"] = rows;
        }
        let job = Job::parse(&request).unwrap();
        assert!(job.runnable.set(self.prepared(&job)).is_ok());
        job
    }

    fn prepared(&self, job: &Job) -> Programs {
        self.prepared_with_session(job, &self.session)
    }

    fn prepared_with_session(&self, job: &Job, session: &Path) -> Programs {
        let own = [self.task.as_path(), &self.task.join("src"), session];
        let now = parse_stamp("20261219T123000Z").unwrap();
        prepare(&self.env, job, &Limits::read(&self.env), own, now)
    }

    fn given(&self, rows: Value) -> Job {
        self.job("assign", Some(rows))
    }

    /// What the run may read, and its PATH where the programs changed it.
    fn sandbox(&self, job: &Job) -> (Vec<PathBuf>, Option<Vec<PathBuf>>) {
        let Some((readable, path)) = job.runnable.get().unwrap().sandbox() else {
            return (vec![], None);
        };
        let readable = readable.into_iter().map(Path::to_owned).collect();
        (readable, Some(std::env::split_paths(path).collect()))
    }
}

fn told(job: &Job) -> String {
    let mut s = String::new();
    job.runnable.get().unwrap().told(&mut s);
    s
}

#[test]
fn a_program_is_readable_and_last_on_path_and_nothing_beside_it_is_a_command() {
    let p = Place::new();
    let (one, two) = (p.row("demo-check"), p.row("democ"));
    let dirs = [&one, &two].map(|row| PathBuf::from(row["dir"].as_str().unwrap()));
    make_executable(&dirs[0].join("bin/helper"));
    let job = p.given(json!([one, two]));
    let (readable, path) = p.sandbox(&job);
    let entries = &readable[0];
    assert_eq!(readable[1..], dirs);
    let cargo = author_cargo_home(&p.task).join("bin");
    assert_eq!(path.unwrap(), [p.root.join("bin"), cargo, entries.clone()]);
    let mut names: Vec<_> = fs::read_dir(entries)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["demo-check", "democ"]);
    let entry = entries.join("democ");
    assert!(executable(&entry));
    let text = fs::read_to_string(&entry).unwrap();
    assert!(text.contains("CARGO_HOME=$HOME/.cargo\n"), "{text}");
    assert!(text.contains("export HOME CARGO_HOME\n"), "{text}");
    let start = format!("exec '{}' \"$@\"\n", dirs[1].join("bin/democ").display());
    assert!(text.ends_with(&start), "{text}");

    // The directory goes with the turn.
    let entries = entries.clone();
    drop(job);
    assert!(!entries.exists());
}

#[test]
fn the_prompt_has_a_line_for_each_row() {
    let p = Place::new();
    make_executable(&p.root.join("bin/taken"));
    let job = p.given(json!([p.row("demo-check"), p.row("taken"),
        {"name":"democ","for":"Compiles.","missing":"none was built yet"}]));
    let s = told(&job);
    let lines: Vec<_> = s.lines().filter(|l| l.starts_with("- `")).collect();
    assert_eq!(
        lines,
        [
            "- `demo-check` (Runs demo-check.): built from main at 4f1d2c3b4a59, 5 hours ago, without the change of this task.",
            "- `taken` (Runs taken.): left out, because your PATH has a command of that name already.",
            "- `democ` (Compiles.): not there: none was built yet.",
        ]
    );
    let (readable, _) = p.sandbox(&job);
    assert_eq!(readable.len(), 2, "the entries and one program");
    assert!(!readable[0].join("taken").exists());
    assert!(prompt::plain(&job).contains(&s));
}

#[test]
fn a_program_of_the_author_s_own_cargo_directory_is_on_path_already() {
    let p = Place::new();
    make_executable(&author_cargo_home(&p.task).join("bin/democ"));
    let job = p.given(json!([p.row("democ")]));
    assert!(told(&job).contains("`democ` (Runs democ.): left out"));
    assert_eq!(p.sandbox(&job), (vec![], None));
}

#[test]
fn kimi_and_agy_configured_homes_precede_programs_and_block_collisions() {
    for runtime in ["kimi", "agy"] {
        let p = Place::new();
        let configured = p.root.join(format!("configured-{runtime}"));
        fs::write(
            p.root.join("host.toml"),
            format!("[seat-{runtime}]\nhome = \"{}\"\n", configured.display()),
        )
        .unwrap();
        make_executable(&configured.join(".cargo/bin/taken"));
        let mut request = example("review-with-effort");
        request["binding"]["runtime"] = json!(runtime);
        request["programs"] = json!([p.row("taken"), p.row("democ")]);
        let job = Job::parse(&request).unwrap();
        assert!(job.runnable.set(p.prepared(&job)).is_ok());

        let s = told(&job);
        assert!(
            s.contains("`taken` (Runs taken.): left out"),
            "{runtime}: {s}"
        );
        assert!(
            s.contains("`democ` (Runs democ.): built from main"),
            "{runtime}: {s}"
        );
        let (readable, path) = p.sandbox(&job);
        assert_eq!(
            path.unwrap(),
            [
                p.root.join("bin"),
                configured.join(".cargo/bin"),
                readable[0].clone()
            ],
            "{runtime}"
        );
        assert!(!readable[0].join("taken").exists(), "{runtime}");
    }
}

#[test]
fn default_home_cargo_precedes_programs_and_blocks_collisions() {
    let runtimes: &[&str] = if cfg!(target_os = "linux") {
        &["kimi", "agy", "codex", "claude"]
    } else {
        &["kimi", "agy"]
    };
    for &runtime in runtimes {
        let p = Place::new();
        let cargo_bin = p.root.join("login/.cargo/bin");
        make_executable(&cargo_bin.join("taken"));
        let mut request = example("review-with-effort");
        request["binding"]["runtime"] = json!(runtime);
        request["programs"] = json!([p.row("taken"), p.row("democ")]);
        let job = Job::parse(&request).unwrap();
        assert!(job.runnable.set(p.prepared(&job)).is_ok());

        let s = told(&job);
        assert!(
            s.contains("`taken` (Runs taken.): left out"),
            "{runtime}: {s}"
        );
        assert!(
            s.contains("`democ` (Runs democ.): built from main"),
            "{runtime}: {s}"
        );
        let (readable, path) = p.sandbox(&job);
        assert_eq!(
            path.unwrap(),
            [p.root.join("bin"), cargo_bin, readable[0].clone()],
            "{runtime}"
        );
        assert!(!readable[0].join("taken").exists(), "{runtime}");
    }
}

#[test]
fn seat_home_uses_resolved_account_home_when_matching_env_home() {
    let p = Place::new();
    let real = p.root.join("real-account");
    fs::create_dir(&real).unwrap();
    let alias = p.root.join("alias-account");
    symlink(&real, &alias).unwrap();
    let mut env = p.env.clone();
    env.insert("HOME".into(), alias.into());
    assert_eq!(
        seat_home_with(&env, "kimi", Some(real.clone())),
        Some(real.clone())
    );
    // An unrelated test HOME does not pick up a different account home.
    assert_eq!(
        seat_home_with(&p.env, "kimi", Some(real)),
        Some(p.root.join("login"))
    );
}

#[test]
fn relative_and_empty_path_components_check_against_the_checkout() {
    let mut p = Place::new();
    let cwd = p.task.join("src");
    make_executable(&cwd.join("in-root"));
    make_executable(&cwd.join("tools/in-rel"));
    p.env.insert(
        "PATH".into(),
        format!(":tools:{}", p.root.join("bin").display()).into(),
    );
    let job = p.given(json!([p.row("in-root"), p.row("in-rel"), p.row("democ")]));
    let s = told(&job);
    assert!(s.contains("`in-root` (Runs in-root.): left out"), "{s}");
    assert!(s.contains("`in-rel` (Runs in-rel.): left out"), "{s}");
    assert!(s.contains("`democ` (Runs democ.): built from main"), "{s}");
    let (readable, _) = p.sandbox(&job);
    assert!(!readable[0].join("in-root").exists());
    assert!(!readable[0].join("in-rel").exists());
    assert!(readable[0].join("democ").exists());
}

#[test]
fn a_companion_with_the_name_of_a_missing_row_is_no_command() {
    let p = Place::new();
    let row = p.row("democ");
    make_executable(&Path::new(row["dir"].as_str().unwrap()).join("bin/demo-check"));
    let missing = json!({"name":"demo-check","for":"Checks.","missing":"none was built yet"});
    let job = p.given(json!([row, missing]));
    let (_, path) = p.sandbox(&job);
    assert!(!on_path(&path.unwrap(), &p.task.join("src"), "demo-check"));
}

#[test]
fn a_row_that_cannot_be_used_has_its_reason_and_the_others_stay() {
    let p = Place::new();
    let with = |key: &str, value: Value| {
        let mut row = p.row("bad");
        row[key] = value;
        row
    };
    let plain = p.root.join("programs/bad/plain");
    fs::create_dir_all(plain.parent().unwrap()).unwrap();
    fs::write(&plain, "").unwrap();
    symlink(p.root.join("bin/out"), p.root.join("programs/bad/out")).unwrap();
    make_executable(&p.root.join("bin/out"));
    make_executable(&p.task.join("src/bin/bad"));
    for (row, why) in [
        (with("dir", json!(p.root.join("gone"))), "not on this host"),
        (with("file", json!("bin/gone")), "not on this host"),
        (with("file", json!("out")), "outside its directory"),
        (with("file", json!("plain")), "no program"),
        (with("dir", json!(p.task.join("src"))), "can write"),
        (with("main_sha", json!("4f1d")), "its commit is bad"),
        (with("built_at", json!("today")), "the time of its build"),
        (with("built_at", Value::Null), "does not say where"),
    ] {
        let job = p.given(json!([row, p.row("democ")]));
        let s = told(&job);
        let line = s.lines().find(|l| l.starts_with("- `bad`")).unwrap();
        assert!(line.contains("not there: ") && line.contains(why), "{line}");
        let (readable, _) = p.sandbox(&job);
        assert_eq!(readable[1..], [p.root.join("programs/democ")], "{why}");
    }
}

#[test]
fn a_program_or_entries_dir_overlapping_the_session_is_omitted_with_a_reason() {
    let p = Place::new();
    let mut request = example("assign");
    request["programs"] = json!([p.row("in-session"), p.row("democ")]);
    let job = Job::parse(&request).unwrap();
    let in_session = p.root.join("programs/in-session");
    assert!(
        job.runnable
            .set(p.prepared_with_session(&job, &in_session))
            .is_ok()
    );
    let s = told(&job);
    let line = s.lines().find(|l| l.starts_with("- `in-session`")).unwrap();
    assert!(
        line.contains("not there: ") && line.contains("can write"),
        "{line}"
    );
    let (readable, _) = p.sandbox(&job);
    assert_eq!(readable[1..], [p.root.join("programs/democ")]);
    assert!(!readable[0].join("in-session").exists());

    // When the entries directory itself overlaps the session, no PATH change or grant stays.
    let mut request = example("assign");
    request["programs"] = json!([p.row("democ")]);
    let job = Job::parse(&request).unwrap();
    assert!(
        job.runnable
            .set(p.prepared_with_session(&job, &p.root.join("scratch")))
            .is_ok()
    );
    let s = told(&job);
    assert!(s.contains("not there: ") && s.contains("can write"), "{s}");
    assert_eq!(p.sandbox(&job), (vec![], None));
}

#[test]
fn a_failed_entry_write_leaves_no_partial_executable_behind() {
    let p = Place::new();
    let dir = p.root.join("entries");
    fs::create_dir(&dir).unwrap();
    let err = publish(&dir, "broken", |f| {
        f.write_all(b"#!/bin/sh\n")?;
        Err(std::io::Error::other("write failed"))
    })
    .unwrap_err();
    assert!(err.to_string().contains("cannot be written"), "{err}");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn without_rows_the_prompt_and_the_sandbox_are_as_before() {
    let p = Place::new();
    let plain = prompt::plain(&Job::parse(&example("assign")).unwrap());
    for rows in [None, Some(json!([]))] {
        let job = p.job("assign", rows);
        assert_eq!(prompt::plain(&job), plain);
        assert_eq!(p.sandbox(&job), (vec![], None));
    }
    assert!(!plain.contains("Programs of landed main"));
}

#[test]
fn a_reviewer_gets_them_and_keeps_its_restrictions_and_no_other_role_does() {
    let p = Place::new();
    let rows = json!([p.row("democ")]);
    let job = p.job("review-with-effort", Some(rows.clone()));
    let review = job.review.as_ref().unwrap();
    let s = prompt::review(&job, review, &scope(), None, &Limits::default(), false);
    assert!(s.contains(&told(&job)) && s.contains("- `democ` (Runs democ.): built from main"));
    assert!(s.contains("Do not edit, build, test, push or write to the forge."));
    assert_eq!(p.sandbox(&job).0.len(), 2);

    let mut request = example("assign");
    request["programs"] = rows;
    for role in ["architect", "debugger", "test-writer"] {
        let mut job = Job::parse(&request).unwrap();
        job.role = role.into();
        let made = p.prepared(&job);
        assert!(made.lines.is_empty() && made.entries.is_none(), "{role}");
    }
}

#[test]
fn a_name_that_is_no_file_name_is_refused() {
    let mut request = example("programs");
    assert!(Job::parse(&request).is_ok());
    request["programs"][0]["name"] = json!("../democ");
    assert!(Job::parse(&request).is_err());
}

#[test]
fn a_quote_in_the_path_stays_in_the_path() {
    let text = String::from_utf8(script(Path::new("/srv/it's/democ"))).unwrap();
    assert!(
        text.ends_with("exec '/srv/it'\\''s/democ' \"$@\"\n"),
        "{text}"
    );
}

#[test]
fn an_age_has_one_unit() {
    let built = parse_stamp("20261219T070000Z").unwrap();
    for (now, said) in [
        ("20261219T065900Z", "0 minutes ago"),
        ("20261219T070100Z", "1 minute ago"),
        ("20261219T085959Z", "119 minutes ago"),
        ("20261219T090000Z", "2 hours ago"),
        ("20261221T065959Z", "47 hours ago"),
        ("20261222T080000Z", "3 days ago"),
    ] {
        assert_eq!(age(parse_stamp(now).unwrap(), built), said);
    }
}
