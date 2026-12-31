//! A roll of the built program: two on one webhook address (hgl-ai#7291).
use super::*;
use tokio::process::Child;

const DATE: &str = "2026-12-18T17:00:00Z";

/// A repository with the open issue 12, whose comments 4 to 6 the webhooks tell of.
fn forge() -> Router {
    let comment = |id: u64| {
        let row = json!({"id":id,"body":"one","updated_at":DATE}).to_string();
        get(move || async move { row })
    };
    let comments = "/api/v1/repos/owner/demo/issues/comments";
    Router::new()
        .route(
            "/api/v1/repos/owner/demo",
            get(|| async { json!({"private":true,"internal":false}).to_string() }),
        )
        .route(
            "/api/v1/repos/owner/demo/issues/12",
            get(|| async { issue().to_string() }),
        )
        .route(&format!("{comments}/4"), comment(4))
        .route(&format!("{comments}/5"), comment(5))
        .route(&format!("{comments}/6"), comment(6))
        .fallback(|| async { ([("x-total-count", "0")], "[]") })
}

fn issue() -> Value {
    json!({"number":12,"state":"open","title":"First","body":"details","labels":[],
        "created_at":DATE,"updated_at":DATE})
}

/// As a service manager does. The program then ends without an error.
async fn stop(mut child: Child) {
    let pid = child.id().unwrap().try_into().unwrap();
    // SAFETY: the child is not waited for yet, so the ID is its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let ended = child.wait().await.unwrap();
    assert!(ended.success(), "{ended:?}");
}

#[tokio::test]
async fn a_second_program_stands_by_and_takes_the_webhooks_once_the_first_one_ends() {
    let layout = Layout::from_files(include!(concat!(env!("OUT_DIR"), "/layout.rs"))).unwrap();
    let hub = LaidOut::start(&layout, &["forge", "state"]).await;
    let reader = hub.connect("state", Arc::new(UtcClock)).await.unwrap();
    let all = ["evt.forge.>".to_owned()];
    let mut events = reader.consume("observe", &all).await.unwrap();
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", api.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(api, forge()).await.unwrap() });
    let hook = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", hook.local_addr().unwrap());
    drop(hook);

    let dir = tempfile::tempdir().unwrap();
    let private = |name: &str, text: &str| private(dir.path(), name, text);
    let settings = json!({"forge":{
        "hub":{"url":hub.url(),"credential":private("key",&hub.credential("forge").render())},
        "url":url,"api_base":base,"owner":"owner","repositories":["demo"],"main_branch":"main",
        "review_bot":"advisory","events":["issue_comment"],
        "find":{"dir":dir.path().join("copy"),"pace_ms":1},
        "token_file":private("token","fixture"),"secret_file":private("sign",SECRET)
    }});
    let config = private("host.toml", &toml::to_string(&settings).unwrap());
    let start = || {
        let mut program = Command::new(program());
        let program = program.env("HGL_AI_HOST_FILE", &config).kill_on_drop(true);
        program.spawn().unwrap()
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let commented = async |id: u64, events: &mut Deliveries| {
        let told = json!({"repository":{"full_name":"owner/demo"},"action":"created",
            "issue":issue(),"comment":{"id":id,"body":"one"}});
        assert_eq!(post(&client, &url, "issue_comment", told, true).await, 204);
        assert_eq!(next(events, "comment").await.body["comment"], id);
    };

    let first = start();
    next(&mut events, "up").await;
    // One that is stopped as a standby costs the first one nothing.
    let stopped = start();
    let up = next(&mut events, "up").await;
    assert_eq!(up.body["pid"], stopped.id().unwrap());
    stop(stopped).await;
    commented(4, &mut events).await;

    let second = start();
    let up = next(&mut events, "up").await;
    assert_eq!(up.body["pid"], second.id().unwrap());
    commented(5, &mut events).await;
    stop(first).await;
    // It comes up again once it serves.
    let up = next(&mut events, "up").await;
    assert_eq!(up.body["pid"], second.id().unwrap());
    commented(6, &mut events).await;
    stop(second).await;
    server.abort();
}
