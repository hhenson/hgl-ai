use super::*;
use futures::StreamExt as _;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Clock as _, ScriptedClock};
use serde_json::Value;

const COMMIT: &str = "1111111111111111111111111111111111111111";

fn evidence() -> (MemoryHub, ScriptedClock, HubEvidence) {
    let (hub, clock) = MemoryHub::scripted();
    let ask = Duration::from_secs(10);
    let evidence = HubEvidence::new(Arc::new(hub.connect("deploy")), "unit", "win", ask);
    (hub, clock, evidence)
}

fn up(host: &str, pid: u32, started: &str, id: &str) -> Value {
    json!({
        "running_version": "0.1.0", "boot": "20261217T000000Z", "host": host,
        "running_commit": COMMIT, "started_at": started, "id": id, "pid": pid,
    })
}

#[tokio::test(start_paused = true)]
async fn only_the_up_of_that_very_process_counts() {
    let (hub, clock, evidence) = evidence();
    let unit = hub.connect("unit");
    let say = async |body: Value| {
        unit.publish(Draft::new("evt.unit.up", body)).await.unwrap();
    };
    let process = Process {
        pid: 7,
        // The stamp of its `up` has no parts of a second.
        began: clock.now() + Duration::from_millis(900),
    };
    say(up("win", 7, "20261218T000000Z", "before the start")).await;
    let mut since = evidence.tail().await.unwrap();
    say(up("mac", 7, "20261218T000000Z", "of another host")).await;
    say(up("win", 8, "20261218T000000Z", "of another process")).await;
    say(up(
        "win",
        7,
        "20261217T235959Z",
        "of an older one with the ID",
    ))
    .await;
    say(json!({"pid": 7})).await;
    assert_eq!(evidence.up(&mut since, process).await.unwrap(), None);
    // What was read is not read again.
    assert_eq!(since, evidence.tail().await.unwrap());
    say(up("win", 7, "20261218T000000Z", "it")).await;
    say(up("win", 9, "20261218T000000Z", "of a later one")).await;
    let found = evidence.up(&mut since, process).await.unwrap().unwrap();
    assert_eq!(found.id, "it");
}

#[tokio::test(start_paused = true)]
async fn health_is_asked_of_this_host_and_no_answer_is_none() {
    let (hub, clock, evidence) = evidence();
    hub.only("req.unit.health", &["deploy"]);
    hub.unit("unit", "unit", true);
    let unit = hub.connect("unit.win");
    let mut requests = unit.requests("unit").await.unwrap();
    let mut next = async || {
        let given = requests.next().await.unwrap().unwrap();
        given.ack().await.unwrap();
        given.message.unwrap()
    };
    let answer = async {
        let request = next().await;
        assert_eq!(request.env.host.as_deref(), Some("win"));
        let value = json!({
            "version": "0.1.0", "id": "it", "running_commit": COMMIT,
            "checks": [{"name": "hub", "level": "warn"}, {"name": "disk", "level": "fail",
                "detail": "full"}],
        });
        let body = json!({"id": request.env.id, "state": "done", "value": value});
        unit.answer(&request, body).await.unwrap();
    };
    let (said, ()) = tokio::join!(evidence.health(Duration::MAX), answer);
    let said = said.unwrap().unwrap();
    assert_eq!(said.id.as_deref(), Some("it"));
    assert_eq!(said.running_commit.as_deref(), Some(COMMIT));
    assert_eq!(said.failing().unwrap(), "its check disk fails: full");
    let nonsense = async {
        let request = next().await;
        let body = json!({"id": request.env.id, "state": "refused", "reason": "late"});
        unit.answer(&request, body).await.unwrap();
    };
    let (said, ()) = tokio::join!(evidence.health(Duration::MAX), nonsense);
    assert!(said.unwrap().is_none());
    let late = async {
        next().await;
        clock.advance(chrono::Duration::seconds(10));
    };
    let (said, ()) = tokio::join!(evidence.health(Duration::MAX), late);
    assert!(said.unwrap().is_none());
    // No longer than the caller has.
    let sooner = async {
        next().await;
        clock.advance(chrono::Duration::seconds(3));
    };
    let (said, ()) = tokio::join!(evidence.health(Duration::from_secs(2)), sooner);
    assert!(said.unwrap().is_none());
}
