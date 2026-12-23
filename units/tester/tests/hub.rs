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

#[allow(dead_code)]
#[path = "support/examples.rs"]
mod examples;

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

/// The program as `identity` on `host`, with its files in `dir`. `more` is the
/// rest of its settings.
fn daemon(
    live: &LaidOut,
    identity: &str,
    host: &str,
    dir: &Path,
    contracts: &Path,
    more: &str,
) -> Daemon {
    let place = |name: &str| dir.join(name);
    fs::write(place("key"), live.credential(identity).render()).unwrap();
    fs::write(place("cap"), include_str!("support/cap")).unwrap();
    fs::set_permissions(place("cap"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        place("settings.toml"),
        format!(
            "[hub]\nurl = {:?}\ncredential = {:?}\n\
             [tester]\nhost = {host:?}\nroot = {:?}\ncontracts = {contracts:?}\n{more}",
            live.url(),
            place("key"),
            place("root"),
        ),
    )
    .unwrap();
    let log = fs::File::create(place("log")).unwrap();
    let program = Command::new(program())
        .args(["test", "serve"])
        .env("HGL_AI_HOST_FILE", place("settings.toml"))
        .env("HGL_AI_CAP", place("cap"))
        .env_remove("HGL_AI_LOG")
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
    let mut body = event["body"].clone();
    body["id"] = id.into();
    body["platform"] = std::env::consts::OS.into();
    body["arch"] = std::env::consts::ARCH.into();
    body["steps"] = json!([{"name":"pack","status":"pass","artifacts":PACK.map(|(name, _)| name)}]);
    let mut doc = body.clone();
    doc["asked"] = record["asked"].clone();
    hub.doc_create(&format!("doc.builder.build.{id}"), doc)
        .await
        .unwrap();
    let about: About = serde_json::from_value(event["env"]["about"].clone()).unwrap();
    let draft = Draft::new("evt.builder.built", body).about(about);
    hub.publish(draft.id(format!("built-{id}"))).await.unwrap();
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
        let _daemon = daemon(&live, "tester", "test-a", dir.path(), &root, "");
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
        assert_eq!(reply.reason.as_deref(), Some("run is still in force"));
        // The host's log has it too: the program writes there while it serves.
        let log = fs::read_to_string(&log).unwrap();
        assert!(log.contains("refused"), "{log}");

        build(&builder, &event, &record, "20261219-090501-ab12cd").await;
        passed(&mut results, "20261219-090501-ab12cd").await;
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
            daemon(&live, testers[i], host, dirs[i].path(), &root, &more)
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

/// hgl-ai#4091: the service manager stops the program while a test runs.
#[tokio::test]
async fn a_sigterm_lets_the_running_test_finish_and_then_ends_the_program() {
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
        // The packed test ends once this has a line. Open at both ends, so that
        // neither side waits for the other to open.
        let gate = dir.path().join("gate");
        let path = std::ffi::CString::new(gate.to_str().unwrap()).unwrap();
        // SAFETY: a valid path that ends in NUL.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut both = fs::OpenOptions::new();
        let mut line = both.read(true).write(true).open(&gate).unwrap();
        let mut pack = packed();
        pack[1].1 = format!(
            "#!/bin/sh\nread line <'{}'\necho 'test packed ... ok'\n",
            gate.display()
        );

        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone(), pack));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let mut results = operator
            .consume(
                "results",
                &["evt.tester.verdict", "evt.tester.not_run"].map(String::from),
            )
            .await
            .unwrap();
        let mut starts = operator
            .consume("starts", &["evt.tester.run".into()])
            .await
            .unwrap();
        let mut daemon = daemon(&live, "tester", "test-a", dir.path(), &root, "");

        let id = "20261219-090500-ab12cd";
        build(&builder, &event, &record, id).await;
        let started = starts.next().await.unwrap().unwrap();
        started.ack().await.unwrap();
        let run = started.message.as_ref().unwrap().body["run"].clone();
        let run = run.as_str().unwrap();
        let mut rows = operator
            .doc_watch(&format!("doc.tester.run.{run}"))
            .await
            .unwrap();
        while rows.next().await.unwrap().unwrap().value["steps"][0]["status"] != "running" {}

        let pid = libc::pid_t::try_from(daemon.0.id()).unwrap();
        // SAFETY: the test has not waited for this child, so the pid is its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        std::io::Write::write_all(&mut line, b"go\n").unwrap();
        let ended = tokio::task::spawn_blocking(move || daemon.0.wait().unwrap());
        let ended = ended.await.unwrap();
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(ended.success(), "{ended}: {log}");
        assert_eq!(passed(&mut results, id).await, run);
        serving.abort();
    })
    .await;
}
