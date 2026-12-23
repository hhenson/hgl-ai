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
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

#[allow(dead_code)]
#[path = "support/examples.rs"]
mod examples;

/// A hang guard only. Every wait is on an event of the hub.
const GUARD: std::time::Duration = std::time::Duration::from_secs(180);

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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

/// Answer each read of an artifact from [`PACK`].
async fn serve_artifacts(hub: Arc<NatsHub>) {
    let mut taken = hub.requests("builder").await.unwrap();
    while let Some(delivery) = taken.next().await {
        let d = delivery.unwrap();
        let m = d.message.as_ref().unwrap();
        let path = m.body["step"].as_str().unwrap();
        let (_, text) = PACK.iter().find(|(name, _)| *name == path).unwrap();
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
    tokio::time::timeout(GUARD, async {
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
        fs::write(place("key"), live.credential("tester").render()).unwrap();
        fs::write(place("cap"), include_str!("support/cap")).unwrap();
        fs::set_permissions(place("cap"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            place("settings.toml"),
            format!(
                "[hub]\nurl = {:?}\ncredential = {:?}\n\
                 [tester]\nhost = \"test-a\"\nroot = {:?}\ncontracts = {root:?}\n",
                live.url(),
                place("key"),
                place("root"),
            ),
        )
        .unwrap();
        let builder = Arc::new(live.connect("builder", Arc::new(UtcClock)).await.unwrap());
        let serving = tokio::spawn(serve_artifacts(builder.clone()));
        let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
        let kinds = ["evt.tester.verdict", "evt.tester.not_run"].map(String::from);
        let mut results = operator.consume("results", &kinds).await.unwrap();
        let log = fs::File::create(place("log")).unwrap();
        let _daemon = Daemon(
            Command::new(program())
                .args(["test", "serve"])
                .env("HGL_AI_HOST_FILE", place("settings.toml"))
                .env("HGL_AI_CAP", place("cap"))
                .env_remove("HGL_AI_LOG")
                .stderr(log)
                .spawn()
                .unwrap(),
        );

        build(&builder, &event, &record, "20261219-090500-ab12cd").await;
        let run = passed(&mut results, "20261219-090500-ab12cd").await;

        let until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let again = Draft::new("req.tester.again", json!({"id":run}));
        let answer = operator.request(again, until).await.unwrap();
        let Answer::Reply(m) = answer else {
            panic!("no answer: {}", fs::read_to_string(place("log")).unwrap());
        };
        let (_, reply) = Reply::of(&m.body).unwrap();
        assert_eq!(reply.state, State::Refused);
        assert_eq!(reply.reason.as_deref(), Some("run is still in force"));
        // The host's log has it too: the program writes there while it serves.
        let log = fs::read_to_string(place("log")).unwrap();
        assert!(log.contains("refused"), "{log}");

        build(&builder, &event, &record, "20261219-090501-ab12cd").await;
        passed(&mut results, "20261219-090501-ab12cd").await;
        serving.abort();
    })
    .await
    .expect("the tester hangs");
}
