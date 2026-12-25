//! The built `hgl-ai-builder` on a real hub, stopped by real signals (hgl-ai#4090). Git
//! is real. The tree and cap programs are fixtures.
//! Every wait is on an event. The step's own time limit ends one that hangs.
#![cfg(all(feature = "integration", target_os = "linux"))]
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Deliveries, Draft, Hub, Reply, State, UtcClock,
    hub::nats::NatsHub,
    testing::layout::{LaidOut, Layout},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write as _,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::unix::pipe,
};
#[path = "support/examples.rs"]
mod examples;

const BUILDS: [&str; 2] = ["20261219-090500-ab12cd", "20261219-090501-ab12cd"];
const STEP: &str = "hold";

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

/// One host whose builds have a step that says when it runs and waits for a word.
struct Site {
    _live: LaidOut,
    dir: tempfile::TempDir,
    root: PathBuf,
    head: String,
    /// Both ends of each, held open: the step reads a line of the one before it ends, and
    /// has written one to the other.
    gate: fs::File,
    reached: (BufReader<pipe::Receiver>, fs::File),
    operator: NatsHub,
    results: Deliveries,
    ups: Deliveries,
}

impl Site {
    async fn new() -> Self {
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
        let (place, reached) = fifo("reached");
        let reader = pipe::OpenOptions::new().open_receiver(place).unwrap();

        // Each step fails if the one before it still runs.
        let script = format!(
            "cd '{}' || exit 1\n\
             if [ -e pid ] && kill -0 \"$(cat pid)\" 2>/dev/null; then exit 1; fi\n\
             echo $$ >pid\necho up >reached\nread -r _ <gate\n",
            root.display()
        );
        fs::write(root.join("step"), script).unwrap();
        let src = root.join("src");
        let unit = src.join("units/demo");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("unit.toml"), "name='demo'\n").unwrap();
        fs::write(unit.join("tests.toml"), "").unwrap();
        let recipe = format!(
            "repo='demo'\nunit='demo'\n[[step]]\nname='{STEP}'\nrun=\"exec sh '{}/step'\"\n",
            root.display()
        );
        fs::write(unit.join("recipe.toml"), recipe).unwrap();
        git(&src, &["init", "-b", "main"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-m", "first"]);
        git(&src, &["remote", "add", "origin", "."]);
        git(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let head = git(&src, &["rev-parse", "HEAD"]);

        // The one checkout that tree gives.
        let support = Path::new("tests/support").canonicalize().unwrap();
        std::os::unix::fs::symlink(support.join("tree"), root.join("tree")).unwrap();
        let key = "host-a=demo";
        for (name, answer) in [
            ("list.json", json!([])),
            ("response.json", json!({"key":key,"dir":root})),
            ("free.json", json!({"key":key,"freed":true})),
        ] {
            fs::write(root.join(name), answer.to_string()).unwrap();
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
                 toolchain = 'example'\n",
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
            _live: live,
            dir,
            root,
            head,
            gate,
            reached: (BufReader::new(reader), reached),
            operator,
            results,
            ups,
        }
    }

    /// Start the program and wait until it is up. Its `id` tells it from others.
    async fn start(&mut self) -> (Daemon, Value) {
        let mut log = fs::OpenOptions::new();
        let log = log.create(true).append(true).open(self.root.join("log"));
        let cap = Path::new("tests/support/scope-cap").canonicalize().unwrap();
        let program = Command::new(program())
            .args(["builder", "serve"])
            .env("HGL_AI_HOST_FILE", self.root.join("settings.toml"))
            .env("HGL_AI_CAP", cap)
            .env_remove("HGL_AI_LOG")
            // A turn has them, and the program is to go to this test's hub (hgl-ai#4334).
            .env_remove("HGL_AI_RELAY")
            .env_remove("HGL_AI_NOTE_TOKEN")
            .stderr(log.unwrap())
            .spawn();
        let daemon = Daemon(program.unwrap());
        let up = next(&mut self.ups).await;
        assert_eq!(up["pid"], daemon.0.id(), "{}", self.log());
        (daemon, up["id"].clone())
    }

    /// The answer to a request, asked again while one that stops takes it with it.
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

    /// Let one step go on to its end.
    fn go(&mut self) {
        self.gate.write_all(b"go\n").unwrap();
    }

    /// The health of the process that came up as `id`: another can answer.
    async fn health(&self, id: &Value) -> Value {
        loop {
            let reply = self.ask("req.builder.health", 1, json!({})).await;
            let value = reply.value.unwrap();
            if value["id"] == *id {
                return value;
            }
        }
    }

    async fn passed(&mut self, id: &str) {
        let result = next(&mut self.results).await;
        assert_eq!(result["id"], id, "{result}");
        assert_eq!(result["status"], "pass", "{result}\n{}", self.log());
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join("log")).unwrap()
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
    let (old, id) = site.start().await;
    assert!(!is_standby(&site.health(&id).await));
    site.build(BUILDS[0]).await;
    site.running(BUILDS[0]).await;

    // A roll that is taken back ends the standby and leaves the old one alone.
    let (undone, id) = site.start().await;
    assert!(is_standby(&site.health(&id).await));
    sigterm(&undone);
    site.ended(undone).await;

    let (new, id) = site.start().await;
    assert!(is_standby(&site.health(&id).await));
    // The old one still takes builds, and answers what the standby gives back.
    site.build(BUILDS[1]).await;
    sigterm(&old);
    // Only the standby answers once the old one has stopped its service.
    assert!(is_standby(&site.health(&id).await));
    let row = site.row(BUILDS[1]).await;
    assert_eq!(row["status"], "queued", "{row}");
    site.go();
    site.ended(old).await;
    site.passed(BUILDS[0]).await;

    site.running(BUILDS[1]).await;
    // Answered only by a builder that has started.
    let log = json!({"id":BUILDS[0],"step":STEP});
    let log = site.ask("req.builder.log", 1, log).await;
    assert_eq!(log.state, State::Done, "{log:?}");
    assert!(!is_standby(&site.health(&id).await));
    site.go();
    site.passed(BUILDS[1]).await;
    // The signal is no order to a later builder.
    let control = site.operator.doc_get("doc.builder.control.host-a").await;
    assert!(control.unwrap().is_none());
    sigterm(&new);
    site.ended(new).await;
}

/// A roll that is taken back kills the new program, and not what its cap runs.
#[tokio::test]
async fn a_start_after_a_kill_ends_the_command_that_was_left_before_the_next_build() {
    let mut site = Site::new().await;
    let (old, _) = site.start().await;
    let (mut new, id) = site.start().await;
    assert!(is_standby(&site.health(&id).await));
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
