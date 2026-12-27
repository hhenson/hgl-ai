#![cfg(feature = "integration")]
//! The real `hgl-ai-slack` program on a live JetStream hub, with the reads that its
//! `unit.toml` gives it, and a local stand-in for Slack.
//!
//! Proof (hgl-ai#2402): with a stand-in for Slack, a question from an example thread is
//! shown and its answer becomes one `req.owner.answer`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::{SinkExt as _, StreamExt as _};
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::testing::layout::{LaidOut, Layout};
use hgl_ai_kit::{Answer, Clock as _, Draft, Hub, UtcClock};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use tokio_websockets::{Message as WsMessage, ServerBuilder};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

#[path = "../tests/support/slack.rs"]
mod slack_fixture;

const GUARD: Duration = Duration::from_secs(30);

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
        dir.with_file_name("bin").join("hgl-ai-slack")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-slack").into()
    }
}

fn layout() -> Layout {
    let unit = (
        "slack/unit.toml".to_owned(),
        include_str!("../unit.toml").to_owned(),
    );
    let layout = Layout::built().unwrap();
    layout.with_units(&[unit]).unwrap()
}

fn example(path: &str) -> Value {
    serde_json::from_str(&CONTRACTS[path]).unwrap()
}

#[derive(Default)]
struct StandInData {
    items: Vec<Value>,
    views: Vec<Value>,
    updates: usize,
}

#[derive(Clone)]
struct StandInState {
    socket_url: String,
    data: Arc<Mutex<StandInData>>,
    changed: Arc<Notify>,
}

struct StandIn {
    base: String,
    state: StandInState,
    ws_to_client: mpsc::UnboundedSender<Value>,
    ws_acks: mpsc::UnboundedReceiver<Value>,
    ws_connected: Arc<Notify>,
    ws_is_connected: Arc<std::sync::atomic::AtomicBool>,
    http: tokio::task::JoinHandle<()>,
    ws: tokio::task::JoinHandle<()>,
}

impl StandIn {
    async fn start() -> Self {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket_url = format!("ws://{}", ws_listener.local_addr().unwrap());
        let state = StandInState {
            socket_url,
            data: Arc::default(),
            changed: Arc::new(Notify::new()),
        };
        let (ws_to_client, mut ws_rx) = mpsc::unbounded_channel::<Value>();
        let (ack_tx, ws_acks) = mpsc::unbounded_channel::<Value>();
        let ws_connected = Arc::new(Notify::new());
        let ws_is_connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ws_conn_notify = ws_connected.clone();
        let ws_conn_flag = ws_is_connected.clone();
        let ws = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut socket = ServerBuilder::new().accept(stream).await.unwrap();
            socket
                .send(WsMessage::text(json!({ "type": "hello" }).to_string()))
                .await
                .unwrap();
            ws_conn_flag.store(true, std::sync::atomic::Ordering::Release);
            ws_conn_notify.notify_waiters();
            while let Some(envelope) = ws_rx.recv().await {
                socket
                    .send(WsMessage::text(envelope.to_string()))
                    .await
                    .unwrap();
                if let Some(Ok(frame)) = socket.next().await
                    && let Some(text) = frame.as_text()
                    && let Ok(val) = serde_json::from_str::<Value>(text)
                {
                    let _ = ack_tx.send(val);
                }
            }
        });
        let routes = Router::new()
            .route(
                "/auth.test",
                post(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer xoxb-test");
                    (
                        [(
                            "x-oauth-scopes",
                            "chat:write,groups:history,incoming-webhook,app_mentions:read",
                        )],
                        Json(json!({
                            "ok": true,
                            "team_id": "TQA",
                            "user_id": "UQABOT",
                            "bot_id": "BQABOT"
                        })),
                    )
                }),
            )
            .route(
                "/apps.connections.open",
                post(
                    |State(state): State<StandInState>, headers: HeaderMap| async move {
                        assert_eq!(headers["authorization"], "Bearer xapp-test");
                        Json(json!({ "ok": true, "url": state.socket_url }))
                    },
                ),
            )
            .route(
                "/conversations.history",
                get(
                    |State(state): State<StandInState>,
                     headers: HeaderMap,
                     Query(query): Query<BTreeMap<String, String>>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let items: Vec<_> = state
                            .data
                            .lock()
                            .unwrap()
                            .items
                            .iter()
                            .filter(|item| item["channel"] == query["channel"].as_str())
                            .cloned()
                            .collect();
                        Json(json!({ "ok": true, "messages": items, "has_more": false }))
                    },
                ),
            )
            .route(
                "/chat.getPermalink",
                get(
                    |headers: HeaderMap, Query(query): Query<BTreeMap<String, String>>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let channel = &query["channel"];
                        let ts = query["message_ts"].replace('.', "");
                        Json(json!({
                            "ok": true,
                            "permalink": format!("https://qa.example.test/archives/{channel}/p{ts}")
                        }))
                    },
                ),
            )
            .route(
                "/chat.postMessage",
                post(
                    |State(state): State<StandInState>,
                     headers: HeaderMap,
                     Json(mut body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let channel = body["channel"].as_str().unwrap().to_owned();
                        let mut data = state.data.lock().unwrap();
                        let ts = format!("1797552000.{:06}", data.items.len() + 1);
                        body["ts"] = json!(ts);
                        body["user"] = json!("UQABOT");
                        data.items.push(body);
                        drop(data);
                        state.changed.notify_waiters();
                        Json(json!({ "ok": true, "ts": ts, "channel": channel }))
                    },
                ),
            )
            .route(
                "/chat.update",
                post(
                    |State(state): State<StandInState>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        let mut data = state.data.lock().unwrap();
                        slack_fixture::update_message(&mut data.items, &body);
                        data.updates += 1;
                        drop(data);
                        state.changed.notify_waiters();
                        Json(json!({ "ok": true }))
                    },
                ),
            )
            .route(
                "/views.open",
                post(
                    |State(state): State<StandInState>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer xoxb-test");
                        state.data.lock().unwrap().views.push(body["view"].clone());
                        state.changed.notify_waiters();
                        Json(json!({ "ok": true }))
                    },
                ),
            )
            .with_state(state.clone());
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", http_listener.local_addr().unwrap());
        let http = tokio::spawn(async move { axum::serve(http_listener, routes).await.unwrap() });
        Self {
            base,
            state,
            ws_to_client,
            ws_acks,
            ws_connected,
            ws_is_connected,
            http,
            ws,
        }
    }

    async fn wait_until(&self, pred: impl Fn(&StandInData) -> bool) {
        loop {
            let saw = self.state.changed.notified();
            tokio::pin!(saw);
            if pred(&self.state.data.lock().unwrap()) {
                break;
            }
            saw.await;
        }
    }

    async fn wait_socket(&self) {
        loop {
            let saw = self.ws_connected.notified();
            tokio::pin!(saw);
            if self
                .ws_is_connected
                .load(std::sync::atomic::Ordering::Acquire)
            {
                break;
            }
            saw.await;
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.http.abort();
        self.ws.abort();
    }
}

#[tokio::test]
async fn an_example_question_is_shown_and_its_answer_becomes_one_req_owner_answer() {
    let live = LaidOut::start(
        &layout(),
        &["slack", "owner", "notifier", "rules", "operator"],
    )
    .await;
    let owner = live.connect("owner", Arc::new(UtcClock)).await.unwrap();
    let notifier = live.connect("notifier", Arc::new(UtcClock)).await.unwrap();
    let rules = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();

    // Seed consumed documents from contract examples.
    rules
        .doc_create(
            "doc.rules.rules",
            example("rules/doc.rules.v2.examples/ok/fleet.json"),
        )
        .await
        .unwrap();
    let answered_example = example("owner/doc.owner.thread.v1.examples/ok/question-answered.json");
    let mut open_thread = answered_example.clone();
    open_thread["state"] = json!("open");
    open_thread.as_object_mut().unwrap().remove("answer");
    open_thread["messages"] = json!([]);
    let thread_id = open_thread["id"].as_str().unwrap().to_owned();
    let thread_doc = format!("doc.owner.thread.{thread_id}");
    let rev = owner.doc_create(&thread_doc, open_thread).await.unwrap();
    notifier
        .doc_create(
            "doc.notifier.report",
            example("notifier/doc.notifier.report.v1.examples/ok/report.json"),
        )
        .await
        .unwrap();

    let mut stand_in = StandIn::start().await;
    let dir = OwnedDir::new("slack-integration").unwrap();
    let key = dir.path().join("slack.nk");
    fs::write(&key, live.credential("slack").render()).unwrap();
    let app_token = dir.path().join("slack-app.token");
    fs::write(&app_token, "xapp-test\n").unwrap();
    fs::set_permissions(&app_token, fs::Permissions::from_mode(0o600)).unwrap();
    let bot_token = dir.path().join("slack-bot.token");
    fs::write(&bot_token, "xoxb-test\n").unwrap();
    fs::set_permissions(&bot_token, fs::Permissions::from_mode(0o600)).unwrap();

    let host_file = dir.path().join("host.toml");
    let config = format!(
        "[slack]\nteam = \"TQA\"\nchannel = \"CQA\"\nstatus_channel = \"CSTATUS\"\n\
         user = \"UOWNER\"\nhandle = \"The Owner\"\napi_base = {:?}\n\
         permalink_origins = [\".example.test\"]\nconsole_url = \"https://console.example.com\"\n\
         [slack.hub]\nurl = {:?}\ncredential = {:?}\n",
        stand_in.base,
        live.url(),
        key
    );
    fs::write(&host_file, config).unwrap();

    let _daemon = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &host_file)
            .args(["serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );

    // Wait for Socket Mode connection and both initial posts (question in CQA, report in CSTATUS).
    // test-sleeps: exception: hang guard around live Slack stand-in startup and initial posts
    timeout(GUARD, async {
        stand_in.wait_socket().await;
        stand_in
            .wait_until(|d| {
                d.items.iter().any(|m| m["channel"] == "CQA")
                    && d.items.iter().any(|m| m["channel"] == "CSTATUS")
            })
            .await;
    })
    .await
    .expect("slack did not connect and post initial documents");

    // Health answers done and reports connected.
    let health = operator
        .request(
            Draft::new("req.slack.health", json!({})),
            UtcClock.now() + chrono::Duration::seconds(10),
        )
        .await
        .unwrap();
    let Answer::Reply(health_reply) = health else {
        panic!("no health reply");
    };
    assert_eq!(health_reply.body["state"], "done");
    let checks = health_reply.body["value"]["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "slack" && c["level"] == "ok"),
        "{checks:?}"
    );

    // Inspect the posted question and click "Accept suggestion".
    let root = stand_in
        .state
        .data
        .lock()
        .unwrap()
        .items
        .iter()
        .find(|m| m["channel"] == "CQA")
        .unwrap()
        .clone();
    assert!(
        root["text"]
            .as_str()
            .unwrap()
            .contains("Which rule lowers first?"),
        "{root}"
    );
    let block = root["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| {
            b["elements"]
                .as_array()
                .is_some_and(|els| els.iter().any(|el| el["action_id"] == "hgl_accept"))
        })
        .expect("accept button on posted question");
    let mut button = block["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| el["action_id"] == "hgl_accept")
        .unwrap()
        .clone();
    button["action_ts"] = json!("1797552001.000100");
    button["block_id"] = block["block_id"].clone();
    let click_env = json!({
        "type": "interactive",
        "envelope_id": "env-click-1",
        "payload": {
            "type": "block_actions",
            "team": { "id": "TQA" },
            "user": { "id": "UOWNER", "team_id": "TQA" },
            "channel": { "id": "CQA" },
            "trigger_id": "trigger-1",
            "container": { "type": "message", "channel_id": "CQA", "message_ts": root["ts"] },
            "message": { "ts": root["ts"], "user": "UQABOT" },
            "actions": [button]
        }
    });
    stand_in.ws_to_client.send(click_env).unwrap();
    // test-sleeps: exception: hang guard around Slack modal open and ack
    timeout(GUARD, async {
        let ack = stand_in.ws_acks.recv().await.unwrap();
        assert_eq!(ack, json!({ "envelope_id": "env-click-1" }));
        stand_in.wait_until(|d| !d.views.is_empty()).await;
    })
    .await
    .expect("modal did not open");

    let view = stand_in.state.data.lock().unwrap().views[0].clone();
    let submit_env = json!({
        "type": "interactive",
        "envelope_id": "env-submit-1",
        "accepts_response_payload": true,
        "payload": {
            "type": "view_submission",
            "team": { "id": "TQA" },
            "user": { "id": "UOWNER" },
            "view": {
                "callback_id": view["callback_id"],
                "private_metadata": view["private_metadata"],
                "state": { "values": { "note": { "note": { "value": "keep it simple" } } } }
            }
        }
    });

    // Listen for req.owner.answer on the real hub, send the modal submission, and verify.
    let mut asked = owner.requests("owner").await.unwrap();
    let mut stream = live
        .admin()
        .get_stream(hgl_ai_kit::hub::nats::REQUESTS)
        .await
        .unwrap();
    let before = stream.info().await.unwrap().state.last_sequence;
    let mut replay = submit_env.clone();
    replay["envelope_id"] = json!("env-submit-2");
    stand_in.ws_to_client.send(submit_env).unwrap();
    // test-sleeps: exception: hang guard around req.owner.answer delivery
    let delivery = timeout(GUARD, asked.next())
        .await
        .expect("no req.owner.answer arrived")
        .unwrap()
        .unwrap();
    let req = delivery.message.as_ref().unwrap();
    assert_eq!(req.env.kind, "req.owner.answer");
    assert_eq!(req.env.v, 2);
    assert_eq!(req.env.sender, "slack");
    assert_eq!(
        req.body,
        json!({
            "type": "answer",
            "id": thread_id,
            "choice": "accept",
            "note": "keep it simple",
            "user": "slack:TQA:UOWNER",
            "handle": "The Owner"
        })
    );
    owner
        .answer(
            req,
            json!({ "id": req.env.id, "state": "done", "value": { "id": thread_id } }),
        )
        .await
        .unwrap();
    // test-sleeps: exception: hang guard around submission and redelivery acks
    timeout(GUARD, async {
        let ack = stand_in.ws_acks.recv().await.unwrap();
        assert_eq!(ack, json!({ "envelope_id": "env-submit-1" }));
        stand_in.ws_to_client.send(replay).unwrap();
        let ack = stand_in.ws_acks.recv().await.unwrap();
        assert_eq!(ack, json!({ "envelope_id": "env-submit-2" }));
    })
    .await
    .expect("missing Slack submission acknowledgement");
    assert_eq!(stream.info().await.unwrap().state.last_sequence, before + 1);
    delivery.ack().await.unwrap();

    // Update the thread document to answered and verify Slack updates the root message.
    let mut answered = answered_example;
    answered["answer"]["user"] = json!("slack:TQA:UOWNER");
    answered["answer"]["handle"] = json!("The Owner");
    owner.doc_update(&thread_doc, answered, rev).await.unwrap();
    // test-sleeps: exception: hang guard around terminal root update
    timeout(GUARD, stand_in.wait_until(|d| d.updates >= 1))
        .await
        .expect("slack did not update the answered root");
    let updated = stand_in
        .state
        .data
        .lock()
        .unwrap()
        .items
        .iter()
        .find(|m| m["channel"] == "CQA")
        .unwrap()
        .clone();
    assert!(
        updated["text"]
            .as_str()
            .unwrap()
            .starts_with("Answered · Slack"),
        "{updated}"
    );
    assert!(
        updated["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["type"] != "actions")
    );
}
