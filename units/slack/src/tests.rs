use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Mutex;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use axum::{
    Json, Router,
    routing::{get, post},
};
use hgl_ai_kit::Clock as _;
use hgl_ai_kit::clock::{ScriptedClock, parse_stamp, utc_stamp};
use hgl_ai_kit::hub::memory::MemoryHub;
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_websockets::ServerBuilder;

use super::*;
use crate::digest::{Decision, Digest, Question, REPORT_DOC, Report};
use crate::model::{Answer, Choice, Priority, QOption};
use crate::settings::{APP_TOKEN_FILE, BOT_TOKEN_FILE};

#[path = "../tests/support/slack.rs"]
mod slack_fixture;

const GUARD: Duration = Duration::from_secs(10);

fn settings() -> Slack {
    Slack {
        team: "TQA".into(),
        channel: "CQA".into(),
        design_channel: Some("CDESIGN".into()),
        status_channel: None,
        user: "UOWNER".into(),
        handle: "The Owner".into(),
        api_base: Some("https://api.example.test".into()),
        permalink_origins: vec![".example.test".into()],
        console_url: Some("https://console.example.com".into()),
        timezone: OwnerTimeZone::default(),
        secret_dir: None,
        answer_seconds: None,
    }
}

fn reply(id: &str, parent: &str, ts: &str) -> Value {
    json!({
        "type":"events_api", "envelope_id":id,
        "payload":{"type":"event_callback", "team_id":"TQA",
            "event":{"type":"message", "channel_type":"group", "channel":"CQA",
                     "user":"UOWNER", "ts":ts, "thread_ts":parent, "text":"Close the question"}}
    })
}

fn refused() -> [(&'static str, Value); 13] {
    [
        ("/payload/team_id", json!("TOTHER")),
        ("/payload/event/channel", json!("COTHER")),
        ("/payload/event/channel_type", json!("channel")),
        ("/payload/event/user", json!("UOTHER")),
        ("/payload/event/user", json!("UQABOT")),
        ("/payload/event/user_team", json!("TOTHER")),
        ("/payload/event/source_team", json!("TOTHER")),
        ("/payload/event/bot_id", json!("BBOT")),
        ("/payload/event/app_id", json!("AOTHER")),
        ("/payload/event/subtype", json!("message_changed")),
        ("/payload/event/hidden", json!(true)),
        ("/payload/event/thread_ts", Value::Null),
        ("/payload/event/ts", json!("1720000000.000000")),
    ]
}

fn replace(mut envelope: Value, path: &str, value: Value) -> Value {
    let (parent, key) = path.rsplit_once('/').unwrap();
    envelope.pointer_mut(parent).unwrap()[key] = value;
    envelope
}

#[test]
fn only_the_allowlisted_human_private_thread_reply_is_accepted() {
    let cfg = settings();
    let bot = Bot {
        team_id: cfg.team.clone(),
        user_id: "UQABOT".into(),
        bot_id: "BQABOT".into(),
    };
    let good = reply("a", "1720000000.000000", "1720000001.000001");
    assert!(owner_reply(&serde_json::from_value(good.clone()).unwrap(), &cfg, &bot).is_some());
    for (path, value) in refused() {
        let bad = replace(good.clone(), path, value);
        assert!(
            owner_reply(&serde_json::from_value(bad).unwrap(), &cfg, &bot).is_none(),
            "{path}"
        );
    }
}

#[test]
fn private_owner_design_mentions_route_the_whole_conversation_to_the_architect() {
    let cfg = settings();
    let bot = Bot {
        team_id: cfg.team.clone(),
        user_id: "UBOT".into(),
        bot_id: "BBOT".into(),
    };
    let good = json!({
        "type": "events_api",
        "payload": {"type": "event_callback", "team_id": "TQA", "event": {
            "type": "app_mention", "channel": "CDESIGN", "user": "UOWNER",
            "ts": "1720000000.123456", "text": "<@UBOT> Storage design\nCompare <formats> & costs"
        }}
    });
    let parse =
        |env: Value, cfg: &Slack| owner_topic(&serde_json::from_value(env).unwrap(), cfg, &bot);
    let topic = parse(good.clone(), &cfg).unwrap();
    assert_eq!(topic.title, "Storage design");
    assert_eq!(topic.body, "Compare <formats> & costs");
    assert_eq!(topic.seat.as_deref(), Some("architect"));
    assert_eq!(topic.channel, "CDESIGN");

    let legacy = Slack {
        design_channel: None,
        ..cfg.clone()
    };
    assert!(parse(good.clone(), &legacy).is_none());
    let qa = parse(
        replace(good.clone(), "/payload/event/channel", json!("CQA")),
        &cfg,
    )
    .unwrap();
    assert_eq!(qa.seat, None);
    for (path, value) in [
        ("/payload/team_id", json!("TOTHER")),
        ("/payload/event/source_team", json!("TOTHER")),
        ("/payload/event/user", json!("UOTHER")),
        ("/payload/event/user", json!("UBOT")),
        ("/payload/event/bot_profile", json!({})),
        ("/payload/event/bot_id", json!("BBOT")),
        ("/payload/event/channel", json!("CSTATUS")),
        ("/payload/event/channel_type", json!("channel")),
        ("/payload/event/type", json!("message")),
        ("/payload/event/thread_ts", json!("1720000000.100000")),
        ("/payload/event/text", json!("<@OTHER> a topic")),
        (
            "/payload/event/text",
            json!(format!("<@UBOT> {}", "x".repeat(201))),
        ),
        (
            "/payload/event/text",
            json!(format!("<@UBOT> Title\n{}", "x".repeat(SLACK_TEXT_LIMIT))),
        ),
    ] {
        assert!(
            parse(replace(good.clone(), path, value), &cfg).is_none(),
            "{path}"
        );
    }
}

#[test]
fn token_file_must_be_private_regular_and_owned_by_the_reader() {
    let dir = tempfile::tempdir().unwrap();
    let bot = dir.path().join(BOT_TOKEN_FILE);
    std::fs::write(&bot, "xoxb-test-only\n").unwrap();
    std::fs::set_permissions(&bot, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(secret(dir.path(), BOT_TOKEN_FILE, "xoxb-").is_err());
    std::fs::set_permissions(&bot, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        secret(dir.path(), BOT_TOKEN_FILE, "xoxb-").unwrap(),
        "xoxb-test-only"
    );
    std::os::unix::fs::symlink(&bot, dir.path().join(APP_TOKEN_FILE)).unwrap();
    assert!(secret(dir.path(), APP_TOKEN_FILE, "xoxb-").is_err());
}

/// Stand-in for unit `owner` on `MemoryHub`, handling `req.owner.answer` v2 and updating
/// `doc.owner.thread.*` so Slack's contract behavior is exercised end-to-end in unit tests.
struct FakeOwner {
    hub: Arc<dyn Hub>,
    task: JoinHandle<()>,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl FakeOwner {
    fn start(mem: &MemoryHub) -> Self {
        let hub: Arc<dyn Hub> = Arc::new(mem.connect("owner"));
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let owner_hub = hub.clone();
        let owner_seen = seen.clone();
        let task = tokio::spawn(async move {
            let mut reqs = owner_hub.requests("owner").await.unwrap();
            let mut answered: HashMap<String, Value> = HashMap::new();
            while let Some(delivery) = reqs.next().await {
                let delivery = delivery.unwrap();
                let msg = delivery.message.as_ref().unwrap();
                if let Some(prev) = answered.get(&msg.env.id) {
                    owner_hub.answer(msg, prev.clone()).await.unwrap();
                    delivery.ack().await.unwrap();
                    continue;
                }
                owner_seen.lock().unwrap().push(msg.body.clone());
                let reply = handle_owner_request(owner_hub.as_ref(), msg).await;
                answered.insert(msg.env.id.clone(), reply.clone());
                owner_hub.answer(msg, reply).await.unwrap();
                delivery.ack().await.unwrap();
            }
        });
        Self { hub, task, seen }
    }

    fn requests(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }

    async fn put_thread(&self, thread: &Thread) {
        let name = format!("{THREAD_PREFIX}{}", thread.id);
        let value = serde_json::to_value(thread).unwrap();
        match self.hub.doc_get(&name).await.unwrap() {
            Some(doc) => {
                self.hub
                    .doc_update(&name, value, doc.revision)
                    .await
                    .unwrap();
            }
            None => {
                self.hub.doc_create(&name, value).await.unwrap();
            }
        }
    }

    async fn get_thread(&self, id: &str) -> Option<Thread> {
        let doc = self
            .hub
            .doc_get(&format!("{THREAD_PREFIX}{id}"))
            .await
            .unwrap()?;
        Some(serde_json::from_value(doc.value).unwrap())
    }
}

impl Drop for FakeOwner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_owner_request(hub: &dyn Hub, msg: &hgl_ai_kit::Message) -> Value {
    let id = &msg.env.id;
    let body = &msg.body;
    let now = utc_stamp(hub.clock().now());
    let via = match msg.env.sender.as_str() {
        "slack" => Some("slack".to_owned()),
        "console" => Some("page".to_owned()),
        _ => None,
    };
    let user = body["user"].as_str().map(str::to_owned);
    let handle = body["handle"].as_str().map(str::to_owned);
    match body["type"].as_str() {
        Some("start") => {
            let hash = Sha256::digest(id.as_bytes());
            let tid = format!("c-{}", hex::encode(&hash[..4]));
            let seat = body["seat"].as_str().unwrap_or("seat").to_owned();
            let title = body["title"].as_str().unwrap_or_default().to_owned();
            let text = body["body"].as_str().unwrap_or_default().to_owned();
            let thread = Thread {
                id: tid.clone(),
                kind: ThreadKind::Conversation,
                title,
                issue: body["issue"].as_str().map(str::to_owned),
                priority: None,
                state: ThreadState::Open,
                seat,
                created_at: now.clone(),
                updated_at: now.clone(),
                context: String::new(),
                question: String::new(),
                options: Vec::new(),
                suggested: None,
                reason: String::new(),
                example: String::new(),
                answer: None,
                messages: vec![ThreadMessage {
                    id: Some(id.clone()),
                    sender: OWNER.into(),
                    user,
                    handle,
                    at: now,
                    body: text,
                    relayed: false,
                    outcome: false,
                    via,
                }],
                day: None,
                seq: 1,
                older: 0,
                cut: false,
            };
            let name = format!("{THREAD_PREFIX}{tid}");
            let _ = hub
                .doc_create(&name, serde_json::to_value(&thread).unwrap())
                .await;
            json!({ "id": id, "state": "done", "value": { "id": tid } })
        }
        Some("owner_message") => {
            let Some(tid) = body["id"].as_str() else {
                return json!({ "id": id, "state": "refused", "reason": "missing id" });
            };
            let name = format!("{THREAD_PREFIX}{tid}");
            let Some(doc) = hub.doc_get(&name).await.unwrap() else {
                return json!({ "id": id, "state": "refused", "reason": "no such thread" });
            };
            let mut thread: Thread = serde_json::from_value(doc.value).unwrap();
            thread.seq += 1;
            thread.updated_at = now.clone();
            thread.messages.push(ThreadMessage {
                id: Some(id.clone()),
                sender: OWNER.into(),
                user,
                handle,
                at: now,
                body: body["body"].as_str().unwrap_or_default().to_owned(),
                relayed: false,
                outcome: false,
                via,
            });
            hub.doc_update(&name, serde_json::to_value(&thread).unwrap(), doc.revision)
                .await
                .unwrap();
            json!({ "id": id, "state": "done", "value": { "id": tid } })
        }
        Some("close") => {
            let Some(tid) = body["id"].as_str() else {
                return json!({ "id": id, "state": "refused", "reason": "missing id" });
            };
            let name = format!("{THREAD_PREFIX}{tid}");
            let Some(doc) = hub.doc_get(&name).await.unwrap() else {
                return json!({ "id": id, "state": "refused", "reason": "no such thread" });
            };
            let mut thread: Thread = serde_json::from_value(doc.value).unwrap();
            if thread.kind != ThreadKind::Conversation || thread.state != ThreadState::Open {
                return json!({ "id": id, "state": "refused", "reason": "not an open conversation" });
            }
            thread.seq += 1;
            thread.updated_at = now.clone();
            thread.state = ThreadState::Closed;
            thread.messages.push(ThreadMessage {
                id: Some(id.clone()),
                sender: OWNER.into(),
                user,
                handle,
                at: now,
                body: "closed".into(),
                relayed: false,
                outcome: false,
                via,
            });
            hub.doc_update(&name, serde_json::to_value(&thread).unwrap(), doc.revision)
                .await
                .unwrap();
            json!({ "id": id, "state": "done", "value": { "id": tid } })
        }
        Some("answer") => {
            let Some(tid) = body["id"].as_str() else {
                return json!({ "id": id, "state": "refused", "reason": "missing id" });
            };
            let name = format!("{THREAD_PREFIX}{tid}");
            let Some(doc) = hub.doc_get(&name).await.unwrap() else {
                return json!({ "id": id, "state": "refused", "reason": "no such thread" });
            };
            let mut thread: Thread = serde_json::from_value(doc.value).unwrap();
            if thread.kind != ThreadKind::Question || thread.state != ThreadState::Open {
                return json!({ "id": id, "state": "refused", "reason": "not an open question" });
            }
            let Ok(choice) = body["choice"]
                .as_str()
                .unwrap_or_default()
                .parse::<Choice>()
            else {
                return json!({ "id": id, "state": "refused", "reason": "invalid choice" });
            };
            let option = match choice {
                Choice::Accept => thread.suggested.clone(),
                Choice::Option => body["option"].as_str().map(str::to_owned),
                _ => None,
            };
            let answer = Answer {
                choice,
                option,
                text: body["text"].as_str().unwrap_or_default().to_owned(),
                note: body["note"].as_str().unwrap_or_default().to_owned(),
                user: user.clone().unwrap_or_else(|| "unknown".into()),
                handle: handle.clone(),
                at: now.clone(),
                relayed: false,
            };
            let summary = format!("Answer: {}", thread.answer_content(&answer));
            thread.seq += 1;
            thread.updated_at = now.clone();
            thread.state = ThreadState::Answered;
            thread.answer = Some(answer);
            thread.messages.push(ThreadMessage {
                id: Some(id.clone()),
                sender: OWNER.into(),
                user,
                handle,
                at: now,
                body: summary,
                relayed: false,
                outcome: false,
                via,
            });
            hub.doc_update(&name, serde_json::to_value(&thread).unwrap(), doc.revision)
                .await
                .unwrap();
            json!({ "id": id, "state": "done", "value": { "id": tid } })
        }
        _ => json!({ "id": id, "state": "refused", "reason": "unsupported" }),
    }
}

fn memory_hub() -> (MemoryHub, ScriptedClock) {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.owner.answer", &["console", "slack", "operator"]);
    hub.reads(
        "slack",
        &[
            "doc.owner.thread.>".into(),
            "doc.notifier.report".into(),
            "doc.notifier.report.>".into(),
            "doc.rules.>".into(),
        ],
    );
    hub.reads("seat", &[]);
    (hub, clock)
}

#[derive(Default)]
struct Posts {
    items: Vec<Value>,
    updates: usize,
    views: Vec<Value>,
    lose_response: bool,
    rate_limit_open: Option<u64>,
    socket_error: Option<String>,
    socket_opens: usize,
    history_calls: usize,
    history_error: Option<String>,
    history_error_channel: Option<String>,
    post_error: Option<String>,
    post_status: Option<StatusCode>,
    blocks_error_once: Option<String>,
    next_post_skew: i64,
    now_epoch: Option<i64>,
}

#[derive(Clone)]
struct SlackState {
    socket_url: String,
    posts: Arc<Mutex<Posts>>,
    changed: Arc<Notify>,
}

struct FakeSlack {
    state: SlackState,
    base: String,
    listener: TcpListener,
    http: JoinHandle<()>,
}

impl FakeSlack {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = SlackState {
            socket_url: format!("ws://{}", listener.local_addr().unwrap()),
            posts: Default::default(),
            changed: Arc::new(Notify::new()),
        };
        let routes = Router::new()
            .route(
                "/apps.connections.open",
                post(
                    |State(state): State<SlackState>, headers: HeaderMap| async move {
                        assert_eq!(headers["authorization"], "Bearer xapp-test");
                        let mut posts = state.posts.lock().unwrap();
                        posts.socket_opens += 1;
                        if let Some(error) = &posts.socket_error {
                            return Json(json!({"ok": false, "error": error})).into_response();
                        }
                        if let Some(after) = posts.rate_limit_open.take() {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                [("retry-after", after.to_string())],
                            )
                                .into_response();
                        }
                        Json(json!({ "ok": true, "url": state.socket_url })).into_response()
                    },
                ),
            )
            .route(
                "/chat.getPermalink",
                get(
                    |headers: HeaderMap, Query(query): Query<BTreeMap<String, String>>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let channel = &query["channel"];
                        assert!(["CQA", "CDESIGN"].contains(&channel.as_str()));
                        let ts = query["message_ts"].replace('.', "");
                        Json(json!({
                            "ok": true,
                            "permalink": format!("https://qa.example.test/archives/{channel}/p{ts}")
                        }))
                    },
                ),
            )
            .route(
                "/auth.test",
                post(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer xoxb-test");
                    (
                        [(
                            "x-oauth-scopes",
                            "chat:write,groups:history,incoming-webhook,app_mentions:read",
                        )],
                        Json(json!({"ok":true, "team_id":"TQA", "user_id":"UQABOT", "bot_id":"BQABOT"})),
                    )
                }),
            )
            .route(
                "/chat.postMessage",
                post(
                    |State(state): State<SlackState>,
                     headers: HeaderMap,
                     Json(mut body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let channel = body["channel"].as_str().unwrap().to_owned();
                        assert!(["CQA", "CDESIGN", "CSTATUS"].contains(&channel.as_str()));
                        assert_eq!(body["mrkdwn"], false);
                        let mut posts = state.posts.lock().unwrap();
                        if let Some(status) = posts.post_status {
                            return (status, Json(json!({"ok": false, "error": "http_error"})))
                                .into_response();
                        }
                        if let Some(error) = posts.post_error.clone() {
                            return Json(json!({"ok": false, "error": error})).into_response();
                        }
                        let has_blocks = body
                            .get("blocks")
                            .and_then(Value::as_array)
                            .is_some_and(|blocks| !blocks.is_empty());
                        if has_blocks
                            && let Some(error) = posts.blocks_error_once.take()
                        {
                            return Json(json!({"ok": false, "error": error})).into_response();
                        }
                        let base_ts = posts
                            .now_epoch
                            .expect("the adapter supplies the post timestamp");
                        let timestamp = base_ts + std::mem::take(&mut posts.next_post_skew);
                        let ts = format!("{timestamp}.{:06}", posts.items.len() + 1);
                        body["ts"] = json!(ts);
                        body["user"] = json!("UQABOT");
                        posts.items.push(body);
                        let lose = std::mem::take(&mut posts.lose_response);
                        drop(posts);
                        state.changed.notify_waiters();
                        if lose {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        Json(json!({ "ok":true, "ts":ts, "channel":channel })).into_response()
                    },
                ),
            )
            .route(
                "/chat.update",
                post(
                    |State(state): State<SlackState>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let mut posts = state.posts.lock().unwrap();
                        slack_fixture::update_message(&mut posts.items, &body);
                        posts.updates += 1;
                        let lose = std::mem::take(&mut posts.lose_response);
                        drop(posts);
                        state.changed.notify_waiters();
                        if lose {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        Json(json!({ "ok":true })).into_response()
                    },
                ),
            )
            .route(
                "/views.open",
                post(
                    |State(state): State<SlackState>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        assert_eq!(body["trigger_id"], "trigger");
                        state.posts.lock().unwrap().views.push(body["view"].clone());
                        Json(json!({ "ok":true }))
                    },
                ),
            )
            .route("/conversations.history", get(history))
            .route("/conversations.replies", get(history))
            .with_state(state.clone());
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", http_listener.local_addr().unwrap());
        let http = tokio::spawn(async move { axum::serve(http_listener, routes).await.unwrap() });
        Self {
            state,
            base,
            listener,
            http,
        }
    }

    async fn adapter(&self, hub: Arc<dyn Hub>) -> Adapter {
        self.state.posts.lock().unwrap().now_epoch = Some(hub.clock().now().timestamp());
        Adapter::new(
            hub,
            settings(),
            Web::new(
                self.base.clone(),
                vec![".example.test".into()],
                "xapp-test".into(),
                "xoxb-test".into(),
            )
            .unwrap(),
            Arc::default(),
        )
        .await
        .unwrap()
    }

    fn lose_next_response(&self) {
        self.state.posts.lock().unwrap().lose_response = true;
    }

    fn items(&self) -> Vec<Value> {
        self.state.posts.lock().unwrap().items.clone()
    }

    async fn wait_items(&self, count: usize) {
        loop {
            let saw = self.state.changed.notified();
            tokio::pin!(saw);
            if self.items().len() >= count {
                break;
            }
            saw.await;
        }
    }

    async fn send(&self, adapter: &Adapter, envelopes: Vec<Value>) {
        let server = async {
            let (stream, _) = self.listener.accept().await.unwrap();
            let mut ws = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(WsMessage::text(json!({"type":"hello"}).to_string()))
                .await
                .unwrap();
            for envelope in envelopes {
                ws.send(WsMessage::text(envelope.to_string()))
                    .await
                    .unwrap();
                let ack = ws.next().await.unwrap().unwrap();
                let ack: Value = serde_json::from_str(ack.as_text().unwrap()).unwrap();
                assert_eq!(ack, json!({"envelope_id": envelope["envelope_id"]}));
            }
            ws.send(WsMessage::close(None, "")).await.unwrap();
        };
        let mut connected = None;
        // test-sleeps: exception: hang guard around WebSocket envelope exchange
        let ((), result) = timeout(GUARD, async {
            tokio::join!(server, adapter.socket_session(&mut connected))
        })
        .await
        .expect("adapter did not acknowledge a Slack envelope");
        result.unwrap();
    }
}

impl Drop for FakeSlack {
    fn drop(&mut self) {
        self.http.abort();
    }
}

async fn history(
    State(state): State<SlackState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    assert_eq!(headers["authorization"], "Bearer xoxb-test");
    assert!(["CQA", "CDESIGN", "CSTATUS"].contains(&query["channel"].as_str()));
    assert_eq!(query["include_all_metadata"], "true");
    let mut posts = state.posts.lock().unwrap();
    posts.history_calls += 1;
    if let Some(code) = &posts.history_error
        && posts
            .history_error_channel
            .as_ref()
            .is_none_or(|ch| ch == &query["channel"])
    {
        return Json(json!({"ok": false, "error": code}));
    }
    let oldest = query["oldest"]
        .split('.')
        .next()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let items: Vec<_> = posts
        .items
        .iter()
        .filter(|item| {
            item["channel"] == query["channel"].as_str()
                && item["thread_ts"].as_str() == query.get("ts").map(String::as_str)
                && item["ts"]
                    .as_str()
                    .and_then(slack_timestamp)
                    .is_some_and(|at| at.timestamp() >= oldest)
                && query
                    .get("latest")
                    .is_none_or(|ts| item["ts"] == ts.as_str())
        })
        .collect();
    Json(json!({ "ok":true, "messages":items, "has_more":false }))
}

async fn elapse_recovery(adapter: &Adapter, key: &str) {
    let (mut attempt, rev) = adapter.doc_get::<Delivery>(key).await.unwrap().unwrap();
    attempt.attempted -= RETRY_AFTER + 1;
    adapter.doc_put(key, &attempt, rev).await.unwrap();
}

async fn deliver_doc(adapter: &Adapter, id: &str) {
    let name = format!("{THREAD_PREFIX}{id}");
    let doc = adapter.hub.doc_get(&name).await.unwrap().unwrap();
    adapter.deliver_thread(&name, &doc.value).await.unwrap();
}

fn open_question(id: &str, title: &str, question: &str, now: &str) -> Thread {
    Thread {
        id: id.into(),
        kind: ThreadKind::Question,
        title: title.into(),
        issue: Some("repo#1".into()),
        priority: Some(Priority::P2),
        state: ThreadState::Open,
        seat: "seat".into(),
        created_at: now.into(),
        updated_at: now.into(),
        context: "The console has the record.".into(),
        question: question.into(),
        options: vec![QOption {
            label: "a".into(),
            line: "Blue".into(),
            consequence: String::new(),
        }],
        suggested: Some("a".into()),
        reason: String::new(),
        example: String::new(),
        answer: None,
        messages: Vec::new(),
        day: None,
        seq: 1,
        older: 0,
        cut: false,
    }
}

fn open_conversation(id: &str, title: &str, body: &str, now: &str) -> Thread {
    Thread {
        id: id.into(),
        kind: ThreadKind::Conversation,
        title: title.into(),
        issue: None,
        priority: None,
        state: ThreadState::Open,
        seat: "seat".into(),
        created_at: now.into(),
        updated_at: now.into(),
        context: String::new(),
        question: String::new(),
        options: Vec::new(),
        suggested: None,
        reason: String::new(),
        example: String::new(),
        answer: None,
        messages: vec![ThreadMessage {
            id: Some("open-1".into()),
            sender: OWNER.into(),
            user: Some("console-owner".into()),
            handle: Some("The Owner".into()),
            at: now.into(),
            body: body.into(),
            relayed: false,
            outcome: false,
            via: Some("page".into()),
        }],
        day: None,
        seq: 1,
        older: 0,
        cut: false,
    }
}

fn click(envelope: &str, root: &Value, action: &str, ts: &str) -> Value {
    let block = root["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| {
            block["elements"]
                .as_array()
                .is_some_and(|elements| elements.iter().any(|button| button["action_id"] == action))
        })
        .expect("action button on the Slack root");
    let mut button = block["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|button| button["action_id"] == action)
        .unwrap()
        .clone();
    button["action_ts"] = json!(ts);
    button["block_id"] = block["block_id"].clone();
    json!({
        "type": "interactive", "envelope_id": envelope,
        "payload": {
            "type": "block_actions", "team": {"id": "TQA"},
            "user": {"id": "UOWNER", "team_id": "TQA"},
            "channel": {"id": root["channel"]}, "trigger_id": "trigger",
            "container": {"type": "message", "channel_id": root["channel"], "message_ts": root["ts"]},
            "message": {"ts": root["ts"], "thread_ts": root["thread_ts"], "user": "UQABOT"},
            "actions": [button]
        }
    })
}

fn action_ts(root: &Value, micros: u32) -> String {
    let (seconds, _) = root["ts"].as_str().unwrap().split_once('.').unwrap();
    format!("{seconds}.{micros:06}")
}

fn submission(envelope: &str, form: &Value, text: &str, note: &str) -> Value {
    json!({
        "type": "interactive", "envelope_id": envelope, "accepts_response_payload": true,
        "payload": {
            "type": "view_submission", "team": {"id": "TQA"}, "user": {"id": "UOWNER"},
            "view": {
                "callback_id": form["callback_id"], "private_metadata": form["private_metadata"],
                "state": {"values": {"text": {"text": {"value": text}}, "note": {"note": {"value": note}}}}
            }
        }
    })
}

fn assert_terminal(root: &Value, state: &str) {
    assert!(root["text"].as_str().unwrap().starts_with(state), "{root}");
    assert!(
        root["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["type"] != "actions")
    );
    assert!(root["metadata"]["event_payload"]["state_event"].is_string());
}

#[tokio::test]
async fn question_and_replies_survive_adapter_restart() {
    let (mem, clock) = memory_hub();
    let owner = FakeOwner::start(&mem);
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let seat_hub: Arc<dyn Hub> = Arc::new(mem.connect("seat"));
    let fake = FakeSlack::start().await;
    let now = utc_stamp(clock.now());
    let question = "q-0123abcd";
    let root;
    let first;
    {
        let adapter = fake.adapter(slack.clone()).await;
        owner
            .put_thread(&open_question(
                question,
                "Pick a colour",
                "Blue or green?",
                &now,
            ))
            .await;
        fake.state.posts.lock().unwrap().next_post_skew = -120;
        fake.lose_next_response();
        let name = format!("{THREAD_PREFIX}{question}");
        let doc = slack.doc_get(&name).await.unwrap().unwrap();
        assert!(adapter.deliver_thread(&name, &doc.value).await.is_err());
        let items = fake.items();
        assert_eq!(items.len(), 1);
        assert!(
            items[0]["text"]
                .as_str()
                .unwrap()
                .contains("Blue or green?")
        );
        root = items[0]["ts"].as_str().unwrap().to_owned();
        assert!(
            adapter
                .doc_get::<String>(&adapter.thread_key("CQA", &root))
                .await
                .unwrap()
                .is_none()
        );
        first = format!("{}.100000", root.split_once('.').unwrap().0);
        // The Web API receipt was lost. The owner's immediate reply still maps to the
        // durable question attempt, and refusals send no req.owner.answer.
        let mut invalid = Vec::new();
        for (path, value) in refused() {
            invalid.push(replace(reply("reject", &root, &first), path, value));
        }
        invalid.push(reply("unmapped", "1720000000.000001", &first));
        fake.send(&adapter, invalid).await;
        assert!(owner.requests().is_empty());
        fake.send(&adapter, vec![reply("first", &root, &first)])
            .await;
    }

    // Reconnect a fresh Adapter instance against the same durable hub state.
    let slack_again: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let adapter = fake.adapter(slack_again.clone()).await;
    elapse_recovery(&adapter, &adapter.root_key(question)).await;
    deliver_doc(&adapter, question).await;
    assert_eq!(
        fake.items().len(),
        1,
        "recover the posted root instead of posting on restart"
    );
    assert_eq!(
        adapter.thread_for("CQA", &root).await.unwrap().as_deref(),
        Some(question)
    );

    let second = format!("{}.100001", root.split_once('.').unwrap().0);
    fake.send(
        &adapter,
        vec![
            reply("retried", &root, &first),
            reply("second", &root, &second),
        ],
    )
    .await;
    let thread = owner.get_thread(question).await.unwrap();
    assert_eq!(thread.state, ThreadState::Open);
    assert_eq!(thread.messages.len(), 2);
    assert!(
        thread
            .messages
            .iter()
            .all(|m| m.handle.as_deref() == Some("The Owner") && m.body == "Close the question")
    );

    // Hub rights: slack cannot write owner documents; seat cannot send req.owner.answer.
    assert!(matches!(
        slack_again
            .doc_create(&format!("{THREAD_PREFIX}q-deadbeef"), json!({}))
            .await,
        Err(HubError::Denied { .. })
    ));
    let forged = Draft::new(
        "req.owner.answer",
        json!({ "type": "close", "id": "c-0123abcd" }),
    )
    .v(2);
    assert!(matches!(
        seat_hub
            .request(forged, clock.now() + chrono::Duration::seconds(5))
            .await,
        Err(HubError::Denied { .. })
    ));

    // Console follow-up and agent follow-up both post once in the Slack thread,
    // recovering cleanly from a lost Slack response.
    let mut updated = owner.get_thread(question).await.unwrap();
    updated.seq += 1;
    updated.messages.push(ThreadMessage {
        id: Some("console-msg-1".into()),
        sender: OWNER.into(),
        user: Some("console-owner".into()),
        handle: Some("The Owner".into()),
        at: now.clone(),
        body: "Follow-up from the console".into(),
        relayed: false,
        outcome: false,
        via: Some("page".into()),
    });
    owner.put_thread(&updated).await;

    let name = format!("{THREAD_PREFIX}{question}");
    fake.lose_next_response();
    let doc = slack_again.doc_get(&name).await.unwrap().unwrap();
    assert!(adapter.deliver_thread(&name, &doc.value).await.is_err());
    let history_calls = fake.state.posts.lock().unwrap().history_calls;
    assert!(
        adapter
            .deliver_thread(&name, &doc.value)
            .await
            .unwrap_err()
            .downcast_ref::<RetryAfter>()
            .is_some()
    );
    assert_eq!(
        fake.state.posts.lock().unwrap().history_calls,
        history_calls
    );
    elapse_recovery(
        &adapter,
        &adapter.key("out", &format!("msg-{question}-console-msg-1")),
    )
    .await;
    deliver_doc(&adapter, question).await;

    updated.seq += 1;
    updated.messages.push(ThreadMessage {
        id: Some("seat-msg-1".into()),
        sender: "seat".into(),
        user: None,
        handle: None,
        at: now,
        body: "Follow-up from the asker".into(),
        relayed: false,
        outcome: false,
        via: None,
    });
    owner.put_thread(&updated).await;
    deliver_doc(&adapter, question).await;
    deliver_doc(&adapter, question).await;

    let items = fake.items();
    assert_eq!(items.len(), 3);
    assert_eq!(items[1]["thread_ts"], root);
    assert_eq!(
        items[1]["text"],
        "The Owner · Console\nFollow-up from the console"
    );
    assert_eq!(items[2]["thread_ts"], root);
    assert_eq!(items[2]["text"], "seat · hgl-ai\nFollow-up from the asker");
}

#[tokio::test]
async fn slack_and_console_share_owner_actions_once() {
    let (mem, clock) = memory_hub();
    let owner = FakeOwner::start(&mem);
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let console: Arc<dyn Hub> = Arc::new(mem.connect("console"));
    let fake = FakeSlack::start().await;
    let mut adapter = fake.adapter(slack.clone()).await;
    adapter.timezone = serde_json::from_str("\"Asia/Dubai\"").unwrap();
    let now = utc_stamp(clock.now());

    for (idx, from_slack) in [true, false].into_iter().enumerate() {
        let id = format!("c-0000000{}", idx + 1);
        owner
            .put_thread(&open_conversation(&id, "Project", "Hello", &now))
            .await;
        deliver_doc(&adapter, &id).await;
        let root = fake.items().last().unwrap().clone();
        let ts = action_ts(&root, 100_000);
        let close = click("close", &root, "hgl_close", &ts);
        let before = owner.requests().len();
        if from_slack {
            let invalid = vec![
                replace(close.clone(), "/payload/user/id", json!("UOTHER")),
                replace(close.clone(), "/payload/team/id", json!("TOTHER")),
                replace(close.clone(), "/payload/channel/id", json!("COTHER")),
                replace(
                    close.clone(),
                    "/payload/container/channel_id",
                    json!("COTHER"),
                ),
            ];
            fake.send(&adapter, invalid).await;
            assert_eq!(owner.requests().len(), before);
            fake.send(
                &adapter,
                vec![
                    close.clone(),
                    replace(close.clone(), "/envelope_id", json!("retry")),
                ],
            )
            .await;
        } else {
            let draft = Draft::new(
                "req.owner.answer",
                json!({ "type": "close", "id": id, "user": "console-owner", "handle": "The Owner" }),
            )
            .v(2);
            console
                .request(draft, clock.now() + chrono::Duration::seconds(5))
                .await
                .unwrap();
        }
        let thread = owner.get_thread(&id).await.unwrap();
        assert_eq!(thread.id, id);
        assert_eq!(thread.state, ThreadState::Closed);
        assert_eq!(
            thread
                .messages
                .iter()
                .filter(|m| m.body == "closed")
                .count(),
            1
        );

        // Slack applied the edit but the receipt was lost. A new adapter reconciles
        // the same root by its terminal event marker.
        let updates = fake.state.posts.lock().unwrap().updates;
        fake.lose_next_response();
        let name = format!("{THREAD_PREFIX}{id}");
        let doc = slack.doc_get(&name).await.unwrap().unwrap();
        assert!(adapter.deliver_thread(&name, &doc.value).await.is_err());
        let mut restarted = fake.adapter(slack.clone()).await;
        restarted.timezone = adapter.timezone;
        elapse_recovery(&restarted, &restarted.key("state", &id)).await;
        restarted.deliver_thread(&name, &doc.value).await.unwrap();
        restarted.deliver_thread(&name, &doc.value).await.unwrap();
        let edited = fake.items().last().unwrap().clone();
        assert_eq!(edited["ts"], root["ts"]);
        assert_terminal(&edited, "Closed");
        assert_eq!(fake.state.posts.lock().unwrap().updates, updates + 1);

        // A retry or stale click after the edit leaves the same state and sends nothing new.
        let count = owner.requests().len();
        fake.send(&restarted, vec![close]).await;
        assert_eq!(owner.requests().len(), count);
    }

    for (idx, (choice, action)) in [
        (Choice::Option, "hgl_option_a"),
        (Choice::Other, "hgl_answer"),
        (Choice::Accept, "hgl_accept"),
        (Choice::Reject, "hgl_reject"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("q-0000000{}", idx + 1);
        owner
            .put_thread(&open_question(
                &id,
                &format!("Pick a colour ({choice})"),
                "Which colour?",
                &now,
            ))
            .await;
        deliver_doc(&adapter, &id).await;
        let root = fake.items().last().unwrap().clone();
        if choice == Choice::Reject {
            let draft = Draft::new(
                "req.owner.answer",
                json!({
                    "type": "answer", "id": id, "choice": "reject",
                    "note": "Thanks", "user": "console-owner", "handle": "The Owner"
                }),
            )
            .v(2);
            console
                .request(draft, clock.now() + chrono::Duration::seconds(5))
                .await
                .unwrap();
        } else {
            // Separate actions in the same channel need distinct timestamps.
            let ts = action_ts(&root, 200_000 + idx as u32);
            fake.send(&adapter, vec![click("answer", &root, action, &ts)])
                .await;
            let form = fake
                .state
                .posts
                .lock()
                .unwrap()
                .views
                .last()
                .unwrap()
                .clone();
            let answer = submission("submit", &form, "Green", "Thanks");
            fake.send(
                &adapter,
                vec![
                    answer.clone(),
                    replace(answer, "/envelope_id", json!("retry-submit")),
                ],
            )
            .await;
        }
        let answer = owner.get_thread(&id).await.unwrap().answer.unwrap();
        assert_eq!(answer.choice, choice);
        assert_eq!(answer.note, "Thanks");
        match choice {
            Choice::Accept | Choice::Option => assert_eq!(answer.option.as_deref(), Some("a")),
            Choice::Other => assert_eq!(answer.text, "Green"),
            Choice::Reject => {}
        }
        deliver_doc(&adapter, &id).await;
        let edited = fake.items().last().unwrap().clone();
        assert_terminal(&edited, "Answered");
        assert!(edited["text"].as_str().unwrap().contains("Thanks"));
        let at = parse_stamp(&answer.at).unwrap() + chrono::Duration::hours(4);
        let signature = format!("[The Owner, {} +04:00]", at.format("%Y-%m-%d %H:%M"));
        assert!(edited["text"].as_str().unwrap().contains(&signature));
        assert!(
            edited["blocks"][0]["text"]["text"]
                .as_str()
                .unwrap()
                .contains(&signature)
        );
    }
}

#[tokio::test]
async fn startup_error_chain_keeps_only_safe_slack_error_codes() {
    let fake = FakeSlack::start().await;
    let web = Web::new(
        fake.base.clone(),
        vec![".example.test".into()],
        "xapp-test".into(),
        "xoxb-test".into(),
    )
    .unwrap();
    for (response, expected) in [
        ("missing_scope", "missing_scope"),
        ("not_in_channel", "not_in_channel"),
        ("channel_not_found", "channel_not_found"),
        ("xoxb-secret-token", "unknown_error"),
        ("", "unknown_error"),
    ] {
        fake.state.posts.lock().unwrap().history_error = Some(response.into());
        let error = web.verify_channel("CQA").await.unwrap_err();
        let logged = format!("{error:#}");
        assert!(logged.contains("checking access to the private Slack channel"));
        assert!(logged.contains(&format!("conversations.history: {expected}")));
        assert!(!logged.contains("xoxb-"));
        assert!(!logged.contains("xapp-"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn socket_startup_failure_is_recorded_until_connection_succeeds() {
    let (mem, _clock) = memory_hub();
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let fake = FakeSlack::start().await;
    fake.state.posts.lock().unwrap().socket_error = Some("missing_scope".into());
    let adapter = fake.adapter(slack.clone()).await;
    let mut watch = slack.doc_watch(STARTUP_DOC).await.unwrap();
    let retry_gate = Arc::new(Notify::new());
    let exercise = async {
        let first = watch.next().await.unwrap().unwrap();
        let text = first.value.as_str().unwrap();
        assert!(text.contains("missing_scope"), "{text}");
        fake.state.posts.lock().unwrap().socket_error = None;
        retry_gate.notify_one();
        let (stream, _) = fake.listener.accept().await.unwrap();
        let _socket = ServerBuilder::new().accept(stream).await.unwrap();
        loop {
            let doc = watch.next().await.unwrap().unwrap();
            if doc.value.as_str() == Some("ok") {
                break;
            }
        }
    };
    let gate = retry_gate.clone();
    // test-sleeps: exception: hang guard around Socket Mode startup transition
    timeout(GUARD, async {
        tokio::select! {
            () = adapter.socket_loop_with_sleep(move |_| {
                let gate = gate.clone();
                async move { gate.notified().await }
            }) => panic!("socket loop stopped"),
            () = exercise => (),
        }
    })
    .await
    .expect("startup status did not follow Socket Mode connection");
}

thread_local! {
    static LOGS: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

struct ThreadLog;

impl std::io::Write for ThreadLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        LOGS.with(|logs| {
            if let Some(buf) = &mut *logs.borrow_mut() {
                buf.extend_from_slice(bytes);
            }
        });
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Captures this `current_thread` test's tracing events behind a single global
/// subscriber so callsites first hit by another test thread cannot cache
/// `Interest::never()`.
struct LogCapture;

impl LogCapture {
    fn start() -> Self {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_writer(|| ThreadLog)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
        });
        tracing::callsite::rebuild_interest_cache();
        LOGS.with(|logs| *logs.borrow_mut() = Some(Vec::new()));
        Self
    }

    fn text(&self) -> String {
        LOGS.with(|logs| {
            String::from_utf8(logs.borrow().as_deref().unwrap_or_default().to_vec()).unwrap()
        })
    }
}

impl Drop for LogCapture {
    fn drop(&mut self) {
        LOGS.with(|logs| *logs.borrow_mut() = None);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn startup_retry_logs_and_persists_error_then_clears_it() {
    let (mem, _clock) = memory_hub();
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let seat: Arc<dyn Hub> = Arc::new(mem.connect("seat"));
    let denied: Arc<dyn Hub> = Arc::new(mem.connect("console"));
    let fake = FakeSlack::start().await;
    let web = Web::new(
        fake.base.clone(),
        vec![".example.test".into()],
        "xapp-test".into(),
        "xoxb-test".into(),
    )
    .unwrap();
    {
        let mut posts = fake.state.posts.lock().unwrap();
        posts.history_error = Some("missing_scope".into());
        posts.history_error_channel = Some("CDESIGN".into());
    }
    let health = Arc::new(HealthState::default());
    let error = Adapter::new(slack.clone(), settings(), web, health.clone())
        .await
        .err()
        .expect("design channel must be readable at startup");
    let logs = LogCapture::start();
    startup_failure(slack.as_ref(), &health, &mut Backoff::default(), &error).await;
    let logged = logs.text();
    assert!(
        logged.contains(
            "Slack adapter startup: checking [slack] design_channel: checking access to the private Slack channel: conversations.history: missing_scope"
        ),
        "{logged}"
    );
    assert!(!logged.contains("xoxb-") && !logged.contains("xapp-"));
    let status = slack
        .doc_get(STARTUP_DOC)
        .await
        .unwrap()
        .unwrap()
        .value
        .as_str()
        .unwrap()
        .to_owned();
    assert!(status.contains("design_channel") && status.contains("missing_scope"));
    slack
        .doc_create("doc.slack.TQA.CQA.thread.123", json!("private"))
        .await
        .unwrap();
    assert!(
        seat.doc_get("doc.slack.TQA.CQA.thread.123").await.is_err(),
        "other units may not read doc.slack.*"
    );
    assert!(record_startup(slack.as_ref(), None).await);
    assert_eq!(
        slack.doc_get(STARTUP_DOC).await.unwrap().unwrap().value,
        json!("ok")
    );
    assert!(!record_startup(denied.as_ref(), None).await);
    let logged = logs.text();
    assert!(
        logged.contains("could not write Slack startup status to the hub:"),
        "{logged}"
    );
    // A refused status write yields rather than blocking sibling adapter work.
    let clearing = clear_startup(denied.as_ref());
    let progressed = tokio::select! {
        () = clearing => false,
        () = tokio::task::yield_now() => true,
    };
    assert!(
        progressed,
        "a refused status write must not block adapter work"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn record_startup_logs_denial_after_concurrent_unscoped_failure() {
    let (mem, _clock) = memory_hub();
    let denied: Arc<dyn Hub> = Arc::new(mem.connect("console"));
    let other_denied: Arc<dyn Hub> = Arc::new(mem.connect("console"));

    let logs = LogCapture::start();

    // Synchronize deterministically so another thread without a thread-local subscriber
    // hits `record_startup`'s warning callsite before this thread emits and asserts it.
    let ready = Arc::new(std::sync::Barrier::new(2));
    let done = Arc::new(std::sync::Barrier::new(2));
    let ready_worker = ready.clone();
    let done_worker = done.clone();
    let worker = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            ready_worker.wait();
            assert!(!record_startup(other_denied.as_ref(), None).await);
            done_worker.wait();
        });
    });

    ready.wait();
    done.wait();
    worker.join().unwrap();

    assert!(!record_startup(denied.as_ref(), None).await);
    let logged = logs.text();
    assert_eq!(
        logged
            .matches("could not write Slack startup status to the hub:")
            .count(),
        1,
        "{logged}"
    );
}

#[tokio::test]
async fn rate_limit_cools_down_a_method_for_every_caller() {
    let fake = FakeSlack::start().await;
    fake.state.posts.lock().unwrap().rate_limit_open = Some(90);
    let web = Web::new(
        fake.base.clone(),
        vec![".example.test".into()],
        "xapp-test".into(),
        "xoxb-test".into(),
    )
    .unwrap();
    tokio::time::pause();
    let Err(first) = web.socket().await else {
        panic!("Slack should have rejected the request");
    };
    assert_eq!(
        first.downcast_ref::<RetryAfter>().unwrap().0,
        Duration::from_secs(90)
    );
    let Err(second) = web.clone().socket().await else {
        panic!("method should still be limited");
    };
    let after = second.downcast_ref::<RetryAfter>().unwrap().0;
    assert_eq!(after, Duration::from_secs(90));
    assert_eq!(fake.state.posts.lock().unwrap().socket_opens, 1);
    // Slack limits by method, so a throttled socket open does not block auth.test.
    web.identify().await.unwrap();
}

#[tokio::test]
async fn the_thread_watcher_routes_a_slack_start_before_the_reply() {
    let (mem, clock) = memory_hub();
    let owner = FakeOwner::start(&mem);
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(slack).await;
    let parent = format!("{}.900000", clock.now().timestamp());
    let id = "c-00000001";
    let mut thread = open_conversation(id, "Release", "Start in Slack", &utc_stamp(clock.now()));
    thread.messages[0].id = Some(format!(
        "slack-TQA-CDESIGN-start_{}",
        timestamp_key(&parent)
    ));
    thread.messages[0].via = Some("slack".into());
    thread.messages[0].user = Some("slack:TQA:UOWNER".into());
    owner.put_thread(&thread).await;

    // Owner can write this document before Slack receives a reply with the thread ID.
    deliver_doc(&adapter, id).await;
    assert_eq!(
        adapter
            .thread_for("CDESIGN", &parent)
            .await
            .unwrap()
            .as_deref(),
        Some(id)
    );
    let items = fake.items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["channel"], "CDESIGN");
    assert_eq!(items[0]["thread_ts"], parent);
}

#[tokio::test]
async fn switch_between_slack_and_console_on_one_conversation() {
    const CONSOLE: &str = "https://console.example.com";
    let (mem, clock) = memory_hub();
    let owner = FakeOwner::start(&mem);
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let console: Arc<dyn Hub> = Arc::new(mem.connect("console"));
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(slack.clone()).await;

    // 1. Start a conversation from the console -> Slack posts root -> reply in Slack ->
    // close in console -> Slack edits root.
    let start_req = Draft::new(
        "req.owner.answer",
        json!({
            "type": "start",
            "user": "console-owner",
            "handle": "The Owner",
            "title": "Release planning",
            "body": "Kick off in the console"
        }),
    )
    .v(2);
    let hgl_ai_kit::Answer::Reply(resp) = console
        .request(start_req, clock.now() + chrono::Duration::seconds(5))
        .await
        .unwrap()
    else {
        panic!("no reply");
    };
    let id = resp.body["value"]["id"].as_str().unwrap().to_owned();
    deliver_doc(&adapter, &id).await;
    let root = fake.items()[0].clone();
    let root_ts = root["ts"].as_str().unwrap();
    let ts = action_ts(&root, 100_000);
    let mut slack_reply = reply("reply", root_ts, &ts);
    slack_reply["payload"]["event"]["text"] = json!("Follow up from Slack");
    fake.state
        .posts
        .lock()
        .unwrap()
        .items
        .push(slack_reply["payload"]["event"].clone());
    fake.send(
        &adapter,
        vec![
            slack_reply.clone(),
            replace(slack_reply, "/envelope_id", json!("retry")),
        ],
    )
    .await;
    deliver_doc(&adapter, &id).await;
    let close_req = Draft::new(
        "req.owner.answer",
        json!({ "type": "close", "id": id, "user": "console-owner", "handle": "The Owner" }),
    )
    .v(2);
    console
        .request(close_req, clock.now() + chrono::Duration::seconds(5))
        .await
        .unwrap();
    deliver_doc(&adapter, &id).await;

    let permalink = format!(
        "https://qa.example.test/archives/CQA/p{}",
        root_ts.replace('.', "")
    );
    assert_eq!(
        adapter
            .doc_get::<String>(&adapter.cfg.link_key(&id))
            .await
            .unwrap()
            .map(|(link, _)| link),
        Some(permalink)
    );
    let thread = owner.get_thread(&id).await.unwrap();
    let messages: Vec<_> = thread
        .messages
        .iter()
        .map(|m| (m.source(), m.body.as_str()))
        .collect();
    assert_eq!(
        messages,
        [
            ("Console", "Kick off in the console"),
            ("Slack", "Follow up from Slack"),
            ("Console", "closed"),
        ]
    );
    let items = fake.items();
    assert_eq!(items.len(), 2, "one root and the native Slack reply");
    assert_eq!(items[0]["ts"], root_ts);
    assert_eq!(items[1]["thread_ts"], root_ts);
    assert_eq!(items[1]["text"], "Follow up from Slack");
    assert_eq!(
        items[0]["text"]
            .as_str()
            .unwrap()
            .matches("Kick off in the console")
            .count(),
        1
    );
    assert_terminal(&items[0], "Closed · Console");
    assert!(
        items[0]["blocks"]
            .to_string()
            .contains(&format!("{CONSOLE}/t/{id}"))
    );

    // 2. The other direction keeps a native Slack root, with controls in a bot reply.
    let native_ts = format!("{}.900000", clock.now().timestamp());
    let native = json!({
        "type": "app_mention", "ts": native_ts, "channel": "CDESIGN", "user": "UOWNER",
        "text": "<@UQABOT> Discuss the next release\nStart in Slack"
    });
    let start = json!({
        "type": "events_api", "envelope_id": "start",
        "payload": { "type": "event_callback", "team_id": "TQA", "event": native }
    });
    fake.state.posts.lock().unwrap().items.push(native);
    let start: Envelope = serde_json::from_value(start).unwrap();
    let second = fake.adapter(slack.clone()).await;
    // Two Socket Mode sessions receive the same callback before either posts controls.
    let (first, duplicate) =
        tokio::join!(adapter.ingest_event(&start), second.ingest_event(&start));
    first.unwrap();
    duplicate.unwrap();
    let id = adapter
        .thread_for("CDESIGN", &native_ts)
        .await
        .unwrap()
        .unwrap();
    assert!(
        adapter
            .thread_for("CQA", &native_ts)
            .await
            .unwrap()
            .is_none()
    );

    // Follow-up in Slack before controls are posted.
    let restarted = fake.adapter(slack.clone()).await;
    let ts = action_ts(&json!({"ts": native_ts}), 910_000);
    let mut follow = replace(
        reply("follow", &native_ts, &ts),
        "/payload/event/channel",
        json!("CDESIGN"),
    );
    follow["payload"]["event"]["text"] = json!("Refine the release plan");
    fake.send(&restarted, vec![follow.clone(), follow]).await;
    fake.lose_next_response();
    let name = format!("{THREAD_PREFIX}{id}");
    let doc = slack.doc_get(&name).await.unwrap().unwrap();
    assert!(adapter.deliver_thread(&name, &doc.value).await.is_err());
    elapse_recovery(&restarted, &restarted.root_key(&id)).await;
    deliver_doc(&restarted, &id).await;
    let thread = owner.get_thread(&id).await.unwrap();
    assert_eq!(thread.seat, "architect");
    assert_eq!(thread.messages.len(), 2);
    assert_eq!(thread.messages[1].body, "Refine the release plan");
    assert_eq!(thread.messages[0].source(), "Slack");
    let control = fake.items().last().unwrap().clone();
    assert_eq!(control["channel"], "CDESIGN");
    assert_eq!(control["thread_ts"], native_ts);
    assert!(!control["text"].as_str().unwrap().contains("Start in Slack"));
    assert_eq!(
        adapter
            .doc_get::<String>(&adapter.cfg.link_key(&id))
            .await
            .unwrap()
            .map(|(link, _)| link),
        Some(format!(
            "https://qa.example.test/archives/CDESIGN/p{}",
            native_ts.replace('.', "")
        ))
    );

    // Console continues in the design thread.
    let msg_req = Draft::new(
        "req.owner.answer",
        json!({
            "type": "owner_message", "id": id, "user": "console-owner",
            "handle": "The Owner", "body": "Continue in the console"
        }),
    )
    .v(2);
    let hgl_ai_kit::Answer::Reply(msg_reply) = console
        .request(msg_req, clock.now() + chrono::Duration::seconds(5))
        .await
        .unwrap()
    else {
        panic!("no reply");
    };
    let msg_req_id = msg_reply.body["id"].as_str().unwrap().to_owned();
    fake.lose_next_response();
    let doc = slack.doc_get(&name).await.unwrap().unwrap();
    assert!(adapter.deliver_thread(&name, &doc.value).await.is_err());
    elapse_recovery(
        &restarted,
        &restarted.key("out", &format!("msg-{id}-{msg_req_id}")),
    )
    .await;
    deliver_doc(&restarted, &id).await;
    deliver_doc(&restarted, &id).await;
    let continued = fake.items().last().unwrap().clone();
    assert_eq!(continued["channel"], "CDESIGN");
    assert_eq!(continued["thread_ts"], native_ts);
    assert!(
        continued["blocks"]
            .to_string()
            .contains(&format!("{CONSOLE}/t/{id}"))
    );
    let action = action_ts(&control, 950_000);
    fake.send(
        &adapter,
        vec![click("close-native", &control, "hgl_close", &action)],
    )
    .await;
    deliver_doc(&adapter, &id).await;
    let thread = owner.get_thread(&id).await.unwrap();
    assert_eq!(thread.state, ThreadState::Closed);
    assert_eq!(thread.messages.last().unwrap().source(), "Slack");
    assert_terminal(&fake.items()[3], "Closed · Slack");
    assert_eq!(
        fake.items().len(),
        5,
        "one control and one console reply in the design thread"
    );
}

#[tokio::test]
async fn socket_mode_retries_quick_disconnects_with_growing_delays() {
    let (mem, _clock) = memory_hub();
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(slack).await;
    let (delays_tx, mut delays_rx) = tokio::sync::mpsc::unbounded_channel();
    let disconnects = async {
        for min_ms in [500, 1000, 2000, 4000] {
            let (stream, _) = fake.listener.accept().await.unwrap();
            let mut ws = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(WsMessage::text(json!({"type": "disconnect"}).to_string()))
                .await
                .unwrap();
            let delay = delays_rx.recv().await.unwrap();
            assert!(
                delay >= Duration::from_millis(min_ms),
                "{delay:?} < {min_ms}ms"
            );
        }
    };
    tokio::select! {
        // test-sleeps: exception: hang guard around WebSocket reconnect backoff
        result = timeout(GUARD, disconnects) => result.unwrap(),
        () = adapter.socket_loop_with_sleep(|delay| {
            delays_tx.send(delay).unwrap();
            std::future::ready(())
        }) => panic!("Slack socket loop exited"),
    }
}

#[tokio::test]
async fn delivery_recovers_a_recreated_bucket_while_the_backlog_is_full() {
    let (mem, _) = memory_hub();
    let slack = Arc::new(mem.connect("slack"));
    let owner = mem.connect("owner");
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(slack.clone()).await;
    let filter = "doc.owner.thread.>";
    let name = "doc.owner.thread.q-00000001";
    let original = owner.doc_create(name, json!("before")).await.unwrap();
    let old_head = owner
        .doc_update(name, json!("old"), original)
        .await
        .unwrap();
    let (pulled, mut pulls) = tokio::sync::mpsc::unbounded_channel();
    let (sent, mut delivered) = tokio::sync::mpsc::unbounded_channel();
    let drive = adapter.drive_deliveries(
        filter,
        THREAD_PREFIX,
        || async {
            let watch = slack.doc_watch_all(THREAD_PREFIX).await?;
            let pulled = pulled.clone();
            Ok(watch
                .inspect(move |revision| {
                    if let Ok(doc) = revision {
                        pulled.send(doc.revision).unwrap();
                    }
                })
                .boxed())
        },
        async |doc| {
            sent.send(doc.clone()).unwrap();
            if doc.value == "new" {
                Ok(())
            } else {
                Err(RetryAfter(Duration::from_secs(90)).into())
            }
        },
    );
    tokio::time::pause();
    let replace_bucket = async {
        assert_eq!(delivered.recv().await.unwrap().value, "old");
        assert_eq!(pulls.recv().await.unwrap(), old_head);
        let mut revision = old_head;
        // 32 retained revisions, one handoff slot, then the blocked send.
        for _ in 1..34 {
            revision = owner
                .doc_update(name, json!("queued"), revision)
                .await
                .unwrap();
        }
        for _ in 1..34 {
            pulls.recv().await.unwrap();
        }
        mem.remake_stream("KV_doc_owner");
        owner.doc_create(name, json!("new")).await.unwrap();
        let new = delivered.recv().await.unwrap();
        assert_eq!(new.value, "new");
        assert!(new.revision.0 < old_head.0);
    };
    tokio::select! {
        // test-sleeps: exception: hang guard around recovery with a full delivery backlog
        result = timeout(GUARD, replace_bucket) => result.unwrap(),
        () = drive => panic!("the delivery driver stopped"),
    }
}

#[tokio::test]
async fn status_feed_recovers_a_post_without_blocking_qa() {
    let (mem, clock) = memory_hub();
    let owner = FakeOwner::start(&mem);
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let notifier: Arc<dyn Hub> = Arc::new(mem.connect("notifier"));
    let fake = FakeSlack::start().await;
    let through = clock.now().timestamp();
    let now_stamp = utc_stamp(clock.now());
    let key = format!("doc.slack.TQA.CSTATUS.digest.{through}");
    let batch = Digest {
        v: digest::VERSION,
        since: Some(through - 3600),
        through,
        reports: vec![Report {
            seq: 7,
            at: now_stamp.clone(),
            body: "Landed repo#1. Running repo#2. Blocked on repo#3.".into(),
        }],
        decisions: vec![Decision {
            thread: "q-00000001".into(),
            preview: "20261128T100000Z q-00000001 Owner: Proceed with repo#1".into(),
        }],
        questions: vec![Question {
            id: "q-00000001".into(),
            title: "Check the result".into(),
        }],
        train: vec![],
        conflicts: None,
        more_reports: 0,
        more_decisions: 0,
        more_questions: 0,
    };
    {
        let adapter = fake.adapter(slack.clone()).await;
        adapter.web.verify_channel("CSTATUS").await.unwrap();
        // Slack cannot write doc.notifier.report.
        assert!(matches!(
            slack
                .doc_create(REPORT_DOC, serde_json::to_value(&batch).unwrap())
                .await,
            Err(HubError::Denied { .. })
        ));
        // Version 1 (legacy) is skipped.
        let legacy = json!({
            "v": 1, "through": through - 7200, "reports": [],
            "decisions": [], "questions": [],
            "more_reports": 0, "more_decisions": 0, "more_questions": 0,
        });
        let rev = notifier.doc_create(REPORT_DOC, legacy).await.unwrap();
        let doc = slack.doc_get(REPORT_DOC).await.unwrap().unwrap();
        adapter.deliver_digest("CSTATUS", &doc.value).await.unwrap();
        assert!(fake.items().is_empty());

        // Empty checkpoint is skipped.
        let checkpoint = Digest {
            v: digest::VERSION,
            since: None,
            through: through - 3600,
            reports: vec![],
            decisions: vec![],
            questions: vec![],
            train: vec![],
            conflicts: None,
            more_reports: 0,
            more_decisions: 0,
            more_questions: 0,
        };
        let rev = notifier
            .doc_update(REPORT_DOC, serde_json::to_value(&checkpoint).unwrap(), rev)
            .await
            .unwrap();
        let doc = slack.doc_get(REPORT_DOC).await.unwrap().unwrap();
        adapter.deliver_digest("CSTATUS", &doc.value).await.unwrap();
        assert!(fake.items().is_empty());

        // Non-empty report with lost Slack response leaves pending receipt without blocking Q&A.
        notifier
            .doc_update(REPORT_DOC, serde_json::to_value(&batch).unwrap(), rev)
            .await
            .unwrap();
        fake.lose_next_response();
        let doc = slack.doc_get(REPORT_DOC).await.unwrap().unwrap();
        assert!(adapter.deliver_digest("CSTATUS", &doc.value).await.is_err());

        owner
            .put_thread(&open_question(
                "q-00000009",
                "Q&A still available",
                "Still running?",
                &now_stamp,
            ))
            .await;
        deliver_doc(&adapter, "q-00000009").await;
        assert_eq!(fake.items().len(), 2);
    }

    // Reconnect and recover the status digest without duplicating the Slack post.
    let slack_again: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let adapter = fake.adapter(slack_again.clone()).await;
    elapse_recovery(&adapter, &key).await;
    let doc = slack_again.doc_get(REPORT_DOC).await.unwrap().unwrap();
    adapter.deliver_digest("CSTATUS", &doc.value).await.unwrap();
    let posts = fake.items();
    assert_eq!(
        posts.len(),
        2,
        "a lost status receipt does not duplicate the post"
    );
    assert_eq!(posts[0]["channel"], "CSTATUS");
    assert!(posts[0].get("thread_ts").is_none());
    assert_eq!(posts[1]["channel"], "CQA");
    let body = posts[0]["text"].as_str().unwrap();
    for want in [
        "Landed repo#1",
        "Running repo#2",
        "Blocked on repo#3",
        "Proceed with repo#1",
        "Check the result",
    ] {
        assert!(body.contains(want), "{want}");
    }
    let blocks = posts[0]["blocks"].to_string();
    assert!(blocks.contains("https://console.example.com/#status-7"));
    assert!(blocks.contains("https://console.example.com/t/q-00000001"));

    // Replies in status_channel are ignored (outbound-only).
    let ts = posts[0]["ts"].as_str().unwrap();
    let secs = ts.split_once('.').unwrap().0;
    let before = owner.requests().len();
    fake.send(
        &adapter,
        vec![replace(
            reply("status-reply", ts, &format!("{secs}.100001")),
            "/payload/event/channel",
            json!("CSTATUS"),
        )],
    )
    .await;
    assert_eq!(owner.requests().len(), before);
}

#[tokio::test]
async fn a_permanent_slack_refusal_falls_back_to_text_and_does_not_block_the_next_digest() {
    let (mem, clock) = memory_hub();
    let slack: Arc<dyn Hub> = Arc::new(mem.connect("slack"));
    let notifier: Arc<dyn Hub> = Arc::new(mem.connect("notifier"));
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(slack).await;
    let through = clock.now().timestamp();
    let now_stamp = utc_stamp(clock.now());
    let batch = |through: i64, body: &str| Digest {
        v: digest::VERSION,
        since: None,
        through,
        reports: vec![Report {
            seq: 1,
            at: now_stamp.clone(),
            body: body.into(),
        }],
        decisions: vec![],
        questions: vec![],
        train: vec![],
        conflicts: None,
        more_reports: 0,
        more_decisions: 0,
        more_questions: 0,
    };
    // Slack permanently refuses the blocks of the first digest only.
    fake.state.posts.lock().unwrap().blocks_error_once = Some("invalid_blocks".into());
    let rev = notifier
        .doc_create(
            REPORT_DOC,
            serde_json::to_value(batch(through, "First digest")).unwrap(),
        )
        .await
        .unwrap();
    let drain = adapter.drain_status("CSTATUS");
    tokio::pin!(drain);
    let drive = async {
        fake.wait_items(1).await;
        notifier
            .doc_update(
                REPORT_DOC,
                serde_json::to_value(batch(through + 1, "Second digest")).unwrap(),
                rev,
            )
            .await
            .unwrap();
        fake.wait_items(2).await;
    };
    // test-sleeps: exception: hang guard around status watch delivery
    timeout(GUARD, async {
        tokio::select! {
            result = &mut drain => panic!("the status drain stopped: {result:?}"),
            () = drive => {}
        }
    })
    .await
    .expect("a permanently refused digest blocked the next one");
    let posts = fake.items();
    assert_eq!(posts.len(), 2);
    assert!(
        posts[0].get("blocks").is_none(),
        "the refused digest falls back to text: {}",
        posts[0]
    );
    let text = posts[0]["text"].as_str().unwrap();
    assert!(text.contains("First digest"), "{text}");
    assert!(text.contains("https://console.example.com/"), "{text}");
    assert!(
        posts[1]["blocks"].to_string().contains("Second digest"),
        "the next digest keeps its blocks: {}",
        posts[1]
    );
}
