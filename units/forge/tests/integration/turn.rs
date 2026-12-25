//! What a worker's turn asks of the adaptor by its bridge (hgl-ai#4448): the search of the
//! issues by the turn's relay, and a new issue. Then what a triage seat's asks
//! (hgl-ai#4550).
use super::*;
use axum::http::{StatusCode, Uri};
use hgl_ai_kit::{Answer, Draft, Seat, testing::relay::PlayedRelay};
use std::sync::Mutex;
use tokio::sync::Notify;

const DATE: &str = "2026-12-18T17:00:00Z";
const WRITER: u64 = 7;
const NEW: u64 = 13;

/// A public repository with the closed issue 11. It takes one new issue, which `made`
/// has as it was asked. `copied` is told once the adaptor's copy has issue 11.
fn forge(made: Arc<Mutex<Vec<Value>>>, copied: Arc<Notify>) -> Router {
    let row = |number: u64, title: &Value, body: &Value, state: &str, labels: Value| {
        json!({"id":number,"number":number,"title":title,"body":body,"state":state,
            "labels":labels,"comments":0,"user":{"id":WRITER},"created_at":DATE,"updated_at":DATE})
    };
    let old = row(
        11,
        &json!("Sign in"),
        &json!("The passkey page stays empty."),
        "closed",
        json!([]),
    );
    let shown = move |asked: &Value| {
        let labels = json!([{"id":5,"name":"unit:forge"}]);
        row(NEW, &asked["title"], &asked["body"], "open", labels)
    };
    let closed = old.to_string();
    let (listed, one) = (made.clone(), made.clone());
    Router::new()
        .route(
            "/api/v1/user",
            get(|| async { json!({"id":WRITER}).to_string() }),
        )
        .route(
            "/api/v1/repos/owner/demo",
            get(|| async {
                let owner = json!({"visibility":"public"});
                json!({"private":false,"internal":false,"owner":owner}).to_string()
            }),
        )
        .route(
            "/api/v1/repos/owner/demo/labels",
            get(|| async {
                let labels = json!([{"id":4,"name":"ready"},{"id":5,"name":"unit:forge"}]);
                ([("x-total-count", "2")], labels.to_string())
            }),
        )
        .route(
            "/api/v1/repos/owner/demo/issues",
            get(move |uri: Uri| async move {
                let query = uri.query().unwrap_or_default();
                let rows: Vec<Value> = if query.contains("type=issues") {
                    // The adaptor looks for what it made before.
                    listed.lock().unwrap().iter().map(shown).collect()
                } else if !query.contains("state=all") {
                    vec![]
                } else if query.contains("page=2") {
                    // The copy asks for this page once it has taken the first.
                    copied.notify_one();
                    return ([("x-total-count", "1".to_owned())], "[]".to_owned());
                } else {
                    vec![old]
                };
                (
                    [("x-total-count", rows.len().to_string())],
                    json!(rows).to_string(),
                )
            })
            .post(move |body: String| async move {
                let asked: Value = serde_json::from_str(&body).unwrap();
                let answer = shown(&asked).to_string();
                made.lock().unwrap().push(asked);
                (StatusCode::CREATED, answer)
            }),
        )
        .route(
            "/api/v1/repos/owner/demo/issues/11",
            get(move || async move { closed }),
        )
        .route(
            "/api/v1/repos/owner/demo/issues/13",
            get(move || async move {
                match one.lock().unwrap().first() {
                    Some(asked) => (StatusCode::OK, shown(asked).to_string()),
                    None => (StatusCode::NOT_FOUND, String::new()),
                }
            }),
        )
}

/// `hgl-ai issues ARGS --json` as a turn's run types it: the host file has no `[hub]`. The
/// role may send this request, and the bridge gives it this version.
async fn issues(
    bridge: Arc<dyn Hub>,
    host_file: &Path,
    (seat, role): (&str, &str),
    send: (&str, u32),
    args: &[&str],
) -> Value {
    let relay = PlayedRelay::serve(bridge, seat, role, &[send])
        .await
        .unwrap();
    let run = Command::new(program())
        .arg("issues")
        .args(args)
        .arg("--json")
        .env("HGL_AI_HOST_FILE", host_file)
        .envs(relay.env())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    // Beside the one result, a write tells its key.
    let told = String::from_utf8(run.stderr).unwrap();
    assert_eq!(
        told.contains("--key "),
        send.0 == "req.forge.write",
        "{told}"
    );
    // It went by the relay, and once.
    let sent = relay.exchanges();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["request"]["send"]["kind"], send.0);
    serde_json::from_slice(&run.stdout).unwrap()
}

async fn find(bridge: Arc<dyn Hub>, host_file: &Path) {
    let worker = ("impl-99", "implementor");
    let send = ("req.forge.find", 1);
    let found = issues(bridge, host_file, worker, send, &["find", "passkey"]).await;
    let issues = found["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{found}");
    assert_eq!(issues[0]["repo"], "demo");
    assert_eq!(issues[0]["issue"], 11);
    assert_eq!(issues[0]["title"], "Sign in");
    assert_eq!(issues[0]["state"], "closed");
    let hit = issues[0]["hits"][0]["hit"].as_str().unwrap();
    assert!(hit.contains("passkey"), "{found}");
    assert!(found.get("withheld").is_none(), "{found}");
}

/// A triage seat's turn lists the closed issues, reads one and closes it, which is done.
async fn triage(bridge: Arc<dyn Hub>, host_file: &Path, reason: &str) {
    let run = async |send, args: &[&str]| {
        issues(bridge.clone(), host_file, ("triage", "triage"), send, args).await
    };
    let send = ("req.forge.find", 2);
    let list = run(send, &["list", "--repo", "demo", "--closed"]).await;
    assert_eq!(list["issues"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["issues"][0]["issue"], 11);
    assert_eq!(list["issues"][0]["labels"], json!([]));
    let shown = run(send, &["show", "demo#11"]).await;
    assert_eq!(
        shown["issue"]["texts"],
        json!([{"at":"20261218T170000Z","text":"The passkey page stays empty."}])
    );
    let send = ("req.forge.write", 3);
    let args = ["close", "demo#11", "--reason-file", reason, "--key", "t:11"];
    let closed = run(send, &args).await;
    let expected = json!({"op":"close_issue","key":"t:11","closed":false});
    assert_eq!(closed, expected);
}

/// The value of the answer to a new issue that the bridge asks for under the request `id`.
async fn create(bridge: &dyn Hub, id: &str) -> Value {
    let body = json!({"op":"create_issue","key":"impl-99:new-issue-1","repo":"demo",
        "title":"Follow up","body":"Seen on the way.","labels":["unit:forge"],
        "first_attempt":"2026-12-18T16:00:00Z"});
    let worker = Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue: 99,
    };
    let request = Draft::new("req.forge.write", body)
        .v(2)
        .id(id)
        .from_parts(worker, "implementor");
    let until = bridge.clock().now() + chrono::Duration::minutes(5);
    let Answer::Reply(reply) = bridge.request(request, until).await.unwrap() else {
        panic!("no reply to {id}");
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    reply.body["value"].clone()
}

#[tokio::test]
async fn a_turn_finds_an_issue_and_makes_a_new_one_once() {
    let layout = Layout::from_files(include!(concat!(env!("OUT_DIR"), "/layout.rs"))).unwrap();
    let hub = LaidOut::start(&layout, &["forge", "state", "bridge.host-a"]).await;
    let reader = hub.connect("state", Arc::new(UtcClock)).await.unwrap();
    let mut events = reader
        .consume("observe", &["evt.forge.>".into()])
        .await
        .unwrap();
    let bridge = hub.connect("bridge.host-a", Arc::new(UtcClock)).await;
    let bridge: Arc<dyn Hub> = Arc::new(bridge.unwrap());

    let (made, copied) = (Arc::<Mutex<Vec<Value>>>::default(), Arc::new(Notify::new()));
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", api.local_addr().unwrap());
    let router = forge(made.clone(), copied.clone());
    let server = tokio::spawn(async move { axum::serve(api, router).await.unwrap() });
    let hook = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", hook.local_addr().unwrap());
    drop(hook);

    let dir = tempfile::tempdir().unwrap();
    let private = |name: &str, text: &str| private(dir.path(), name, text);
    let settings = json!({"forge":{
        "hub":{"url":hub.url(),"credential":private("key",&hub.credential("forge").render())},
        "url":url,"api_base":base,"owner":"owner","repositories":["demo"],"main_branch":"main",
        "review_bot":"advisory","events":["issues"],
        "ready":[{"repo":"demo","writer_id":WRITER,"scope":[{"label":"ready","paths":["units/demo/"]}]}],
        "find":{"dir":dir.path().join("copy"),"pace_ms":1},
        "token_file":private("token","fixture"),"secret_file":private("sign",SECRET)
    }});
    let config = private("host.toml", &toml::to_string(&settings).unwrap());
    let caller = private("caller.toml", "[forge.find]\nanswer_wait_s = 60\n");
    let reason = private("reason.md", "It is done.");
    let mut child = Command::new(program())
        .env("HGL_AI_HOST_FILE", &config)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let story = async {
        next(&mut events, "up").await;
        copied.notified().await;
        find(bridge.clone(), &caller).await;
        triage(bridge.clone(), &caller, reason.to_str().unwrap()).await;

        let result = |created: bool| {
            json!({"op":"create_issue","key":"impl-99:new-issue-1","number":NEW,
                "created":created})
        };
        assert_eq!(create(&*bridge, "new-issue-1").await, result(true));
        // The same key and body in another request.
        assert_eq!(create(&*bridge, "new-issue-2").await, result(false));
        let asked = json!({"title":"Follow up","labels":[5],
            "body":"Seen on the way.\n\n<!-- hgl-ai-key:impl-99:new-issue-1 -->\n"});
        assert_eq!(*made.lock().unwrap(), [asked]);
    };
    tokio::select! {
        status = child.wait() => panic!("adaptor exited {status:?}"),
        () = story => {}
    }
    child.kill().await.unwrap();
    server.abort();
}
