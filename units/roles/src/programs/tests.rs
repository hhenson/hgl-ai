use super::*;
use crate::{job::example, prompt, review::tests::scope, target::Ask};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink};

const SHA: &str = "4f1d2c3b4a5968778695a4b3c2d1e0f901234567";

struct Place {
    _keep: tempfile::TempDir,
    root: PathBuf,
    task: PathBuf,
    env: Env,
}

fn executable(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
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
            ("HGL_AI_HOST_FILE".into(), root.join("host.toml").into()),
        ]
        .into();
        Self {
            _keep: keep,
            root,
            task,
            env,
        }
    }

    /// A row that is there, with its program in a directory of its own.
    fn row(&self, name: &str) -> Value {
        let dir = self.root.join("programs").join(name);
        executable(&dir.join("bin").join(name));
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
        let own = [self.task.as_path(), &self.task.join("src")];
        let now = parse_stamp("20261219T123000Z").unwrap();
        prepare(&self.env, job, &Limits::read(&self.env), own, now)
    }

    fn given(&self, rows: Value) -> Job {
        self.job("assign", Some(rows))
    }

    /// What the run may read, and its PATH where the programs changed it.
    fn sandbox(&self, job: &Job, session: &Path) -> (Vec<PathBuf>, Option<Vec<PathBuf>>) {
        let Some((readable, path)) = job.runnable.get().unwrap().sandbox(session) else {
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

fn author_prompt(job: &Job) -> String {
    prompt::build(prompt::Context {
        job,
        file: &json!({}),
        held: None,
        refresh: None,
        formatted: None,
        format_errors: None,
        unsent: None,
        passed: None,
        pass: None,
        elsewhere: &Default::default(),
        build: None,
        merge: None,
        ready: &Ask::Plain,
        given: None,
        limits: &Limits::default(),
        relay: false,
    })
}

#[test]
fn a_program_is_readable_and_last_on_path_and_nothing_beside_it_is_a_command() {
    let p = Place::new();
    let (one, two) = (p.row("demo-check"), p.row("democ"));
    let dirs = [&one, &two].map(|row| PathBuf::from(row["dir"].as_str().unwrap()));
    executable(&dirs[0].join("bin/helper"));
    let job = p.given(json!([one, two]));
    let (readable, path) = p.sandbox(&job, &p.root.join("session"));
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
    assert!(runs(&entry));
    let text = fs::read_to_string(&entry).unwrap();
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
    executable(&p.root.join("bin/taken"));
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
    let (readable, _) = p.sandbox(&job, &p.root.join("session"));
    assert_eq!(readable.len(), 2, "the entries and one program");
    assert!(!readable[0].join("taken").exists());
    assert!(author_prompt(&job).contains(&s));
}

#[test]
fn a_program_of_the_author_s_own_cargo_directory_is_on_path_already() {
    let p = Place::new();
    executable(&author_cargo_home(&p.task).join("bin/democ"));
    let job = p.given(json!([p.row("democ")]));
    assert!(told(&job).contains("`democ` (Runs democ.): left out"));
    assert_eq!(p.sandbox(&job, &p.root.join("session")), (vec![], None));
}

#[test]
fn a_companion_with_the_name_of_a_missing_row_is_no_command() {
    let p = Place::new();
    let row = p.row("democ");
    executable(&Path::new(row["dir"].as_str().unwrap()).join("bin/demo-check"));
    let missing = json!({"name":"demo-check","for":"Checks.","missing":"none was built yet"});
    let job = p.given(json!([row, missing]));
    let (_, path) = p.sandbox(&job, &p.root.join("session"));
    assert!(!on_path(&path.unwrap(), "demo-check"));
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
    executable(&p.root.join("bin/out"));
    executable(&p.task.join("src/bin/bad"));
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
        let (readable, _) = p.sandbox(&job, &p.root.join("session"));
        assert_eq!(readable[1..], [p.root.join("programs/democ")], "{why}");
    }
}

#[test]
fn a_program_in_the_session_is_not_granted_since_cap_would_refuse_the_run() {
    let p = Place::new();
    let job = p.given(json!([p.row("democ")]));
    let (readable, _) = p.sandbox(&job, &p.root.join("programs"));
    assert_eq!(readable.len(), 1, "the entries alone");
}

#[test]
fn without_rows_the_prompt_and_the_sandbox_are_as_before() {
    let p = Place::new();
    let plain = author_prompt(&Job::parse(&example("assign")).unwrap());
    for rows in [None, Some(json!([]))] {
        let job = p.job("assign", rows);
        assert_eq!(author_prompt(&job), plain);
        assert_eq!(p.sandbox(&job, &p.root.join("session")), (vec![], None));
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
    assert_eq!(p.sandbox(&job, &p.root.join("session")).0.len(), 2);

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
