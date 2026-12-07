use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use axum::{
    Json, Router,
    routing::{get, post},
};
#[cfg(feature = "integration-tests")]
use hgl_ai_bus::{Credential, Feed};
#[cfg(feature = "integration-tests")]
use hgl_ai_install::nats::{Auth, render_conf};
#[cfg(feature = "integration-tests")]
use hgl_ai_install::users::{Registry, Role};
#[cfg(feature = "integration-tests")]
use hgl_ai_owner::{Ask, Choice, Priority, QOption, ThreadState};
#[cfg(feature = "integration-tests")]
use hgl_ai_proto::{Kind, Note, STREAM_OWNER, parse_stamp};
#[cfg(feature = "integration-tests")]
use hgl_ai_test_hub::{HubOptions, TestHub};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
#[cfg(feature = "integration-tests")]
use tokio_websockets::ServerBuilder;

use super::*;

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
    let controller = Seat::new("ctl").unwrap();
    let id = conversation_id(&cfg.team, &topic.channel, &topic.ts);
    let subject = event::slack_subject(&id, &cfg.team, &topic.channel, "start_1720000000_123456");
    let start = Event {
        v: event::EVENT_VERSION,
        id,
        sender: OWNER.into(),
        user: Some("slack:TQA:UOWNER".into()),
        handle: Some(cfg.handle.clone()),
        at: utc_stamp(topic.at),
        body: topic.body,
    };
    let (thread, effects) = fold(None, &subject, 1, &start, &controller).unwrap();
    assert_eq!(thread.title, "Storage design");
    assert_eq!(thread.seat, "architect");
    assert_eq!(thread.messages[0].body, "Compare <formats> & costs");
    assert_eq!(effects.notes[0].recipient.as_str(), "architect");
    let reply = Event {
        body: Body::OwnerMessage {
            body: "Keep both".into(),
        },
        ..start
    };
    let (_, effects) = fold(Some(&thread), &reply.subject(), 2, &reply, &controller).unwrap();
    assert_eq!(effects.notes[0].recipient.as_str(), "architect");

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
    assert!(matches!(qa.body, Body::Start { seat: None, .. }));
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

/// A live hub for the cases that need one (integration tier, hgl-ai#939).
#[cfg(feature = "integration-tests")]
struct Hub {
    inner: TestHub,
    _dir: tempfile::TempDir,
    creds: BTreeMap<&'static str, Credential>,
}

#[cfg(feature = "integration-tests")]
impl Hub {
    fn start() -> Option<Self> {
        hgl_ai_test_hub::nats_server(true)?;
        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::default();
        let creds = [
            ("seat", Role::Seat),
            ("console", Role::Console),
            ("slack", Role::Slack),
            ("admin", Role::Admin),
        ]
        .into_iter()
        .map(|(id, role)| {
            let text = registry.issue(id, role, false).unwrap();
            (id, hgl_ai_bus::parse_credential(&text).unwrap().unwrap())
        })
        .collect();
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let conf = render_conf("127.0.0.1", 0, &store, &Auth::Users(&registry));
        let inner = HubOptions::conf(conf)
            .dir(dir.path())
            .require(true)
            .try_start()?;
        Some(Self {
            inner,
            _dir: dir,
            creds,
        })
    }

    /// Gracefully restart the hub on the same store and a fresh port (hgl-ai#196):
    /// [`Hub::bus`] reads the new endpoint.
    fn restart(&mut self) {
        self.inner.restart_graceful();
    }

    async fn bus(&self, id: &str) -> Bus {
        Bus::connect_with(self.inner.url(), Some(self.creds[id].clone()))
            .await
            .unwrap()
    }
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
}

#[derive(Clone)]
struct SlackState {
    socket_url: String,
    posts: Arc<Mutex<Posts>>,
}

struct FakeSlack {
    state: SlackState,
    base: String,
    #[cfg_attr(not(feature = "integration-tests"), allow(dead_code))]
    listener: TcpListener,
    http: JoinHandle<()>,
}

impl FakeSlack {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = SlackState {
            socket_url: format!("ws://{}", listener.local_addr().unwrap()),
            posts: Default::default(),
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
                            return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", after.to_string())]).into_response();
                        }
                        Json(json!({ "ok": true, "url": state.socket_url })).into_response()
                    },
                ),
            )
            .route("/chat.getPermalink", get(|headers: HeaderMap, Query(query): Query<BTreeMap<String, String>>| async move {
                assert_eq!(headers["authorization"], "Bearer xoxb-test");
                let channel = &query["channel"];
                assert!(["CQA", "CDESIGN"].contains(&channel.as_str()));
                let ts = query["message_ts"].replace('.', "");
                Json(json!({"ok":true, "permalink": format!("https://qa.example.test/archives/{channel}/p{ts}") }))
            }))
            .route(
                "/auth.test",
                post(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer xoxb-test");
                    (
                        [("x-oauth-scopes", "chat:write,groups:history,incoming-webhook,app_mentions:read")],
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
                        let timestamp = Utc::now().timestamp() + std::mem::take(&mut posts.next_post_skew);
                        let ts = format!("{timestamp}.{:06}", posts.items.len() + 1);
                        body["ts"] = json!(ts);
                        body["user"] = json!("UQABOT");
                        posts.items.push(body);
                        if std::mem::take(&mut posts.lose_response) {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        Json(json!({ "ok":true, "ts":ts, "channel":channel })).into_response()
                    },
                ),
            )
            .route(
                "/chat.update",
                post(
                    |State(state): State<SlackState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");

                        assert_eq!(body["mrkdwn"], false);
                        let mut posts = state.posts.lock().unwrap();
                        let item = posts.items.iter_mut().find(|item| item["channel"] == body["channel"] && item["ts"] == body["ts"]).unwrap();
                        for name in ["text", "blocks", "metadata"] {
                            item[name] = body[name].clone();
                        }
                        posts.updates += 1;
                        if std::mem::take(&mut posts.lose_response) {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        Json(json!({ "ok":true })).into_response()
                    },
                ),
            )
            .route(
                "/views.open",
                post(
                    |State(state): State<SlackState>, headers: HeaderMap, Json(body): Json<Value>| async move {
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

    #[cfg(feature = "integration-tests")]
    async fn adapter<'a>(&self, bus: &'a Bus) -> Adapter<'a> {
        Adapter::new(
            bus,
            settings(),
            Seat::new("seat").unwrap(),
            "https://console.example.com".into(),
            OwnerTimeZone::default(),
            Web::new(
                self.base.clone(),
                vec![".example.test".into()],
                "xapp-test".into(),
                "xoxb-test".into(),
            )
            .unwrap(),
        )
        .await
        .unwrap()
    }

    #[cfg(feature = "integration-tests")]
    fn lose_next_response(&self) {
        self.state.posts.lock().unwrap().lose_response = true;
    }

    #[cfg(feature = "integration-tests")]
    fn items(&self) -> Vec<Value> {
        self.state.posts.lock().unwrap().items.clone()
    }

    #[cfg(feature = "integration-tests")]
    async fn send(&self, adapter: &Adapter<'_>, envelopes: Vec<Value>) {
        let server = async {
            let (stream, _) = self.listener.accept().await.unwrap();
            let mut ws = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(Message::text(json!({"type":"hello"}).to_string()))
                .await
                .unwrap();
            for envelope in envelopes {
                ws.send(Message::text(envelope.to_string())).await.unwrap();
                let ack = ws.next().await.unwrap().unwrap();
                let ack: Value = serde_json::from_str(ack.as_text().unwrap()).unwrap();
                assert_eq!(ack, json!({"envelope_id": envelope["envelope_id"]}));
            }
            ws.send(Message::close(None, "")).await.unwrap();
        };
        let mut connected = None;
        let ((), result) = timeout(Duration::from_secs(5), async {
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

#[cfg(feature = "integration-tests")]
async fn next(feed: &mut Feed) -> StreamMsg {
    feed.next(Duration::from_secs(3))
        .await
        .unwrap()
        .expect("event in durable feed")
}

#[cfg(feature = "integration-tests")]
async fn elapse_recovery(adapter: &Adapter<'_>, key: &str) {
    let (mut attempt, rev) = adapter
        .bus
        .slack_get::<Delivery>(key)
        .await
        .unwrap()
        .unwrap();
    attempt.attempted -= RETRY_AFTER + 1;
    adapter.bus.slack_put(key, &attempt, rev).await.unwrap();
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn question_and_replies_survive_slack_and_jetstream_restart() {
    let Some(mut hub) = Hub::start() else {
        return;
    };
    let fake = FakeSlack::start().await;
    let asker = Seat::new("seat").unwrap();
    let question;
    let root;
    let first;
    {
        hub.bus("admin").await.provision().await.unwrap();
        let slack = hub.bus("slack").await;
        let adapter = fake.adapter(&slack).await;
        let mut feed = adapter.open_feed().await.unwrap();
        question = hgl_ai_owner::ask(
            &hub.bus("seat").await,
            &asker,
            Ask {
                title: "Pick a colour".into(),
                priority: Priority::P2,
                issue: Some("repo#1".into()),
                context: "The console has the record.".into(),
                question: "Blue or green?".into(),
                options: vec![QOption {
                    label: "a".into(),
                    line: "Blue".into(),
                }],
                suggested: Some("a".into()),
            },
        )
        .await
        .unwrap();
        fake.state.posts.lock().unwrap().next_post_skew = -120;
        fake.lose_next_response();
        let ask = next(&mut feed).await;
        assert!(adapter.deliver(&ask).await.is_err());
        ask.nak(Duration::from_millis(10)).await.unwrap();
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
            slack
                .slack_get::<String>(&adapter.key("thread", &timestamp_key(&root)))
                .await
                .unwrap()
                .is_none()
        );
        first = format!("{}.100000", root.split_once('.').unwrap().0);
        // The Web API receipt was lost. The owner's immediate reply still maps to the
        // durable question attempt, and refusals leave no owner event.
        let mut invalid = Vec::new();
        for (path, value) in refused() {
            invalid.push(replace(reply("reject", &root, &first), path, value));
        }
        invalid.push(reply("unmapped", "1720000000.000001", &first));
        fake.send(&adapter, invalid).await;
        let admin = hub.bus("admin").await;
        assert!(
            admin
                .history(
                    STREAM_OWNER,
                    hgl_ai_proto::SLACK_OWNER_FILTER,
                    DateTime::UNIX_EPOCH,
                    10
                )
                .await
                .unwrap()
                .is_empty()
        );
        fake.send(&adapter, vec![reply("first", &root, &first)])
            .await;
    }

    hub.restart();
    let slack = hub.bus("slack").await;
    let adapter = fake.adapter(&slack).await;
    let mut feed = adapter.open_feed().await.unwrap();
    let ask = next(&mut feed).await;
    elapse_recovery(&adapter, &adapter.root_key(&question)).await;
    adapter.deliver(&ask).await.unwrap();
    ask.ack().await.unwrap();
    assert_eq!(
        fake.items().len(),
        1,
        "recover the posted root instead of posting on restart"
    );
    assert_eq!(
        adapter.thread_for("CQA", &root).await.unwrap().as_deref(),
        Some(question.as_str())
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
    let console = hub.bus("console").await;
    let mut console_feed = console
        .owner_feed(
            "console",
            vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")],
        )
        .await
        .unwrap();
    for _ in 0..3 {
        let event = next(&mut console_feed).await;
        assert!(matches!(
            hgl_ai_owner::apply(&console, &asker, &event).await.unwrap(),
            hgl_ai_owner::Applied::Folded { .. }
        ));
        event.ack().await.unwrap();
    }
    assert!(
        console_feed
            .next(Duration::from_millis(200))
            .await
            .unwrap()
            .is_none()
    );
    let thread = hgl_ai_owner::show(&console, &question)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.state, ThreadState::Open);
    assert_eq!(thread.messages.len(), 2);
    assert!(
        thread
            .messages
            .iter()
            .all(|m| m.handle.as_deref() == Some("The Owner") && m.body == "Close the question")
    );
    let seat_bus = hub.bus("seat").await;
    let (mut partial, revision) = console
        .thread_get::<hgl_ai_owner::Thread>(&question)
        .await
        .unwrap()
        .unwrap();
    partial.older = partial.messages.len() as u64;
    partial.messages.clear();
    console
        .thread_put(&question, &partial, revision)
        .await
        .unwrap();
    let rebuilt = hgl_ai_owner::show_full(&seat_bus, &question)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rebuilt.messages, thread.messages,
        "Slack events survive a full thread replay"
    );
    let mut inbox = seat_bus.inbox(&asker).await.unwrap();
    assert_eq!(
        inbox.fetch(2, Duration::from_secs(1)).await.unwrap().len(),
        2,
        "identical Slack replies within a second deliver distinct owner notes"
    );
    let slack_subject = event::slack_subject(&question, "TQA", "CQA", &timestamp_key(&first));
    let forged = Event {
        v: event::EVENT_VERSION,
        id: question.clone(),
        sender: OWNER.into(),
        user: None,
        handle: None,
        at: hgl_ai_proto::utc_now_stamp(),
        body: Body::Start {
            seat: None,
            title: "Forged".into(),
            issue: None,
            body: "Not allowed".into(),
        },
    };
    let encoded = serde_json::to_vec(&forged).unwrap();
    assert!(matches!(
        slack
            .publish_event(&forged.subject(), &encoded, &forged.msg_id())
            .await,
        Err(BusError::Denied { .. })
    ));
    assert!(matches!(
        seat_bus.publish_slack_event(&slack_subject, &encoded).await,
        Err(BusError::Denied { .. })
    ));
    assert!(matches!(
        slack
            .send(&Note::new(
                Seat::owner(),
                asker.clone(),
                Kind::Note,
                "forged"
            ))
            .await,
        Err(BusError::Denied { .. })
    ));
    assert!(slack.thread_put(&question, &thread, 0).await.is_err());
    assert!(
        hgl_ai_owner::fold(
            Some(&thread),
            &slack_subject,
            thread.seq + 1,
            &forged,
            &asker
        )
        .is_err()
    );

    hgl_ai_owner::owner_event(
        &console,
        &asker,
        &question,
        "console-owner",
        Some("The Owner"),
        Body::OwnerMessage {
            body: "Follow-up from the console".into(),
        },
    )
    .await
    .unwrap();
    hgl_ai_owner::reply(&seat_bus, &asker, &question, "Follow-up from the asker")
        .await
        .unwrap();
    for _ in 0..2 {
        let native_reply = next(&mut feed).await;
        adapter.deliver(&native_reply).await.unwrap();
        native_reply.ack().await.unwrap();
    }
    let from_console = next(&mut feed).await;
    fake.lose_next_response();
    assert!(adapter.deliver(&from_console).await.is_err());
    let history_calls = fake.state.posts.lock().unwrap().history_calls;
    assert!(
        adapter
            .deliver(&from_console)
            .await
            .unwrap_err()
            .downcast_ref::<RetryAfter>()
            .is_some()
    );
    assert_eq!(
        fake.state.posts.lock().unwrap().history_calls,
        history_calls
    );
    let event: Event = serde_json::from_slice(&from_console.payload).unwrap();
    elapse_recovery(&adapter, &adapter.key("out", &event.msg_id())).await;
    adapter.deliver(&from_console).await.unwrap();
    from_console.ack().await.unwrap();
    let from_seat = next(&mut feed).await;
    adapter.deliver(&from_seat).await.unwrap();
    adapter.deliver(&from_seat).await.unwrap();
    from_seat.ack().await.unwrap();
    let items = fake.items();
    assert_eq!(items.len(), 3);
    assert_eq!(items[1]["thread_ts"], root);
    assert_eq!(
        items[1]["text"],
        "The Owner · Console\nFollow-up from the console"
    );
    assert_eq!(items[2]["thread_ts"], root);
    assert_eq!(items[2]["text"], "seat · hgl-ai\nFollow-up from the asker");

    let forged = Event {
        v: event::EVENT_VERSION,
        id: question,
        sender: asker.to_string(),
        at: hgl_ai_proto::utc_now_stamp(),
        user: None,
        handle: Some("The Owner".into()),
        body: Body::Message {
            body: "Forged author".into(),
        },
    };
    let message = StreamMsg::detached(
        10_000,
        &forged.subject(),
        serde_json::to_vec(&forged).unwrap(),
    );
    adapter.deliver(&message).await.unwrap();
    assert_eq!(
        fake.items(),
        items,
        "Slack refuses an agent event with an owner handle"
    );
}

#[cfg(feature = "integration-tests")]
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

#[cfg(feature = "integration-tests")]
fn action_ts(root: &Value, micros: u32) -> String {
    let (seconds, _) = root["ts"].as_str().unwrap().split_once('.').unwrap();
    format!("{seconds}.{micros:06}")
}

#[cfg(feature = "integration-tests")]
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

#[cfg(feature = "integration-tests")]
async fn fold_next(console: &Bus, feed: &mut Feed, controller: &Seat) -> Thread {
    let msg = next(feed).await;
    let hgl_ai_owner::Applied::Folded { thread, .. } =
        hgl_ai_owner::apply(console, controller, &msg)
            .await
            .unwrap()
    else {
        panic!("refused event at {}", msg.seq);
    };
    msg.ack().await.unwrap();
    *thread
}

#[cfg(feature = "integration-tests")]
async fn deliver_next(adapter: &Adapter<'_>, feed: &mut Feed) -> u64 {
    let msg = next(feed).await;
    adapter.deliver(&msg).await.unwrap();
    msg.ack().await.unwrap();
    msg.seq
}

#[cfg(feature = "integration-tests")]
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

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn slack_and_console_share_owner_actions_once() {
    let Some(hub) = Hub::start() else {
        return;
    };
    let admin = hub.bus("admin").await;
    admin.provision().await.unwrap();
    let slack = hub.bus("slack").await;
    let console = hub.bus("console").await;
    let seat = hub.bus("seat").await;
    let controller = Seat::new("seat").unwrap();
    let fake = FakeSlack::start().await;
    let mut adapter = fake.adapter(&slack).await;
    adapter.timezone = serde_json::from_str("\"Asia/Dubai\"").unwrap();
    let mut outbound = adapter.open_feed().await.unwrap();
    let mut inbound = console
        .owner_feed(
            hgl_ai_owner::FEED,
            vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")],
        )
        .await
        .unwrap();

    for from_slack in [true, false] {
        let (id, _) = hgl_ai_owner::start_conversation(
            &console,
            &controller,
            "console-owner",
            Some("The Owner"),
            "Project",
            None,
            "Hello",
        )
        .await
        .unwrap();
        assert_eq!(
            fold_next(&console, &mut inbound, &controller).await.state,
            ThreadState::Open
        );
        deliver_next(&adapter, &mut outbound).await;
        let root = fake.items().last().unwrap().clone();
        let ts = action_ts(&root, 100_000);
        let close = click("close", &root, "hgl_close", &ts);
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
            assert!(
                inbound
                    .next(Duration::from_millis(100))
                    .await
                    .unwrap()
                    .is_none()
            );
            fake.send(
                &adapter,
                vec![
                    close.clone(),
                    replace(close.clone(), "/envelope_id", json!("retry")),
                ],
            )
            .await;
        } else {
            hgl_ai_owner::owner_event(
                &console,
                &controller,
                &id,
                "console-owner",
                Some("The Owner"),
                Body::Close,
            )
            .await
            .unwrap();
        }
        let thread = fold_next(&console, &mut inbound, &controller).await;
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
        assert_eq!(
            hgl_ai_owner::show_full(&console, &id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ThreadState::Closed
        );

        // Slack applied the edit but the receipt was lost. A new adapter reconciles
        // the same root by its terminal event marker before acknowledging the feed.
        let updates = fake.state.posts.lock().unwrap().updates;
        fake.lose_next_response();
        let msg = next(&mut outbound).await;
        assert!(adapter.deliver(&msg).await.is_err());
        let restarted = fake.adapter(&slack).await;
        elapse_recovery(&restarted, &restarted.key("state", &id)).await;
        restarted.deliver(&msg).await.unwrap();
        restarted.deliver(&msg).await.unwrap();
        msg.ack().await.unwrap();
        let edited = fake.items().last().unwrap().clone();
        assert_eq!(edited["ts"], root["ts"]);
        assert_terminal(&edited, "Closed");
        assert_eq!(fake.state.posts.lock().unwrap().updates, updates + 1);

        // A retry or stale click after the edit leaves the same console and Slack state.
        fake.send(&restarted, vec![close]).await;
        assert!(
            inbound
                .next(Duration::from_millis(100))
                .await
                .unwrap()
                .is_none()
        );
    }

    for (choice, action) in [
        (Choice::Option, "hgl_option_a"),
        (Choice::Other, "hgl_answer"),
        (Choice::Accept, "hgl_accept"),
        (Choice::Reject, "hgl_reject"),
    ] {
        let id = hgl_ai_owner::ask(
            &seat,
            &controller,
            Ask {
                title: format!("Pick a colour ({choice})"),
                priority: Priority::P3,
                issue: None,
                context: String::new(),
                question: "Which colour?".into(),
                options: vec![QOption {
                    label: "a".into(),
                    line: "Blue".into(),
                }],
                suggested: Some("a".into()),
            },
        )
        .await
        .unwrap();
        fold_next(&console, &mut inbound, &controller).await;
        deliver_next(&adapter, &mut outbound).await;
        let root = fake.items().last().unwrap().clone();
        if choice == Choice::Reject {
            // The console's formal answer also edits the Slack root.
            hgl_ai_owner::owner_event(
                &console,
                &controller,
                &id,
                "console-owner",
                Some("The Owner"),
                Body::Answer {
                    choice,
                    option: None,
                    text: String::new(),
                    note: "Thanks".into(),
                },
            )
            .await
            .unwrap();
        } else {
            let ts = action_ts(&root, 200_000);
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
        let answer = fold_next(&console, &mut inbound, &controller)
            .await
            .answer
            .unwrap();
        assert_eq!(answer.choice, choice);
        assert_eq!(answer.note, "Thanks");
        match choice {
            Choice::Accept | Choice::Option => assert_eq!(answer.option.as_deref(), Some("a")),
            Choice::Other => assert_eq!(answer.text, "Green"),
            Choice::Reject => {}
        }
        deliver_next(&adapter, &mut outbound).await;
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
        assert!(
            inbound
                .next(Duration::from_millis(100))
                .await
                .unwrap()
                .is_none()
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

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "current_thread")]
async fn socket_startup_failure_is_recorded_until_connection_succeeds() {
    let Some(hub) = Hub::start() else {
        return;
    };
    hub.bus("admin").await.provision().await.unwrap();
    let slack = hub.bus("slack").await;
    let reader = hub.bus("seat").await;
    let fake = FakeSlack::start().await;
    fake.state.posts.lock().unwrap().socket_error = Some("missing_scope".into());
    let adapter = fake.adapter(&slack).await;
    let key = hgl_ai_proto::SLACK_STARTUP_KEY;
    let exercise = async {
        loop {
            if let Some(status) = reader.state_get(key).await.unwrap() {
                assert!(status.value.contains("missing_scope"), "{}", status.value);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        fake.state.posts.lock().unwrap().socket_error = None;
        let (stream, _) = fake.listener.accept().await.unwrap();
        let _socket = ServerBuilder::new().accept(stream).await.unwrap();
        loop {
            if reader
                .state_get(key)
                .await
                .unwrap()
                .is_some_and(|s| s.value == "ok")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = adapter.socket_loop_with_sleep(|_| sleep(Duration::from_millis(20))) => panic!("socket loop stopped"),
            () = exercise => (),
        }
    }).await.expect("startup status did not follow Socket Mode connection");
}

#[cfg(feature = "integration-tests")]
thread_local! {
    static LOGS: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "integration-tests")]
struct ThreadLog;

#[cfg(feature = "integration-tests")]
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
#[cfg(feature = "integration-tests")]
struct LogCapture;

#[cfg(feature = "integration-tests")]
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

#[cfg(feature = "integration-tests")]
impl Drop for LogCapture {
    fn drop(&mut self) {
        LOGS.with(|logs| *logs.borrow_mut() = None);
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "current_thread")]
async fn startup_retry_logs_and_persists_error_then_clears_it() {
    let Some(hub) = Hub::start() else {
        return;
    };
    hub.bus("admin").await.provision().await.unwrap();
    let slack = hub.bus("slack").await;
    let seat = hub.bus("seat").await;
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
    let error = Adapter::new(
        &slack,
        settings(),
        Seat::new("seat").unwrap(),
        "https://console.example.com".into(),
        OwnerTimeZone::default(),
        web,
    )
    .await
    .err()
    .expect("design channel must be readable at startup");
    let logs = LogCapture::start();
    startup_failure(&slack, &mut Backoff::default(), &error).await;
    let logged = logs.text();
    assert!(logged.contains("Slack adapter startup: checking [slack] design_channel: checking access to the private Slack channel: conversations.history: missing_scope"), "{logged}");
    assert!(!logged.contains("xoxb-") && !logged.contains("xapp-"));
    let key = hgl_ai_proto::SLACK_STARTUP_KEY;
    let status = seat.state_get(key).await.unwrap().unwrap().value;
    assert!(status.contains("design_channel") && status.contains("missing_scope"));
    slack
        .slack_put("TQA.CQA.thread.123", &"private", 0)
        .await
        .unwrap();
    assert!(
        seat.slack_get::<String>("TQA.CQA.thread.123")
            .await
            .is_err()
    );
    assert!(record_startup(&slack, None).await);
    assert_eq!(seat.state_get(key).await.unwrap().unwrap().value, "ok");
    let denied = hub.bus("console").await;
    assert!(!record_startup(&denied, None).await);
    let logged = logs.text();
    assert!(
        logged.contains("could not write Slack startup status to the hub:"),
        "{logged}"
    );
    let clearing = clear_startup(&denied);
    let progress = async {
        sleep(Duration::from_millis(50)).await;
        true
    };
    let ((), progressed) = tokio::join!(
        async {
            assert!(timeout(Duration::from_millis(300), clearing).await.is_err());
        },
        progress
    );
    assert!(
        progressed,
        "a refused status write must not block adapter work"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "current_thread")]
async fn record_startup_logs_denial_after_concurrent_unscoped_failure() {
    let Some(hub) = Hub::start() else {
        return;
    };
    hub.bus("admin").await.provision().await.unwrap();
    let denied = hub.bus("console").await;
    let other_denied = hub.bus("console").await;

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
            assert!(!record_startup(&other_denied, None).await);
            done_worker.wait();
        });
    });

    ready.wait();
    done.wait();
    worker.join().unwrap();

    assert!(!record_startup(&denied, None).await);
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
    assert!((Duration::from_secs(80)..=Duration::from_secs(90)).contains(&after));
    assert_eq!(fake.state.posts.lock().unwrap().socket_opens, 1);
    // Slack limits by method, so a throttled socket open does not block auth.test.
    web.identify().await.unwrap();
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn switch_between_slack_and_console_on_one_conversation() {
    use hgl_ai_config::{Config, Console, Person, User};
    use hgl_ai_console::{
        App,
        auth::{Session, session_key},
    };
    use reqwest::header::{COOKIE, ORIGIN};

    const CONSOLE: &str = "https://console.example.com";
    let Some(hub) = Hub::start() else {
        return;
    };
    hub.bus("admin").await.provision().await.unwrap();
    let slack = hub.bus("slack").await;
    let console = Arc::new(hub.bus("console").await);
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(&slack).await;
    let mut outbound = adapter.open_feed().await.unwrap();

    let mut cfg = Config::new("hub");
    cfg.github.controller = "seat".into();
    cfg.paths.data_dir = hub._dir.path().join("console-data").display().to_string();
    cfg.slack = Some(settings());
    cfg.console = Some(Console {
        url: CONSOLE.into(),
        users: vec![User::Person(Person {
            email: "owner@example.com".into(),
            handle: Some("The Owner".into()),
            github: None,
            apple: None,
            google: None,
        })],
        ..Console::default()
    });
    let app = Arc::new(App::new(cfg).unwrap());
    app.set_hub(console.clone());
    hgl_ai_console::service::start_background(app.clone()).await;
    let session = Session {
        id: "test-session".into(),
        user: "owner@example.com".into(),
        via: "passkey".into(),
        csrf: "csrf-token".into(),
        expires_at: Utc::now().timestamp() + 60,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.auth
        .attach(vec![(session_key(&session.id), session.clone())], tx);
    let cookie = app
        .auth
        .session_cookie(&session)
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, hgl_ai_console::router(app))
            .await
            .unwrap()
    });
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = client
        .post(format!("{base}/api/conversations"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, CONSOLE)
        .json(&json!({"csrf":session.csrf, "title":"Release planning", "body":"Kick off in the console"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let created: Value = response.json().await.unwrap();
    let id = created["id"].as_str().unwrap();
    deliver_next(&adapter, &mut outbound).await;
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
    let reply_seq = deliver_next(&adapter, &mut outbound).await;
    assert!(
        hgl_ai_owner::wait_folded(&console, id, reply_seq, Duration::from_secs(3))
            .await
            .unwrap()
            .is_some_and(|t| t.seq >= reply_seq)
    );
    let response = client
        .post(format!("{base}/api/threads/{id}/close"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, CONSOLE)
        .json(&json!({"csrf":session.csrf}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    deliver_next(&adapter, &mut outbound).await;

    let detail: Value = client
        .get(format!("{base}/api/threads/{id}"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let permalink = format!(
        "https://qa.example.test/archives/CQA/p{}",
        root_ts.replace('.', "")
    );
    assert_eq!(detail["slack"], permalink);
    let messages: Vec<_> = detail["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["source"].as_str().unwrap(), m["body"].as_str().unwrap()))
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

    // The other direction keeps a native Slack root, with controls in a bot reply.
    let native_ts = format!("{}.900000", Utc::now().timestamp());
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
    let second = fake.adapter(&slack).await;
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

    // Restart after the start is durable and before a reverse mapping exists.
    let restarted = fake.adapter(&slack).await;
    let ts = action_ts(&json!({"ts": native_ts}), 910_000);
    let mut follow = replace(
        reply("follow", &native_ts, &ts),
        "/payload/event/channel",
        json!("CDESIGN"),
    );
    follow["payload"]["event"]["text"] = json!("Refine the release plan");
    fake.send(&restarted, vec![follow.clone(), follow]).await;
    let start_msg = next(&mut outbound).await;
    fake.lose_next_response();
    assert!(adapter.deliver(&start_msg).await.is_err());
    elapse_recovery(&restarted, &restarted.root_key(&id)).await;
    restarted.deliver(&start_msg).await.unwrap();
    start_msg.ack().await.unwrap();
    let start_seq = deliver_next(&restarted, &mut outbound).await;
    let thread = hgl_ai_owner::wait_folded(&console, &id, start_seq, Duration::from_secs(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.seat, "architect");
    assert_eq!(thread.messages.len(), 2);
    assert_eq!(thread.messages[1].body, "Refine the release plan");
    assert_eq!(thread.messages[0].source(), "Slack");
    let control = fake.items().last().unwrap().clone();
    assert_eq!(control["channel"], "CDESIGN");
    assert_eq!(control["thread_ts"], native_ts);
    assert!(!control["text"].as_str().unwrap().contains("Start in Slack"));
    let detail: Value = client
        .get(format!("{base}/api/threads/{id}"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        detail["slack"],
        format!(
            "https://qa.example.test/archives/CDESIGN/p{}",
            native_ts.replace('.', "")
        )
    );
    let answer = client
        .post(format!("{base}/api/threads/{id}/message"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, CONSOLE)
        .json(&json!({"csrf":session.csrf, "body":"Continue in the console"}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let reply_msg = next(&mut outbound).await;
    fake.lose_next_response();
    assert!(adapter.deliver(&reply_msg).await.is_err());
    let event: Event = serde_json::from_slice(&reply_msg.payload).unwrap();
    elapse_recovery(&restarted, &restarted.key("out", &event.msg_id())).await;
    restarted.deliver(&reply_msg).await.unwrap();
    restarted.deliver(&reply_msg).await.unwrap();
    reply_msg.ack().await.unwrap();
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
    let close_seq = deliver_next(&adapter, &mut outbound).await;
    let thread = hgl_ai_owner::wait_folded(&console, &id, close_seq, Duration::from_secs(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.state, ThreadState::Closed);
    assert_eq!(thread.messages.last().unwrap().source(), "Slack");
    assert_terminal(&fake.items()[3], "Closed · Slack");
    assert_eq!(
        fake.items().len(),
        5,
        "one control and one console reply in the design thread"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn socket_mode_retries_quick_disconnects_with_growing_delays() {
    let Some(hub) = Hub::start() else {
        return;
    };
    let slack = hub.bus("slack").await;
    let fake = FakeSlack::start().await;
    let adapter = fake.adapter(&slack).await;
    let (delays_tx, mut delays_rx) = tokio::sync::mpsc::unbounded_channel();
    let disconnects = async {
        for min_ms in [500, 1000, 2000, 4000] {
            let (stream, _) = fake.listener.accept().await.unwrap();
            let mut ws = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(Message::text(json!({"type": "disconnect"}).to_string()))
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
        result = timeout(Duration::from_secs(12), disconnects) => result.unwrap(),
        () = adapter.socket_loop_with_sleep(|delay| {
            delays_tx.send(delay).unwrap();
            std::future::ready(())
        }) => panic!("Slack socket loop exited"),
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn status_feed_recovers_a_post_without_blocking_qa() {
    use hgl_ai_owner::digest::{self, Decision, Digest, Question, Report};

    let Some(mut hub) = Hub::start() else {
        return;
    };
    let fake = FakeSlack::start().await;
    let subject = digest::subject("TQA", "CSTATUS");
    let through = Utc::now().timestamp();
    let key = format!("TQA.CSTATUS.digest.{through}");
    let batch = Digest {
        v: digest::VERSION,
        since: Some(through - 3600),
        through,
        reports: vec![Report {
            seq: 7,
            at: hgl_ai_proto::utc_now_stamp(),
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
    let payload = serde_json::to_vec(&batch).unwrap();
    {
        hub.bus("admin").await.provision().await.unwrap();
        let slack = hub.bus("slack").await;
        let seat_bus = hub.bus("seat").await;
        let adapter = fake.adapter(&slack).await;
        adapter.web.verify_channel("CSTATUS").await.unwrap();
        for bus in [&slack, &seat_bus] {
            assert!(matches!(
                bus.publish_event_after(&subject, &payload, 0).await,
                Err(BusError::Denied { .. })
            ));
        }
        let mut status = adapter.open_status_feed("CSTATUS").await.unwrap();
        let mut qa = adapter.open_feed().await.unwrap();
        let console = hub.bus("console").await;
        let legacy = json!({
            "v": 1, "through": through - 7200, "reports": [],
            "decisions": ["q-00000001 owner@example.com"], "questions": [],
            "more_reports": 0, "more_decisions": 0, "more_questions": 0,
        });
        let legacy = console
            .publish_event_after(&subject, &serde_json::to_vec(&legacy).unwrap(), 0)
            .await
            .unwrap();
        let old = next(&mut status).await;
        adapter.deliver_digest("CSTATUS", &old).await.unwrap();
        old.ack().await.unwrap();
        assert!(fake.items().is_empty());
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
        let checkpoint = console
            .publish_event_after(
                &subject,
                &serde_json::to_vec(&checkpoint).unwrap(),
                legacy.seq,
            )
            .await
            .unwrap();
        let empty = next(&mut status).await;
        adapter.deliver_digest("CSTATUS", &empty).await.unwrap();
        empty.ack().await.unwrap();
        assert!(fake.items().is_empty());
        console
            .publish_event_after(&subject, &payload, checkpoint.seq)
            .await
            .unwrap();
        console
            .publish_event_after(&digest::subject("TQA", "COTHER"), &payload, 0)
            .await
            .unwrap();
        fake.lose_next_response();
        let digest = next(&mut status).await;
        assert!(adapter.deliver_digest("CSTATUS", &digest).await.is_err());
        digest.nak(Duration::from_millis(10)).await.unwrap();

        hgl_ai_owner::ask(
            &seat_bus,
            &adapter.controller,
            Ask {
                title: "Q&A still available".into(),
                priority: Priority::P3,
                issue: None,
                context: String::new(),
                question: "Still running?".into(),
                options: vec![],
                suggested: None,
            },
        )
        .await
        .unwrap();
        deliver_next(&adapter, &mut qa).await;
        assert_eq!(fake.items().len(), 2);
    }

    hub.restart();
    let slack = hub.bus("slack").await;
    let adapter = fake.adapter(&slack).await;
    let mut status = adapter.open_status_feed("CSTATUS").await.unwrap();
    let persisted = next(&mut status).await;
    elapse_recovery(&adapter, &key).await;
    adapter.deliver_digest("CSTATUS", &persisted).await.unwrap();
    persisted.ack().await.unwrap();
    assert!(
        status
            .next(Duration::from_millis(200))
            .await
            .unwrap()
            .is_none()
    );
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
    let ts = posts[0]["ts"].as_str().unwrap();
    let secs = ts.split_once('.').unwrap().0;
    fake.send(
        &adapter,
        vec![replace(
            reply("status-reply", ts, &format!("{secs}.100001")),
            "/payload/event/channel",
            json!("CSTATUS"),
        )],
    )
    .await;
    assert!(
        hub.bus("admin")
            .await
            .history(STREAM_OWNER, SLACK_OWNER_FILTER, DateTime::UNIX_EPOCH, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_permanent_slack_refusal_falls_back_to_text_and_does_not_block_the_next_digest() {
    use hgl_ai_owner::digest::{self, Digest, Report};

    let Some(hub) = Hub::start() else {
        return;
    };
    let fake = FakeSlack::start().await;
    let subject = digest::subject("TQA", "CSTATUS");
    let through = Utc::now().timestamp();
    let batch = |through: i64, body: &str| Digest {
        v: digest::VERSION,
        since: None,
        through,
        reports: vec![Report {
            seq: 1,
            at: hgl_ai_proto::utc_now_stamp(),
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
    hub.bus("admin").await.provision().await.unwrap();
    let slack = hub.bus("slack").await;
    let adapter = fake.adapter(&slack).await;
    let console = hub.bus("console").await;
    // Slack permanently refuses the blocks of the first digest only.
    fake.state.posts.lock().unwrap().blocks_error_once = Some("invalid_blocks".into());
    let first = console
        .publish_event_after(
            &subject,
            &serde_json::to_vec(&batch(through, "First digest")).unwrap(),
            0,
        )
        .await
        .unwrap();
    console
        .publish_event_after(
            &subject,
            &serde_json::to_vec(&batch(through + 1, "Second digest")).unwrap(),
            first.seq,
        )
        .await
        .unwrap();
    let drain = adapter.drain_feed(Some("CSTATUS"));
    tokio::pin!(drain);
    let delivered = async {
        while fake.items().len() < 2 {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(Duration::from_secs(20), async {
        tokio::select! {
            result = &mut drain => panic!("the status drain stopped: {result:?}"),
            () = delivered => {}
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
