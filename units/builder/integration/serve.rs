//! The built `hgl-ai-builder` on a real hub, stopped by real signals (hgl-ai#4090). Git
//! is real. The tree and cap programs are fixtures.
//! Every wait is on an event. The step's own time limit ends one that hangs.
#![cfg(all(feature = "integration", any(target_os = "linux", target_os = "macos")))]
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Deliveries, Draft, Hub, Reply, State, UtcClock,
    hub::nats::NatsHub,
    testing::layout::{LaidOut, Layout},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead as _, Write as _},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::unix::pipe,
    sync::mpsc,
};
#[path = "../tests/support/examples.rs"]
mod examples;

const BUILDS: [&str; 3] = [
    "20261219-090500-ab12cd",
    "20261219-090501-ab12cd",
    "20261219-090502-ab12cd",
];
const STEP: &str = "hold";
/// It has ended, and so has a log, once [`STEP`] runs.
const FIRST_STEP: &str = "say";
/// The tasks, each with a checkout of its own.
const TASKS: [u64; 2] = [12, 13];

/// What a builder says once it waits for the lock, once it has it, and once it has let it go.
const STANDBY: &str = "standby: another builder has builder.lock";
const TAKES: &str = "builder.lock is free: taking work";
const FREE: &str = "builder.lock is free: another builder takes work";

/// The program, and each line of its log as it comes.
struct Daemon(Child, mpsc::UnboundedReceiver<String>);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Daemon {
    /// Once it says `what`.
    async fn says(&mut self, what: &str) {
        while let Some(line) = self.1.recv().await {
            if line.contains(what) {
                return;
            }
        }
        panic!("it ended and did not say {what:?}");
    }
}

fn git(src: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=Example", "-c", "commit.gpgsign=false"])
        .args(["-c", "user.email=example@example.invalid"])
        .args(args)
        .current_dir(src)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The unit's program: in the pack's `bin/` where this test runs from its `tests/`.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-builder")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-builder").into()
    }
}

async fn next(events: &mut Deliveries) -> Value {
    let d = events.next().await.unwrap().unwrap();
    d.ack().await.unwrap();
    d.message.as_ref().unwrap().body.clone()
}

fn sigterm(daemon: &Daemon) {
    let pid = libc::pid_t::try_from(daemon.0.id()).unwrap();
    // SAFETY: the test has not waited for this child, so the pid is its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
}

fn is_standby(health: &Value) -> bool {
    let checks = health["checks"].as_array().unwrap();
    assert!(checks.iter().all(|c| c["level"] == "ok"), "{health}");
    checks.iter().any(|c| c["name"] == "standby")
}

/// Whether the last step that ran in the checkout `dir` still runs.
fn step_runs(dir: &Path) -> bool {
    let pid = fs::read_to_string(dir.join("pid")).unwrap();
    // SAFETY: signal 0 is sent to no process.
    unsafe { libc::kill(pid.trim().parse().unwrap(), 0) == 0 }
}

/// One host whose builds have a step that says when it runs and waits for a word.
struct Site {
    live: LaidOut,
    _dir: tempfile::TempDir,
    root: PathBuf,
    head: String,
    /// Both ends of each, held open: the step reads a line of the one before it ends, and
    /// has written one to the other.
    gate: fs::File,
    /// The same for the checkout of each of [`TASKS`].
    task_gates: [fs::File; 2],
    reached: (BufReader<pipe::Receiver>, fs::File),
    operator: NatsHub,
    results: Deliveries,
    ups: Deliveries,
    /// What all of the programs said.
    log: Arc<Mutex<String>>,
}

impl Site {
    async fn new() -> Self {
        Self::with_places(1).await
    }

    async fn with_places(places: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let fifo = |name: &str| {
            let place = root.join(name);
            let path = std::ffi::CString::new(place.to_str().unwrap()).unwrap();
            // SAFETY: a valid path that ends in NUL.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            // Open at both ends, so that neither side waits for the other to open.
            let both = fs::File::options().read(true).write(true).open(&place);
            (place, both.unwrap())
        };
        let (_, gate) = fifo("gate");
        let task_gates = TASKS.map(|task| {
            fs::create_dir(root.join(format!("task-{task}"))).unwrap();
            fifo(&format!("task-{task}/gate")).1
        });
        let (place, reached) = fifo("reached");
        let reader = pipe::OpenOptions::new().open_receiver(place).unwrap();

        // Each step fails if the one before it in the same checkout still runs.
        let script = format!(
            "root='{}'\n\
             dir=$root\n\
             case $PWD in \"$root\"/task-*/*) dir=${{PWD#\"$root/\"}}; dir=$root/${{dir%%/*}} ;; esac\n\
             cd \"$dir\" || exit 1\n\
             if [ -e pid ] && kill -0 \"$(cat pid)\" 2>/dev/null; then exit 1; fi\n\
             echo $$ >pid\necho up >\"$root/reached\"\nread -r _ <gate\n",
            root.display()
        );
        fs::write(root.join("step"), script).unwrap();
        let src = root.join("src");
        let unit = src.join("units/demo");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("unit.toml"), "name='demo'\n").unwrap();
        fs::write(unit.join("tests.toml"), "").unwrap();
        let recipe = format!(
            "repo='demo'\nunit='demo'\n[[step]]\nname='{FIRST_STEP}'\nrun='echo said'\n\
             [[step]]\nname='{STEP}'\nneeds=['step:{FIRST_STEP}']\nrun=\"exec sh '{}/step'\"\n",
            root.display()
        );
        fs::write(unit.join("recipe.toml"), recipe).unwrap();
        git(&src, &["init", "-b", "main"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-m", "first"]);
        git(&src, &["remote", "add", "origin", "."]);
        git(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let head = git(&src, &["rev-parse", "HEAD"]);

        // The checkout of main, and those of the tasks.
        let support = Path::new("tests/support").canonicalize().unwrap();
        std::os::unix::fs::symlink(support.join("tree"), root.join("tree")).unwrap();
        fs::write(root.join("list.json"), "[]").unwrap();
        let main_key = "host-a=demo=9300000000000000000".to_owned();
        let mut checkouts = vec![(String::new(), main_key, root.clone())];
        for task in TASKS {
            let own = root.join(format!("task-{task}"));
            let task_src = own.join("src");
            git(
                &root,
                &["clone", src.to_str().unwrap(), task_src.to_str().unwrap()],
            );
            git(&task_src, &["remote", "set-url", "origin", "."]);
            checkouts.push((format!("-{task}"), format!("host-a=demo={task}"), own));
        }
        for (of, key, dir) in checkouts {
            let made = json!({"key":key,"dir":dir});
            fs::write(root.join(format!("response{of}.json")), made.to_string()).unwrap();
            let freed = json!({"key":key,"freed":true});
            fs::write(root.join(format!("free{of}.json")), freed.to_string()).unwrap();
        }

        let contracts = examples::Examples::new();
        assert!(contracts.manifest().is_file());
        let [layout] = contracts.roots();
        let layout = Layout::read(&layout).unwrap();
        let live = LaidOut::start(&layout, &["builder", "operator"]).await;
        fs::write(root.join("key"), live.credential("builder").render()).unwrap();
        fs::write(
            root.join("settings.toml"),
            format!(
                "[hub]\nurl = {:?}\ncredential = {:?}\n\
                 [builder]\nhost = 'host-a'\nroot = {:?}\ntree = {:?}\nchecks = {:?}\n\
                 toolchain = 'example'\n\
                 [builder.resources]\nconcurrency = {places}\n\
                 step_reserve_gib = 0\nstep_unmeasured_gib = 1\n",
                live.url(),
                root.join("key"),
                root.join("service"),
                root.join("tree"),
                support.join("checks"),
            ),
        )
        .unwrap();
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let read = async |name, kinds: &[&str]| {
            let kinds: Vec<_> = kinds.iter().map(|k| k.to_string()).collect();
            operator.consume(name, &kinds).await.unwrap()
        };
        let results = read("results", &["evt.builder.built", "evt.builder.not_run"]).await;
        let ups = read("ups", &["evt.builder.up"]).await;
        Self {
            live,
            _dir: dir,
            root,
            head,
            gate,
            task_gates,
            reached: (BufReader::new(reader), reached),
            operator,
            results,
            ups,
            log: Default::default(),
        }
    }

    /// Start the program and wait until it is up. Its `id` tells it from others.
    async fn start(&mut self) -> (Daemon, Value) {
        let cap = Path::new("tests/support/scope-cap").canonicalize().unwrap();
        let program = Command::new(program())
            .args(["builder", "serve"])
            .env("HGL_AI_HOST_FILE", self.root.join("settings.toml"))
            .env("HGL_AI_CAP", cap)
            .env("HGL_AI_LOG", "info")
            // A turn has them, and the program is to go to this test's hub (hgl-ai#4334).
            .env_remove("HGL_AI_RELAY")
            .env_remove("HGL_AI_NOTE_TOKEN")
            .stderr(Stdio::piped())
            .spawn();
        let mut program = program.unwrap();
        let said = std::io::BufReader::new(program.stderr.take().unwrap());
        let (tell, lines) = mpsc::unbounded_channel();
        let log = self.log.clone();
        // It ends with the program.
        std::thread::spawn(move || {
            for line in said.lines().map_while(Result::ok) {
                *log.lock().unwrap() += &format!("{line}\n");
                let _ = tell.send(line);
            }
        });
        let daemon = Daemon(program, lines);
        let up = next(&mut self.ups).await;
        assert_eq!(up["pid"], daemon.0.id(), "{}", self.log());
        (daemon, up["id"].clone())
    }

    /// The answer to a request.
    async fn ask(&self, kind: &str, v: u32, body: Value) -> Reply {
        let until = chrono::Utc::now() + chrono::Duration::minutes(5);
        let asked = Draft::new(kind, body).v(v);
        let Answer::Reply(m) = self.operator.request(asked, until).await.unwrap() else {
            panic!("no answer to {kind}: {}", self.log());
        };
        Reply::of(&m.body).unwrap().1
    }

    /// Ask for a build from scratch, so that no other one's result answers it.
    async fn build(&self, id: &str) {
        let body = json!({"id":id,"repo":"demo","head":self.head,"purpose":"artifact",
            "unit":"demo","cold":true,"measurement":false,
            "platform":std::env::consts::OS,"arch":std::env::consts::ARCH});
        let reply = self.ask("req.builder.run", 2, body).await;
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
    }

    /// A build of `task` from scratch, which can run beside one of main. It comes as a
    /// former builder leaves it: in the queue, with a wake.
    async fn queue_task(&self, id: &str, task: u64) {
        let body = json!({"id":id,"repo":"demo","issue":task,"unit":"demo","head":self.head,
            "purpose":"ready","cold":true,"measurement":false});
        let row = json!({"v":1,"id":id,"repo":"demo","issue":task,"unit":"demo",
            "head":self.head,"purpose":"ready","host":"host-a","builder_job":true,
            "platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"executor":"local",
            "started_at":"20261219T090500Z","log_dir":"","steps":[],"status":"queued",
            "asked":{"request":{"env":{"id":format!("ask-{id}")},"body":body}}});
        let builder = self.live.connect("builder", Arc::new(UtcClock));
        let builder = builder.await.unwrap();
        let name = format!("doc.builder.build.{id}");
        builder.doc_create(&name, row).await.unwrap();
        let wake = "doc.builder.late.host-a";
        let woke = match builder.doc_get(wake).await.unwrap() {
            Some(d) => builder.doc_update(wake, json!({}), d.revision).await,
            None => builder.doc_create(wake, json!({})).await,
        };
        woke.unwrap();
    }

    fn task_dir(&self, task: u64) -> PathBuf {
        self.root.join(format!("task-{task}"))
    }

    /// Which roots the builds write in. A lane that never replaced them has the first ones.
    fn generation(&self) -> String {
        match fs::read_to_string(self.root.join("service/generation")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "1".into(),
            text => text.unwrap().trim().to_owned(),
        }
    }

    /// Once the record of the build `id` says that it waits for `what`.
    async fn waits_for(&self, id: &str, what: &str) {
        let name = format!("doc.builder.build.{id}");
        let mut rows = self.operator.doc_watch(&name).await.unwrap();
        loop {
            let row = rows.next().await.unwrap().unwrap().value;
            assert_eq!(row["status"], "queued", "{row}");
            if row["reason"].as_str().is_some_and(|r| r.contains(what)) {
                return;
            }
        }
    }

    /// The new builder stands by, the old one gets the stop signal and lets it take work.
    async fn roll(&mut self, old: &mut Daemon) -> (Daemon, Value) {
        let (mut new, id) = self.start().await;
        new.says(STANDBY).await;
        sigterm(old);
        old.says(FREE).await;
        new.says(TAKES).await;
        (new, id)
    }

    /// The log of the running or ended build `id`. Only a builder that has started answers.
    async fn log_of(&self, id: &str) {
        let log = json!({"id":id,"step":FIRST_STEP});
        let log = self.ask("req.builder.log", 1, log).await;
        assert_eq!(log.state, State::Done, "{log:?}");
    }

    /// The result of the build `id`, which did not pass: why.
    async fn not_run(&mut self, id: &str) -> Value {
        let result = next(&mut self.results).await;
        assert_eq!(result["id"], id, "{result}");
        assert_eq!(result["status"], "not-run", "{result}\n{}", self.log());
        result["reason"].clone()
    }

    async fn row(&self, id: &str) -> Value {
        let name = format!("doc.builder.build.{id}");
        self.operator.doc_get(&name).await.unwrap().unwrap().value
    }

    /// Once a step runs: the build `id` is the one that has it.
    async fn running(&mut self, id: &str) {
        self.reached.0.read_line(&mut String::new()).await.unwrap();
        let row = self.row(id).await;
        assert_eq!(row["status"], "running", "{row}");
    }

    /// Let the step of main go on to its end.
    fn go(&mut self) {
        self.gate.write_all(b"go\n").unwrap();
    }

    /// Let the step of `task` go on to its end.
    fn go_task(&mut self, task: u64) {
        let at = TASKS.iter().position(|t| *t == task).unwrap();
        self.task_gates[at].write_all(b"go\n").unwrap();
    }

    /// The health of the process that came up as `id`, while no other takes requests.
    async fn health(&self, id: &Value) -> Value {
        let reply = self.ask("req.builder.health", 1, json!({})).await;
        let value = reply.value.unwrap();
        assert_eq!(value["id"], *id, "{value}");
        value
    }

    async fn passed(&mut self, id: &str) {
        let result = next(&mut self.results).await;
        assert_eq!(result["id"], id, "{result}");
        assert_eq!(result["status"], "pass", "{result}\n{}", self.log());
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    async fn ended(&self, mut daemon: Daemon) {
        let ended = tokio::task::spawn_blocking(move || daemon.0.wait().unwrap());
        let ended = ended.await.unwrap();
        assert!(ended.success(), "{ended}: {}", self.log());
    }
}

/// A roll: the new program starts beside the old one, which then gets the stop signal.
#[tokio::test]
async fn a_sigterm_lets_the_running_build_finish_and_the_standby_runs_the_queued_one() {
    let mut site = Site::new().await;
    let (mut old, id) = site.start().await;
    assert!(!is_standby(&site.health(&id).await));
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;

    // A roll that is taken back ends the standby and leaves the old one alone.
    let (mut undone, _) = site.start().await;
    undone.says(STANDBY).await;
    sigterm(&undone);
    site.ended(undone).await;

    let (mut new, id) = site.start().await;
    new.says(STANDBY).await;
    // The old one still takes builds, and answers what the standby gives back.
    site.build(BUILDS[1]).await;
    sigterm(&old);
    old.says(FREE).await;
    new.says(TAKES).await;
    // The new one has started, and reads what the build of the old one has written so far.
    site.log_of(BUILDS[0]).await;
    assert!(!is_standby(&site.health(&id).await));
    // The host has one place, and the old one's build has it.
    let [runs, waits] = [site.row(BUILDS[0]).await, site.row(BUILDS[1]).await];
    assert_eq!(runs["status"], "running", "{runs}");
    assert_eq!(waits["status"], "queued", "{waits}");
    site.go();
    site.ended(old).await;
    site.passed(BUILDS[0]).await;

    site.running(BUILDS[1]).await;
    site.log_of(BUILDS[0]).await;
    site.go();
    site.passed(BUILDS[1]).await;
    // The signal is no order to a later builder.
    let control = site.operator.doc_get("doc.builder.control.host-a").await;
    assert!(control.unwrap().is_none());
    sigterm(&new);
    site.ended(new).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_restart_keeps_the_record_of_a_real_tree_listing_without_exit_proof() {
    let mut site = Site::new().await;
    let hold = site.root.join("hold-list");
    fs::write(&hold, "").unwrap();
    let (mut old, _) = site.start().await;

    let mut nonce = String::new();
    site.reached.0.read_line(&mut nonce).await.unwrap();
    let nonce = nonce.trim();
    assert_eq!(nonce.len(), 32);
    let record = site
        .root
        .join("service/records")
        .join(format!("{nonce}.json"));
    let row: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(row["what"], "tree list");
    assert_eq!(row["owner"], old.0.id());
    assert_eq!(row["roots"], json!([]));
    assert!(!record.with_extension("out").exists());

    fs::remove_file(hold).unwrap();
    old.0.kill().unwrap();
    assert_eq!(old.0.wait().unwrap().signal(), Some(libc::SIGKILL));

    let (mut next, _) = site.start().await;
    next.says("a command whose cap is gone may still run").await;
    assert!(record.is_file());
    sigterm(&next);
    site.ended(next).await;
}

/// A roll that is taken back kills the new program, and not what its cap runs.
#[tokio::test]
async fn a_start_after_a_kill_ends_the_command_that_was_left_before_the_next_build() {
    let mut site = Site::new().await;
    let (old, _) = site.start().await;
    let (mut new, _) = site.start().await;
    new.says(STANDBY).await;
    sigterm(&old);
    site.ended(old).await;
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;
    site.build(BUILDS[1]).await;
    new.0.kill().unwrap();
    let killed = new.0.wait().unwrap();
    assert_eq!(killed.signal(), Some(libc::SIGKILL));

    // The step itself fails if the one before it still runs.
    let (last, _) = site.start().await;
    let lost = next(&mut site.results).await;
    assert_eq!(lost["id"], BUILDS[0], "{lost}");
    assert_eq!(lost["reason"], "builder restarted", "{lost}");
    site.running(BUILDS[1]).await;
    site.go();
    site.passed(BUILDS[1]).await;
    sigterm(&last);
    site.ended(last).await;
}

/// hgl-ai#4955: `end` reaches the build of the old one through the new one.
#[tokio::test]
async fn a_new_builder_builds_while_the_old_one_finishes_and_ends_its_build_when_asked() {
    let mut site = Site::with_places(2).await;
    let (mut old, _) = site.start().await;
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;
    let (new, _) = site.roll(&mut old).await;
    site.queue_task(BUILDS[1], TASKS[0]).await;
    site.running(BUILDS[1]).await;
    assert!(step_runs(&site.root));
    site.go_task(TASKS[0]);
    site.passed(BUILDS[1]).await;
    let row = site.row(BUILDS[0]).await;
    assert_eq!(row["status"], "running", "{row}");

    let end = json!({"way":"end","item":{"id":BUILDS[0]},"reason":"a test"});
    let end = site.ask("req.builder.override", 3, end).await;
    assert_eq!(end.state, State::Done, "{end:?}");
    assert_eq!(site.not_run(BUILDS[0]).await, "ended");
    assert!(!step_runs(&site.root));
    site.ended(old).await;
    let wish = format!("doc.builder.end.{}", BUILDS[0]);
    assert!(site.operator.doc_get(&wish).await.unwrap().is_none());
    sigterm(&new);
    site.ended(new).await;
}

/// The helper takes a roll back with SIGKILL while both builders run a build.
#[tokio::test]
async fn a_start_after_a_kill_leaves_the_build_of_the_old_builder_alone() {
    let mut site = Site::with_places(2).await;
    let (mut old, _) = site.start().await;
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;
    let (mut new, _) = site.roll(&mut old).await;
    site.queue_task(BUILDS[1], TASKS[0]).await;
    site.running(BUILDS[1]).await;
    new.0.kill().unwrap();
    new.0.wait().unwrap();

    let (last, _) = site.start().await;
    assert_eq!(site.not_run(BUILDS[1]).await, "builder restarted");
    assert!(!step_runs(&site.task_dir(TASKS[0])));
    assert!(step_runs(&site.root));
    site.go();
    site.passed(BUILDS[0]).await;
    site.ended(old).await;
    sigterm(&last);
    site.ended(last).await;
}

/// Its place is free again without a restart, and the build of the new one goes on.
#[tokio::test]
async fn a_kill_of_the_old_builder_frees_its_place_and_leaves_the_new_ones_build_alone() {
    let mut site = Site::with_places(2).await;
    let (mut old, _) = site.start().await;
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;
    let (new, _) = site.roll(&mut old).await;
    site.queue_task(BUILDS[1], TASKS[0]).await;
    site.running(BUILDS[1]).await;
    let roots = site.generation();
    old.0.kill().unwrap();
    old.0.wait().unwrap();

    assert_eq!(site.not_run(BUILDS[0]).await, "builder restarted");
    assert!(!step_runs(&site.root));
    // It needs the checkout and the place of the killed one's build.
    site.build(BUILDS[2]).await;
    site.running(BUILDS[2]).await;
    assert!(step_runs(&site.task_dir(TASKS[0])));
    assert_eq!(site.generation(), roots);
    site.go_task(TASKS[0]);
    site.passed(BUILDS[1]).await;
    site.go();
    site.passed(BUILDS[2]).await;
    sigterm(&new);
    site.ended(new).await;
}

/// A second roll while the first old builder still finishes: three processes.
#[tokio::test]
async fn the_builds_of_two_old_builders_count_against_the_places_of_the_third() {
    let mut site = Site::with_places(2).await;
    let (mut first, _) = site.start().await;
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;
    let (mut second, _) = site.roll(&mut first).await;
    site.queue_task(BUILDS[1], TASKS[0]).await;
    site.running(BUILDS[1]).await;
    let (third, _) = site.roll(&mut second).await;
    // Its checkout is free: only the places of the other two hold it back.
    site.queue_task(BUILDS[2], TASKS[1]).await;
    site.waits_for(BUILDS[2], "waits for one of the 2 places")
        .await;
    site.go();
    site.passed(BUILDS[0]).await;
    site.ended(first).await;
    site.running(BUILDS[2]).await;
    assert!(step_runs(&site.task_dir(TASKS[0])));
    site.go_task(TASKS[0]);
    site.passed(BUILDS[1]).await;
    site.ended(second).await;
    site.go_task(TASKS[1]);
    site.passed(BUILDS[2]).await;
    sigterm(&third);
    site.ended(third).await;
}
