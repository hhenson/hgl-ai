//! A roll of the built program: two on one webhook address (hgl-ai#7291).
use super::*;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Notify;

const DATE: &str = "2026-12-18T17:00:00Z";

/// A repository with the open issue 12, whose comments 4 to 7 the webhooks tell of. The
/// answer for comment 6 waits: `asked` is told of the question, and `answer` lets it go.
fn forge(asked: Arc<Notify>, answer: Arc<Notify>) -> Router {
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
        .route(
            &format!("{comments}/6"),
            get(move || async move {
                asked.notify_one();
                answer.notified().await;
                json!({"id":6,"body":"one","updated_at":DATE}).to_string()
            }),
        )
        .route(&format!("{comments}/7"), comment(7))
        .fallback(|| async { ([("x-total-count", "0")], "[]") })
}

fn issue() -> Value {
    json!({"number":12,"state":"open","title":"First","body":"details","labels":[],
        "created_at":DATE,"updated_at":DATE})
}

/// SIGTERM, as a service manager sends it.
fn term(pid: u32) {
    let pid = pid.try_into().unwrap();
    // SAFETY: the caller has yet to see the end of this child, so the ID is its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
}

/// The program ends without an error.
async fn stop(mut child: Child) {
    term(child.id().unwrap());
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
    let (asked, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let router = forge(asked.clone(), answer.clone());
    let server = tokio::spawn(async move { axum::serve(api, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let (config, url) = host_file(&hub, dir.path(), &base, &["issue_comment"], json!([]));
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let comment = |id: u64| {
        json!({"repository":{"full_name":"owner/demo"},"action":"created",
            "issue":issue(),"comment":{"id":id,"body":"one"}})
    };
    let told = async |id: u64| {
        let status = post(&client, &url, "issue_comment", comment(id), true).await;
        assert_eq!(status, 204);
    };
    let commented = async |id: u64, events: &mut Deliveries| {
        told(id).await;
        assert_eq!(next(events, "comment").await.body["comment"], id);
    };
    let up = async |child: &mut Child, events: &mut Deliveries| {
        let pid = child.id().unwrap();
        let up = beside(child, next(events, "up")).await;
        assert_eq!(up.body["pid"], pid);
    };

    let mut first = adaptor(&config);
    up(&mut first, &mut events).await;
    // One that is stopped as a standby costs the first one nothing.
    let mut stopped = adaptor(&config);
    up(&mut stopped, &mut events).await;
    stop(stopped).await;
    beside(&mut first, commented(4, &mut events)).await;

    let mut second = adaptor(&config);
    up(&mut second, &mut events).await;
    beside(&mut first, commented(5, &mut events)).await;
    // The first one is stopped while it answers a webhook. It still does, and refuses a new
    // one at once. Only then the second one has the address.
    let mut log = BufReader::new(first.stderr.take().unwrap()).lines();
    let pid = first.id().unwrap();
    let ending = async {
        asked.notified().await;
        term(pid);
        loop {
            let line = log.next_line().await.unwrap();
            let line = line.expect("the program ended before it drained");
            if line.contains("those that run are answered") {
                break;
            }
        }
        // By a connection of its own, as from another sender.
        let other = reqwest::Client::new();
        let refused = post(&other, &url, "issue_comment", comment(7), true).await;
        assert_eq!(refused, 503);
        answer.notify_one();
    };
    let story = async {
        tokio::join!(told(6), ending);
        assert_eq!(next(&mut events, "comment").await.body["comment"], 6);
    };
    let mut story = Box::pin(story);
    let ended = tokio::select! {
        biased;
        () = &mut story => first.wait().await,
        // Its answer can still be on the way here. Without one the story fails.
        ended = first.wait() => {
            assert!(ended.as_ref().unwrap().success(), "{ended:?}");
            story.as_mut().await;
            ended
        }
    };
    drop(story);
    assert!(ended.unwrap().success());
    // It comes up again once it serves.
    up(&mut second, &mut events).await;
    beside(&mut second, commented(7, &mut events)).await;
    stop(second).await;
    server.abort();
}
