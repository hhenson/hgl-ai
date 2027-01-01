//! The real `hgl-ai-tester` program on a real hub. The builder and cap are played.
#![cfg(all(feature = "integration", unix))]
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Delivery, Draft, Hub, Reply, State, UtcClock,
    hub::nats::NatsHub,
    testing::layout::{LaidOut, Layout},
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::unix::pipe,
};

#[allow(dead_code)]
#[path = "../tests/support/examples.rs"]
mod examples;
#[cfg(target_os = "linux")]
mod real_cap;

/// A hang guard only. Every wait is on an event of the hub.
const GUARD: std::time::Duration = std::time::Duration::from_secs(180);

async fn guarded(test: impl Future<Output = ()>) {
    let ended = tokio::time::timeout(GUARD, test).await;
    ended.expect("the tester hangs");
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the account of the tester has set and no step may see. A step has another `HOME`.
const NOT_PASSED_ON: [&str; 7] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "CARGO_HOME",
    "TESTER_TEST_NOT_NAMED",
];

/// The program as `identity` on `host`, with its files in `dir`. `more` is the
/// rest of its settings.
fn daemon(live: &LaidOut, identity: &str, host: &str, dir: &Path, more: &str) -> Daemon {
    daemon_of(&program(), live, identity, host, dir, more)
}

/// The same, with the program at a place of its own.
fn daemon_of(
    program: &Path,
    live: &LaidOut,
    identity: &str,
    host: &str,
    dir: &Path,
    more: &str,
) -> Daemon {
    let place = |name: &str| dir.join(name);
    fs::write(place("key"), live.credential(identity).render()).unwrap();
    // A tester that runs here already reads it.
    if !place("cap").exists() {
        fs::write(place("double"), include_str!("../tests/support/cap")).unwrap();
        // The tester starts cap with SIGTERM ignored. Cap then sets a handler of
        // its own, which a shell cannot.
        let env = match cfg!(target_os = "linux") {
            true => "env --default-signal=TERM",
            false => "",
        };
        let double = place("double");
        let cap = format!(
            "#!/bin/sh\nexec {env} /bin/sh '{}' \"$@\"\n",
            double.display()
        );
        fs::write(place("cap"), cap).unwrap();
        fs::set_permissions(place("cap"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        place("settings.toml"),
        format!(
            "[hub]\nurl = {:?}\ncredential = {:?}\n\
             [tester]\nhost = {host:?}\nroot = {:?}\n{more}",
            live.url(),
            place("key"),
            place("root"),
        ),
    )
    .unwrap();
    fs::create_dir_all(place("rustup/toolchains")).unwrap();
    let mut log = fs::OpenOptions::new();
    let log = log.create(true).append(true).open(place("log")).unwrap();
    let program = Command::new(program)
        .args(["test", "serve"])
        .env("HGL_AI_HOST_FILE", place("settings.toml"))
        .env("HGL_AI_CAP", place("cap"))
        .env_remove("HGL_AI_LOG")
        // A worker's run can have its turn's relay (hgl-ai#4334).
        .env_remove("HGL_AI_RELAY")
        .env_remove("HGL_AI_NOTE_TOKEN")
        .envs(NOT_PASSED_ON.map(|name| (name, place("account"))))
        .env("RUSTUP_HOME", place("rustup"))
        .stderr(log)
        .spawn();
    Daemon(program.unwrap())
}

/// The unit's program: in the pack's `bin/` where this test runs from its `tests/`.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-tester")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-tester").into()
    }
}

const PACK: [(&str, &str); 2] = [
    (
        "artifacts/pack/tests.toml",
        "repo=\"demo\"\nunit=\"builder\"\n[[step]]\nname=\"unit\"\nrun=\"tests/check\"\nparser=\"cargo\"\n",
    ),
    (
        "artifacts/pack/tests/check",
        "#!/bin/sh\necho 'test packed ... ok'\n",
    ),
];

/// Answer each read of an artifact from `pack`, which has the names of [`PACK`].
async fn serve_artifacts(hub: Arc<NatsHub>, pack: [(&str, String); 2]) {
    let mut taken = hub.requests("builder").await.unwrap();
    while let Some(delivery) = taken.next().await {
        let d = delivery.unwrap();
        let m = d.message.as_ref().unwrap();
        let path = m.body["step"].as_str().unwrap();
        let (_, text) = pack.iter().find(|(name, _)| *name == path).unwrap();
        let mode = if path.ends_with(".toml") {
            0o644
        } else {
            0o755
        };
        let data = STANDARD.encode(text);
        let reply = Reply::value(json!({"size":text.len(),"mode":mode,"data":data}));
        hub.answer(m, reply.body(&m.env.id)).await.unwrap();
        d.ack().await.unwrap();
    }
}

fn packed() -> [(&'static str, String); 2] {
    PACK.map(|(name, text)| (name, text.to_owned()))
}

/// A passing gate build `id`: its record, then its event.
async fn build(hub: &NatsHub, event: &Value, record: &Value, id: &str) {
    build_files(hub, event, record, id, &PACK.map(|(name, _)| name)).await;
}

async fn build_files(hub: &NatsHub, event: &Value, record: &Value, id: &str, files: &[&str]) {
    let mut body = event["body"].clone();
    body["id"] = id.into();
    body["platform"] = std::env::consts::OS.into();
    body["arch"] = std::env::consts::ARCH.into();
    body["steps"] = json!([{"name":"pack","status":"pass","artifacts":files}]);
    let mut doc = body.clone();
    doc["asked"] = record["asked"].clone();
    hub.doc_create(&format!("doc.builder.build.{id}"), doc)
        .await
        .unwrap();
    let about: About = serde_json::from_value(event["env"]["about"].clone()).unwrap();
    let draft = Draft::new("evt.builder.built", body).about(about);
    hub.publish(draft.id(format!("built-{id}"))).await.unwrap();
}

/// This process serves real files to the tester daemon over JetStream. A
/// request for even the first piece fails the test.
#[tokio::test]
async fn local_pack_crosses_processes_without_sending_bytes() {
    guarded(local_pack()).await;
}

async fn local_pack() {
    use std::{io::Write, os::unix::fs::MetadataExt};
    let contracts = examples::Examples::new();
    let [root] = contracts.roots();
    for unit in ["tester", "builder"] {
        examples::Examples::per_host(&root, unit, true);
    }
    let layout = Layout::read(&root).unwrap();
    let live = LaidOut::start(&layout, &["tester.host-a", "builder.host-a", "operator"]).await;
    let example = |path: &str| -> Value {
        serde_json::from_slice(&fs::read(root.join("builder").join(path)).unwrap()).unwrap()
    };
    let event = example("evt.builder.built.v1.examples/ok/gate-task.json");
    let record = example("doc.builder.build.v2.examples/ok/gate-pass-replaced.json");
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let id = "20261219-090500-ab6319";
    let base = source
        .path()
        .canonicalize()
        .unwrap()
        .join("artifacts")
        .join(id);
    fs::create_dir_all(base.join("pack/tests")).unwrap();
    let payload = base.join("pack/payload");
    let size = 640u64 << 20;
    {
        let mut file = fs::File::create_new(&payload).unwrap();
        let block = vec![0x31; 1 << 20];
        for _ in 0..(size >> 20) {
            file.write_all(&block).unwrap();
        }
    }
    fs::write(base.join("pack/tests.toml"), PACK[0].1).unwrap();
    let program = base.join("pack/tests/check");
    let script = format!(
        r#"#!/bin/sh
set -eu
test "$(wc -c < payload)" -eq {size}
echo changed > payload
echo 'test packed ... ok'
"#
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let builder = live
        .connect("builder.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let mut requests = builder.requests("builder").await.unwrap();
    let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let kinds = ["evt.tester.verdict", "evt.tester.not_run"].map(String::from);
    let mut results = operator.consume("results", &kinds).await.unwrap();
    let more = format!("builder_root = {:?}", source.path().canonicalize().unwrap());
    let _daemon = daemon(&live, "tester.host-a", "host-a", dir.path(), &more);
    let files = ["artifacts/pack/payload", PACK[0].0, PACK[1].0];
    build_files(&builder, &event, &record, id, &files).await;
    let start = std::time::Instant::now();
    for name in files {
        let d = requests.next().await.unwrap().unwrap();
        let m = d.message.as_ref().unwrap();
        assert_eq!(m.env.sender, "tester.host-a");
        assert_eq!(m.body["step"], name);
        assert_eq!(m.body["local"], true);
        let path = base.join(name.strip_prefix("artifacts/").unwrap());
        let meta = path.metadata().unwrap();
        let reply = Reply::value(json!({"size":meta.len(),"mode":meta.mode() & 0o777,
                "path":path,"dev":meta.dev(),"ino":meta.ino()}));
        builder.answer(m, reply.body(&m.env.id)).await.unwrap();
        d.ack().await.unwrap();
    }
    let run = tokio::select! {
        run = passed(&mut results,id) => run,
        _ = requests.next() => panic!("unexpected piece request")
    };
    eprintln!("640 MiB pack through verdict in {:?}", start.elapsed());
    assert_eq!(payload.metadata().unwrap().len(), size);
    let row = operator
        .doc_get(&format!("doc.tester.run.{run}"))
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(row.get("fetching").is_none());
}

/// The run of the build `id`, by the tester's next result.
async fn passed(
    results: &mut (impl StreamExt<Item = hgl_ai_kit::hub::Result<Delivery>> + Unpin),
    id: &str,
) -> String {
    let d = results.next().await.unwrap().unwrap();
    d.ack().await.unwrap();
    let m = d.message.as_ref().unwrap();
    assert_eq!(m.env.kind, "evt.tester.verdict", "{}", m.body);
    assert_eq!(m.body["status"], "pass", "{}", m.body);
    assert_eq!(m.body["build"], id);
    m.body["id"].as_str().unwrap().to_owned()
}

/// hgl-ai#3740: the program refused the request, logged that from a runtime thread
/// and never ran again.
#[tokio::test]
async fn again_of_a_passed_run_is_refused_and_the_next_build_is_tested() {
    guarded(async {
        let contracts = examples::Examples::new();
        let [root] = contracts.roots();
        let layout = Layout::read(&root).unwrap();
        let live = LaidOut::start(&layout, &["tester", "builder", "operator"]).await;
        let example = |path: &str| -> Value {
            serde_json::from_slice(&fs::read(root.join("builder").join(path)).unwrap()).unwrap()
        };
        let event = example("evt.builder.built.v1.examples/ok/gate-task.json");
        let record = example("doc.builder.build.v2.examples/ok/gate-pass-replaced.json");

        let dir = tempfile::tempdir().unwrap();
        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone(), packed()));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let kinds = ["evt.tester.verdict", "evt.tester.not_run"].map(String::from);
        let mut results = operator.consume("results", &kinds).await.unwrap();
        let _daemon = daemon(&live, "tester", "test-a", dir.path(), "");
        let log = dir.path().join("log");

        build(&builder, &event, &record, "20261219-090500-ab12cd").await;
        let run = passed(&mut results, "20261219-090500-ab12cd").await;

        let until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let again = Draft::new("req.tester.again", json!({"id":run}));
        let answer = operator.request(again, until).await.unwrap();
        let Answer::Reply(m) = answer else {
            panic!("no answer: {}", fs::read_to_string(&log).unwrap());
        };
        let (_, reply) = Reply::of(&m.body).unwrap();
        assert_eq!(reply.state, State::Refused);
        let why = reply.reason.unwrap();
        assert!(
            why.starts_with("run is still in force: `hgl-ai test"),
            "{why}"
        );
        // The host's log has it too: the program writes there while it serves.
        let log = fs::read_to_string(&log).unwrap();
        assert!(log.contains("refused"), "{log}");

        build(&builder, &event, &record, "20261219-090501-ab12cd").await;
        passed(&mut results, "20261219-090501-ab12cd").await;
        serving.abort();
    })
    .await;
}

/// hgl-ai#4342: without `HOME` the builder's tests failed, and the account's has sign-ins.
#[tokio::test]
async fn each_step_has_an_empty_home_of_its_own_and_no_variable_that_is_not_named() {
    guarded(async {
        let contracts = examples::Examples::new();
        let [root] = contracts.roots();
        let layout = Layout::read(&root).unwrap();
        let live = LaidOut::start(&layout, &["tester", "builder", "operator"]).await;
        let example = |path: &str| -> Value {
            serde_json::from_slice(&fs::read(root.join("builder").join(path)).unwrap()).unwrap()
        };
        let event = example("evt.builder.built.v1.examples/ok/gate-task.json");
        let record = example("doc.builder.build.v2.examples/ok/gate-pass-replaced.json");

        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap();
        fs::create_dir(at.join("account")).unwrap();
        let unset: String = NOT_PASSED_ON[1..]
            .iter()
            .map(|name| format!("test -z \"${{{name}+set}}\"\n"))
            .collect();
        // The double of cap lets a step write beside the tester's root.
        let check = format!(
            r#"#!/bin/sh
set -eu
{unset}test "$HOME" != "{at}/account"
test -z "$(ls -A "$HOME")"
: >"$HOME/mine"
test "$RUSTUP_HOME" = "{at}/rustup"
echo "$HOME" >>"{at}/homes"
echo "test $1 ... ok"
"#,
            at = at.display()
        );
        let mut recipe = "repo='demo'\nunit='builder'\n".to_owned();
        for (name, needs) in [("one", ""), ("two", ""), ("after", "'step:one'")] {
            recipe.push_str(&format!(
                "[[step]]\nname='{name}'\nrun='tests/check {name}'\nparser='cargo'\nneeds=[{needs}]\n"
            ));
        }
        let pack = [(PACK[0].0, recipe), (PACK[1].0, check)];

        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone(), pack));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let kinds = ["evt.tester.verdict", "evt.tester.not_run"].map(String::from);
        let mut results = operator.consume("results", &kinds).await.unwrap();
        let _daemon = daemon(&live, "tester", "test-a", &at, "");
        build(&builder, &event, &record, "20261219-090500-ab12cd").await;
        passed(&mut results, "20261219-090500-ab12cd").await;

        let homes = fs::read_to_string(at.join("homes")).unwrap();
        let homes: std::collections::BTreeSet<_> = homes.lines().map(Path::new).collect();
        assert_eq!(homes.len(), 3, "{homes:?}");
        for home in homes {
            assert!(home.starts_with(at.join("root")), "{home:?}");
            assert!(!home.exists(), "{home:?}");
        }
        serving.abort();
    })
    .await;
}

/// hgl-ai#2678: a tester on each of two hosts is given every build.
#[tokio::test]
async fn two_testers_test_each_build_once_and_answer_each_request_once() {
    guarded(async {
        let contracts = examples::Examples::new();
        let [root] = contracts.roots();
        examples::Examples::per_host(&root, "tester", true);
        let layout = Layout::read(&root).unwrap();
        let testers = ["tester.test-a", "tester.test-b"];
        let identities = [testers[0], testers[1], "builder", "operator"];
        let live = LaidOut::start(&layout, &identities).await;
        let example = |path: &str| -> Value {
            serde_json::from_slice(&fs::read(root.join("builder").join(path)).unwrap()).unwrap()
        };
        let event = example("evt.builder.built.v1.examples/ok/gate-task.json");
        let record = example("doc.builder.build.v2.examples/ok/gate-pass-replaced.json");

        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone(), packed()));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let kinds = ["evt.tester.verdict", "evt.tester.not_run", "evt.tester.up"];
        let mut results = operator.consume("results", &kinds.map(String::from)).await;
        let results = results.as_mut().unwrap();
        // One can run what the builder builds here. The other knows that.
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let [_a, _b] = [0, 1].map(|i| {
            let host = testers[i].strip_prefix("tester.").unwrap();
            let peer = testers[1 - i].strip_prefix("tester.").unwrap();
            let more = format!("[tester.peers.{peer}]\nplatform = {os:?}\narch = {arch:?}\n");
            daemon(&live, testers[i], host, dirs[i].path(), &more)
        });
        for _ in testers {
            let d = results.next().await.unwrap().unwrap();
            d.ack().await.unwrap();
            assert_eq!(d.message.as_ref().unwrap().env.kind, "evt.tester.up");
        }

        for n in 0..4 {
            let id = format!("20261219-09050{n}-ab12cd");
            build(&builder, &event, &record, &id).await;
            // A second result for a build would come before the next one's.
            let run = passed(results, &id).await;
            // Either may take the request. The run's own tester has the log.
            let until = chrono::Utc::now() + chrono::Duration::seconds(60);
            let log = json!({"id":run,"step":"unit"});
            let answer = operator
                .request(Draft::new("req.tester.log", log), until)
                .await;
            let Answer::Reply(m) = answer.unwrap() else {
                panic!("no answer")
            };
            let (_, reply) = Reply::of(&m.body).unwrap();
            assert_eq!(reply.state, State::Done, "{reply:?}");
            let row = operator.doc_get(&format!("doc.tester.run.{run}")).await;
            let host = row.unwrap().unwrap().value["host"].clone();
            assert_eq!(m.env.sender, format!("tester.{}", host.as_str().unwrap()));
        }
        assert_eq!(operator.doc_keys("doc.tester.run.").await.unwrap().len(), 4);
        serving.abort();
    })
    .await;
}

type Events = hgl_ai_kit::Deliveries;
/// Both ends, held open.
type Fifo<R> = (R, fs::File);

/// One host whose builds have a test that says when it runs and waits for a word.
struct Site {
    live: LaidOut,
    root: PathBuf,
    /// The contracts' files.
    _contracts: examples::Examples,
    dir: tempfile::TempDir,
    /// The test reads a line here before it ends, and has written one there.
    gate: Fifo<pipe::Receiver>,
    reached: Fifo<BufReader<pipe::Receiver>>,
    builder: Arc<NatsHub>,
    operator: NatsHub,
    results: Events,
    starts: Events,
    ups: Events,
    serving: tokio::task::JoinHandle<()>,
}
impl Drop for Site {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl Site {
    async fn new() -> Self {
        Self::with_steps(1).await
    }
    /// Each build's pack has so many steps, all of the one test program.
    async fn with_steps(steps: usize) -> Self {
        let contracts = examples::Examples::new();
        let [root] = contracts.roots();
        let layout = Layout::read(&root).unwrap();
        let live = LaidOut::start(&layout, &["tester", "builder", "operator"]).await;
        let dir = tempfile::tempdir().unwrap();
        let fifo = |name: &str| {
            let place = dir.path().join(name);
            let path = std::ffi::CString::new(place.to_str().unwrap()).unwrap();
            // SAFETY: a valid path that ends in NUL.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            // Open at both ends, so that neither side waits for the other to open.
            let end = pipe::OpenOptions::new().open_receiver(&place).unwrap();
            (
                end,
                fs::OpenOptions::new().write(true).open(&place).unwrap(),
            )
        };
        let (gate, reached) = (fifo("gate"), fifo("reached"));
        // Each test fails if the one before it still runs.
        let mut pack = packed();
        let step = pack[0].1.find("[[step]]").unwrap();
        let step = pack[0].1.split_off(step);
        for n in 0..steps {
            pack[0].1 += &step.replace("\"unit\"", &format!("\"unit{n}\""));
        }
        pack[1].1 = format!(
            "#!/bin/sh\ncd '{}' || exit 1\n\
             if [ -e pid ] && kill -0 \"$(cat pid)\"; then echo 'test packed ... FAILED'; exit 1; fi\n\
             echo $$ >pid\necho up >reached\nread line <gate\necho 'test packed ... ok'\n",
            dir.path().display()
        );
        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone(), pack));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let read = async |name, kinds: &[&str]| {
            let kinds: Vec<_> = kinds.iter().map(|k| k.to_string()).collect();
            operator.consume(name, &kinds).await.unwrap()
        };
        Self {
            results: read("results", &["evt.tester.verdict", "evt.tester.not_run"]).await,
            starts: read("starts", &["evt.tester.run"]).await,
            ups: read("ups", &["evt.tester.up"]).await,
            live,
            root,
            _contracts: contracts,
            dir,
            gate,
            reached: (BufReader::new(reached.0), reached.1),
            builder,
            operator,
            serving,
        }
    }
    /// Start the program and wait until it is up. Its `id` tells it from others.
    async fn start(&mut self) -> (Daemon, Value) {
        let dir = self.dir.path();
        let daemon = daemon(&self.live, "tester", "test-a", dir, "");
        (daemon, next(&mut self.ups).await["id"].clone())
    }
    async fn build(&self, id: &str) {
        let example = |path: &str| -> Value {
            let file = self.root.join("builder").join(path);
            serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
        };
        let event = example("evt.builder.built.v1.examples/ok/gate-task.json");
        let record = example("doc.builder.build.v2.examples/ok/gate-pass-replaced.json");
        build(&self.builder, &event, &record, id).await;
    }
    /// The next run, once its test program runs.
    async fn running(&mut self) -> String {
        // A run also says when it has ended.
        let run = loop {
            let event = next(&mut self.starts).await;
            if event["event"] == "started" {
                break event["run"].as_str().unwrap().to_owned();
            }
        };
        self.reached.0.read_line(&mut String::new()).await.unwrap();
        run
    }
    /// Let one test go on to its end.
    fn go(&mut self) {
        std::io::Write::write_all(&mut self.gate.1, b"go\n").unwrap();
    }
    /// The health of the process that came up as `id`, asked for as deploy does:
    /// another can answer, and one that stops can take a request with it.
    async fn health(&self, id: &Value) -> Value {
        loop {
            let until = chrono::Utc::now() + chrono::Duration::seconds(3);
            let ask = Draft::new("req.tester.health", json!({}));
            let Answer::Reply(m) = self.operator.request(ask, until).await.unwrap() else {
                continue;
            };
            let value = Reply::of(&m.body).unwrap().1.value.unwrap();
            if value["id"] == *id {
                return value;
            }
        }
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

async fn next(events: &mut Events) -> Value {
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

const BUILDS: [&str; 2] = ["20261219-090500-ab12cd", "20261219-090501-ab12cd"];

/// hgl-ai#6190: a roll replaces the program while a run of the old one still has steps to
/// start, and a way back that was cut off leaves none.
#[tokio::test]
async fn a_tester_whose_program_is_replaced_or_gone_starts_the_next_steps_of_its_run() {
    guarded(async {
        let mut site = Site::with_steps(3).await;
        let place = site.dir.path().join("installed");
        fs::copy(program(), &place).unwrap();
        let daemon = daemon_of(&place, &site.live, "tester", "test-a", site.dir.path(), "");
        next(&mut site.ups).await;
        for id in BUILDS {
            site.build(id).await;
            for step in 0..3 {
                let mut line = String::new();
                tokio::select! {
                    read = site.reached.0.read_line(&mut line) => assert_ne!(read.unwrap(), 0),
                    end = next(&mut site.results) => panic!("step {step} did not run: {end}"),
                }
                // While this step runs, so before the next one of this run starts.
                if id == BUILDS[0] && step == 0 {
                    let other = site.dir.path().join("other");
                    fs::write(&other, "#!/bin/sh\nexit 9\n").unwrap();
                    fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
                    fs::rename(&other, &place).unwrap();
                } else if id == BUILDS[0] && step == 1 {
                    fs::remove_file(&place).unwrap();
                }
                site.go();
            }
            passed(&mut site.results, id).await;
        }
        sigterm(&daemon);
        site.ended(daemon).await;
        let left = fs::read_dir(site.dir.path().join("root/program")).unwrap();
        assert_eq!(left.count(), 0, "it takes its copy with it");
    })
    .await;
}

/// hgl-ai#4091: the service manager stops the program while a test runs.
#[tokio::test]
async fn a_sigterm_lets_the_running_test_finish_and_then_ends_the_program() {
    guarded(async {
        let mut site = Site::new().await;
        let (daemon, _) = site.start().await;
        site.build(BUILDS[0]).await;
        let run = site.running().await;
        sigterm(&daemon);
        site.go();
        site.ended(daemon).await;
        assert_eq!(passed(&mut site.results, BUILDS[0]).await, run);
    })
    .await;
}

/// hgl-ai#4091: a roll while a test runs.
#[tokio::test]
async fn in_a_roll_the_old_tester_ends_its_test_and_the_new_one_runs_the_next() {
    guarded(async {
        let mut site = Site::new().await;
        let (old, id) = site.start().await;
        site.build(BUILDS[0]).await;
        let first = site.running().await;
        assert!(!is_standby(&site.health(&id).await));

        // A roll that is taken back ends the standby and leaves the old one alone.
        let (undone, id) = site.start().await;
        assert!(is_standby(&site.health(&id).await));
        sigterm(&undone);
        site.ended(undone).await;

        // On a Mac this path cannot be mounted automatically. The warning must
        // wait for takeover and the usable directory must still serve the run.
        let scratch = tempfile::tempdir().unwrap();
        let more = format!(
            "scratch = {:?}\nscratch_free_gib = 0\nscratch_memory_gib = 1\n",
            scratch.path()
        );
        let new = daemon(&site.live, "tester", "test-a", site.dir.path(), &more);
        let id = next(&mut site.ups).await["id"].clone();
        let has_scratch = |health: &Value| {
            health["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == "scratch")
        };
        let health = site.health(&id).await;
        assert!(is_standby(&health) && !has_scratch(&health));
        #[cfg(target_os = "macos")]
        assert!(!site.log().contains("cannot make scratch disk in memory"));
        // The old one still takes builds, and answers what the standby does not.
        site.build(BUILDS[1]).await;
        let mut rows = site
            .operator
            .doc_watch_all("doc.tester.run.")
            .await
            .unwrap();
        let second = loop {
            let row = rows.next().await.unwrap().unwrap().value;
            if row["build"] == BUILDS[1] {
                break row["id"].clone();
            }
        };
        let until = chrono::Utc::now() + chrono::Duration::seconds(120);
        let log = Draft::new("req.tester.log", json!({"id":first,"step":"unit"}));
        let log = site.operator.request(log, until).await.unwrap();
        assert!(matches!(log, Answer::Reply(_)));

        sigterm(&old);
        assert!(is_standby(&site.health(&id).await));
        let name = format!("doc.tester.run.{}", second.as_str().unwrap());
        let row = site.operator.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        site.go();
        site.ended(old).await;
        assert_eq!(passed(&mut site.results, BUILDS[0]).await, first);

        assert_eq!(site.running().await, second);
        let health = site.health(&id).await;
        assert!(!is_standby(&health) && has_scratch(&health));
        #[cfg(target_os = "macos")]
        assert!(site.log().contains("cannot make scratch disk in memory"));
        site.go();
        assert_eq!(passed(&mut site.results, BUILDS[1]).await, second);
        sigterm(&new);
        site.ended(new).await;
    })
    .await;
}

/// hgl-ai#4091: a roll that is taken back kills the new tester, but not its test.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_start_after_a_kill_ends_the_test_that_was_left_before_the_next_one() {
    guarded(async {
        let mut site = Site::new().await;
        let (old, _) = site.start().await;
        let (mut new, id) = site.start().await;
        assert!(is_standby(&site.health(&id).await));
        sigterm(&old);
        site.ended(old).await;
        site.build(BUILDS[0]).await;
        let cut = site.running().await;
        new.0.kill().unwrap();
        new.0.wait().unwrap();

        // The packed test itself fails if the one before it still runs.
        let (_last, _) = site.start().await;
        site.build(BUILDS[1]).await;
        let lost = next(&mut site.results).await;
        assert_eq!(
            (&lost["id"], &lost["build"]),
            (&json!(cut), &json!(BUILDS[0]))
        );
        site.running().await;
        site.go();
        passed(&mut site.results, BUILDS[1]).await;
    })
    .await;
}

/// hgl-ai#6635: the service, the real cap and the user's systemd. Its steps weigh as one
/// beside a builder's, and a change of the host file reaches the steps that run.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn all_steps_of_a_tester_share_one_weight_that_the_host_file_changes() {
    use hgl_ai_tester::exec::share::{SLICE_ENV, Share};
    use real_cap::{makes_scopes, real_cap, systemctl};
    use std::process::Stdio;
    use tokio::{
        io::AsyncWriteExt as _,
        net::{TcpListener, TcpStream},
    };

    let cap = real_cap();
    if !makes_scopes(&cap) {
        eprintln!("not run: cap makes no scopes for steps here");
        return;
    }
    /// The cgroup of the process, below the root of all.
    fn group(pid: &str) -> PathBuf {
        let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        text.trim().strip_prefix("0::").unwrap().into()
    }
    /// The next step that runs: it says its process, and ends once it is told to.
    async fn step(steps: &TcpListener) -> (BufReader<TcpStream>, String) {
        let mut step = BufReader::new(steps.accept().await.unwrap().0);
        let mut pid = String::new();
        step.read_line(&mut pid).await.unwrap();
        (step, pid.trim().to_owned())
    }
    /// Until the program has ended. A thread that waits for it would outlast the guard.
    async fn exited(daemon: &Daemon) {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        let pid = libc::pid_t::try_from(daemon.0.id()).unwrap();
        // SAFETY: the test has not waited for this child, so the pid is its own.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let interest = tokio::io::Interest::READABLE;
        // SAFETY: the `AsyncFd` owns the descriptor, which stays open until it is dropped.
        let fd = unsafe { tokio::io::unix::AsyncFd::register_with_interest(fd, interest) }.unwrap();
        let _ = fd.readable().await.unwrap();
    }
    guarded(async move {
        let contracts = examples::Examples::new();
        let [root] = contracts.roots();
        let layout = Layout::read(&root).unwrap();
        let live = LaidOut::start(&layout, &["tester", "builder", "operator"]).await;
        let example = |path: &str| -> Value {
            serde_json::from_slice(&fs::read(root.join("builder").join(path)).unwrap()).unwrap()
        };
        let event = example("evt.builder.built.v1.examples/ok/gate-task.json");
        let record = example("doc.builder.build.v2.examples/ok/gate-pass-replaced.json");

        let dir = tempfile::tempdir().unwrap();
        let place = |name: &str| dir.path().join(name);
        let script = |name: &str, text: String| {
            fs::write(place(name), text).unwrap();
            fs::set_permissions(place(name), fs::Permissions::from_mode(0o755)).unwrap();
        };
        // In the place of the double.
        script("cap", format!("#!/bin/sh\nexec '{cap}' cap \"$@\"\n"));
        // It logs each weight that it has set.
        let real = program();
        let logs = "NO_COLOR=1 HGL_AI_LOG=warn,hgl_ai_tester=info";
        script(
            "tester",
            format!("#!/bin/sh\n{logs} exec '{}' \"$@\"\n", real.display()),
        );
        let path = std::ffi::CString::new(place("log").to_str().unwrap()).unwrap();
        // SAFETY: a valid path that ends in NUL.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let log = pipe::OpenOptions::new()
            .open_receiver(place("log"))
            .unwrap();
        // Held open, so that the log goes on from one tester to the next.
        let _log = fs::OpenOptions::new()
            .write(true)
            .open(place("log"))
            .unwrap();
        let (tell, mut weights) = tokio::sync::mpsc::unbounded_channel();
        let reading = tokio::spawn(async move {
            let mut lines = BufReader::new(log).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                eprintln!("{line}");
                if line.contains("CPU weight of the steps") {
                    let _ = tell.send(line);
                }
            }
        });

        let steps = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = steps.local_addr().unwrap().port();
        let check = format!(
            "#!/bin/bash\nexec 3<>/dev/tcp/127.0.0.1/{port} || exit 1\necho $$ >&3\n\
             read -r -u 3 line\necho 'test packed ... ok'\n"
        );
        let mut recipe = "repo='demo'\nunit='builder'\n".to_owned();
        for name in ["one", "two"] {
            recipe.push_str(&format!(
                "[[step]]\nname='{name}'\nrun='tests/check'\nparser='cargo'\n\
                 cargo_group='{name}'\nparallel_safe=true\nmemcap_gb=1\n"
            ));
        }
        let pack = [(PACK[0].0, recipe), (PACK[1].0, check)];
        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone(), pack));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let kinds = ["evt.tester.verdict", "evt.tester.not_run"].map(String::from);
        let mut results = operator.consume("results", &kinds).await.unwrap();

        let share = Share::of(&place("root").join("records"), true);
        let slice = share.slice().unwrap();
        let weight = async || systemctl(&["show", "--property=CPUWeight", "--value", slice]).await;
        // The slice of all steps, from the cgroup of one.
        let common = |pid: &str| {
            let group = group(pid);
            let at = group.ancestors().find(|at| at.ends_with(slice));
            at.unwrap_or_else(|| panic!("{group:?} is not in {slice}"))
                .to_owned()
        };

        // A command of a builder, by the same cap, in a slice beside that of the steps.
        let beside = slice.replace("hgl_ai_tester_", "hgl_ai_builder_test_");
        let mut other = tokio::process::Command::new(&cap)
            .args([
                "cap",
                "64M",
                "--",
                "/bin/sh",
                "-c",
                "echo $$; read -r end; exit 0",
            ])
            .env("HGL_AI_STEP_POOLED", "1")
            .env(SLICE_ENV, &beside)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut other_pid = String::new();
        let mut said = BufReader::new(other.stdout.take().unwrap());
        said.read_line(&mut other_pid).await.unwrap();
        let other_slice = group(other_pid.trim()).parent().unwrap().to_owned();
        assert!(other_slice.ends_with(&beside), "{other_slice:?}");

        let settings = "cpu_weight = 100\nrules_retry_seconds = 1\n";
        let pool = "[tester.resources]\nconcurrency = 1\nstep_reserve_gib = 0\n";
        let more = format!("{settings}{pool}");
        let first = daemon_of(
            &place("tester"),
            &live,
            "tester",
            "test-a",
            dir.path(),
            &more,
        );
        let line = weights.recv().await.unwrap();
        assert!(line.contains("weight=100"), "{line}");
        build(&builder, &event, &record, BUILDS[0]).await;
        let (mut one, one_pid) = step(&steps).await;
        let both = common(&one_pid);
        assert_eq!(
            both.parent(),
            other_slice.parent(),
            "not beside the builder"
        );
        assert_eq!(weight().await, "100");
        let (mut two, two_pid) = step(&steps).await;
        assert_eq!(common(&two_pid), both);
        assert_ne!(
            group(&one_pid),
            group(&two_pid),
            "each has a scope of its own"
        );
        assert_eq!(weight().await, "100", "two weigh as one");

        // While both run.
        let text = fs::read_to_string(place("settings.toml")).unwrap();
        let text = text.replace("cpu_weight = 100", "cpu_weight = 40");
        fs::write(place("new"), text).unwrap();
        fs::rename(place("new"), place("settings.toml")).unwrap();
        let line = weights.recv().await.unwrap();
        assert!(line.contains("weight=40"), "{line}");
        assert_eq!(weight().await, "40");
        assert_eq!(
            (common(&one_pid), common(&two_pid)),
            (both.clone(), both.clone())
        );
        let kernel = |group: &Path| {
            let below = group.strip_prefix("/").unwrap();
            fs::read_to_string(Path::new("/sys/fs/cgroup").join(below).join("cpu.weight"))
        };
        // Where the user's systemd may use the CPU controller.
        match (kernel(&both), kernel(&other_slice)) {
            (Ok(steps), Ok(other)) => assert_eq!((steps.trim(), other.trim()), ("40", "100")),
            none => eprintln!("the kernel's weights are not compared: {none:?}"),
        }

        // The end of one leaves the other and the slice.
        one.write_all(b"go\n").await.unwrap();
        assert_eq!(one.read_line(&mut String::new()).await.unwrap(), 0);
        assert_eq!(common(&two_pid), both);
        two.write_all(b"go\n").await.unwrap();
        passed(&mut results, BUILDS[0]).await;
        sigterm(&first);
        exited(&first).await;
        let mut first = first;
        assert!(first.0.wait().unwrap().success());

        // Without a pool cap asks the host for room, and makes a slice of its own in there.
        let more = settings.replace("100", "60");
        let _second = daemon_of(
            &place("tester"),
            &live,
            "tester",
            "test-a",
            dir.path(),
            &more,
        );
        let line = weights.recv().await.unwrap();
        assert!(line.contains("weight=60"), "{line}");
        build(&builder, &event, &record, BUILDS[1]).await;
        for _ in 0..2 {
            let (mut step, pid) = step(&steps).await;
            assert_eq!(common(&pid), both);
            assert_eq!(weight().await, "60");
            step.write_all(b"go\n").await.unwrap();
        }
        passed(&mut results, BUILDS[1]).await;

        drop(other.stdin.take());
        assert!(other.wait().await.unwrap().success());
        systemctl(&["revert", slice]).await;
        serving.abort();
        reading.abort();
    })
    .await;
}
