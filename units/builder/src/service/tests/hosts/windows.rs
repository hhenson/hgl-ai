//! The Windows artifact builder beside a Unix one, on one hub (hgl-ai#6346).
use super::*;
use crate::windows_hub::{self, Backend};

const WINDOWS: &str = "host-w";
const HEALTH: &str = "req.builder.health";
const PACK: &str = "artifacts/pack/tests.toml";

#[derive(Clone)]
struct Pack(std::path::PathBuf);

impl Backend for Pack {
    fn build(&self, id: &str, head: &str, repo: &str, unit: &str) -> Result<Value> {
        Ok(
            json!({"id":id,"head":head,"verified":true,"version":head,"status":"pass",
            "recipe":{"repo":repo,"unit":unit,"rev":1},
            "steps":[{"name":"pack","status":"pass","log":"step-0.log","artifacts":[PACK]}]}),
        )
    }
    fn read(&self, _: &Value, path: &str) -> Result<fs::File> {
        let name = if path == PACK { "pack" } else { "log" };
        Ok(fs::File::open(self.0.join(name))?)
    }
}

async fn windows(memory: &MemoryHub, root: &Path) -> (Running, windows_hub::Worker) {
    let h: Bus = Arc::new(memory.connect(&format!("builder.{WINDOWS}")));
    let now = h.clock().now();
    windows_hub::start(
        h,
        WINDOWS,
        "demo",
        "demo",
        Pack(root.to_owned()),
        now,
        crate::waits::Live::default(),
    )
    .await
    .unwrap()
}

/// A Linux build that names no host arrives while only the Windows builder is up. In each
/// phase it stays at the hub, and the Linux builder gives its one answer.
#[tokio::test(start_paused = true)]
async fn windows_leaves_a_shared_linux_build_to_the_unix_builder() {
    for phase in ["standby", "active", "changing over"] {
        let (memory, _) = fleet();
        memory.only(HEALTH, &["operator"]);
        let dir = tempfile::tempdir().unwrap();
        let linux = Site::new(&memory, LINUX).await;
        let mut running = vec![windows(&memory, dir.path()).await];
        if phase != "standby" {
            running[0].1.activate();
        }
        if phase == "changing over" {
            // The old one drains, and its successor is up beside it.
            running[0].1.handover()();
            running.push(windows(&memory, dir.path()).await);
        }
        let bridge = memory.connect("bridge.host-b");
        let operator = memory.connect("operator");
        let until = bridge.clock().now() + chrono::Duration::seconds(30);
        let shared = bridge.request(ready(FIRST), until);
        tokio::pin!(shared);
        // Asked later, and answered: the Windows builder has read past the shared one.
        let health = Draft::new(HEALTH, json!({})).host(WINDOWS);
        let health = tokio::select! {
            biased;
            r = &mut shared => panic!("{phase}: taken by the Windows builder: {r:?}"),
            r = operator.request(health, until) => reply(r),
        };
        assert_eq!(health.env.sender, "builder.host-w", "{phase}");

        let service = linux.serve().await;
        let answer = reply(shared.await);
        assert_eq!(answer.env.sender, "builder.host-a", "{phase}");
        assert_eq!(answer.body["state"], "accepted", "{phase}: {}", answer.body);
        assert_eq!(answer.body["value"]["id"], FIRST);
        let answers = memory.replies().into_iter();
        assert_eq!(
            answers.filter(|(_, m)| m.body["id"] == "original").count(),
            1,
            "{phase}"
        );
        // No Windows instance ever had the claim on it.
        let route = "doc.builder.request-host.req.builder.run.original";
        let writes = memory.writes();
        let routes: Vec<_> = writes.iter().filter(|w| w.name == route).collect();
        assert!(!routes.is_empty(), "{phase}");
        assert!(
            routes.iter().all(|w| w.value["host"] == LINUX),
            "{phase}: {routes:?}"
        );
        for (windows, _) in &running {
            let did = windows.status();
            assert!(did.passed.is_empty() && did.deferred.is_empty(), "{did:?}");
            assert!(!did.answered.iter().any(|id| id == "original"), "{did:?}");
        }
        service.stop().await.unwrap();
        for (windows, _worker) in running {
            windows.stop().await.unwrap();
        }
        linux.worker.quiesce();
        linux.worker.drained().await;
    }
}

/// The controls: what names the Windows builder is still its own beside a Unix one.
#[tokio::test(start_paused = true)]
async fn named_windows_builds_and_reads_work_beside_the_unix_builder() {
    let (memory, _) = fleet();
    memory.only(HEALTH, &["operator"]);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("pack"), "pack").unwrap();
    fs::write(dir.path().join("log"), "log").unwrap();
    let linux = Site::new(&memory, LINUX).await;
    let service = linux.serve().await;
    let (windows, worker) = windows(&memory, dir.path()).await;
    worker.activate();
    let task = tokio::spawn(worker.run());
    let operator = memory.connect("operator");
    let until = operator.clock().now() + chrono::Duration::seconds(30);
    let ask = async |kind: &str, v: u32, body: Value| {
        let draft = Draft::new(kind, body).v(v).host(WINDOWS);
        let answer = reply(operator.request(draft, until).await);
        assert_eq!(answer.env.sender, "builder.host-w", "{kind}");
        answer.body
    };
    let build = json!({"id":FIRST,"head":"a".repeat(40),"repo":"demo","unit":"demo",
        "purpose":"artifact","platform":"windows","arch":"x86_64"});
    let accepted = ask("req.builder.run", 2, build).await;
    assert_eq!(accepted["state"], "accepted", "{accepted}");
    memory
        .until(|m| m.stored().iter().any(|s| s.subject == "evt.builder.built"))
        .await;
    assert_eq!(ask(HEALTH, 1, json!({})).await["state"], "done");
    for (kind, body, text) in [
        ("req.builder.log", json!({"id":FIRST,"bytes":"0-9"}), "log"),
        (
            "req.builder.artifact",
            json!({"id":FIRST,"step":PACK,"bytes":"0-9"}),
            "pack",
        ),
    ] {
        let got = ask(kind, 1, body).await;
        assert_eq!(got["state"], "done", "{got}");
        assert_eq!(got["value"]["data"], STANDARD.encode(text));
    }
    let row = get(linux.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["host"], WINDOWS);
    windows.stop().await.unwrap();
    task.await.unwrap().unwrap();
    service.stop().await.unwrap();
    linux.worker.quiesce();
    linux.worker.drained().await;
}
