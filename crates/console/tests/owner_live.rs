//! The owner channel end to end against a real `nats-server` with hub users: an agent
//! asks, the console folds and notifies, the signed-in owner answers in the console, and
//! the asker's inbox gets the answer from `owner`. A seat's forged answer is refused.
//! Integration tier only (hgl-ai#939, hgl-ai#305): compiled only under
//! `--features integration-tests`, where a missing `nats-server` fails the test.

#![cfg(feature = "integration-tests")]

mod common;

use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::routing::post;
use common::*;
use hgl_ai_bus::Bus;
use hgl_ai_config::Notify;
use hgl_ai_console::App;
use hgl_ai_owner::{self as owner, Ask, Body, Event, Priority, QOption, ThreadState};
use hgl_ai_proto::{Kind, Seat};

/// A fake ntfy topic that records each push.
async fn ntfy() -> (String, Arc<Mutex<Vec<(String, String, String)>>>) {
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let s = seen.clone();
    let app = axum::Router::new().route(
        "/hgl",
        post(move |h: axum::http::HeaderMap, body: String| {
            let s = s.clone();
            async move {
                let g = |k: &str| {
                    h.get(k)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string()
                };
                s.lock().unwrap().push((g("title"), g("click"), body));
                "ok"
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await });
    (format!("http://{addr}/hgl"), seen)
}

#[tokio::test]
async fn ask_answer_converse_and_refuse_forgery() {
    let Some(hub) = start_hub() else { return };
    let admin = Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let seat_bus = Bus::connect_with(&hub.url, Some(hub.creds["hub"].clone()))
        .await
        .unwrap();
    let console_bus = Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
        .await
        .unwrap();

    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    let (topic, pushes) = ntfy().await;
    h.cfg.console.as_mut().unwrap().notify = vec![Notify::Ntfy {
        url: topic,
        token_file: None,
    }];
    h.cfg.hub.url = hub.url.clone();
    h.cfg.github.controller = "claude".into();
    let app = Arc::new(App::new(h.cfg.clone()).unwrap());
    app.set_hub(Arc::new(console_bus));
    tokio::spawn(hgl_ai_console::service::start_background(app.clone()));
    let base = serve(app.clone()).await;
    let (mut b, _key) = signed_in(&base).await;
    let claude = Seat::new("claude").unwrap();
    let mut inbox = admin.inbox(&claude).await.unwrap();

    // The controller asks; the console folds it and pushes a p1 notification.
    let id = owner::ask(
        &seat_bus,
        &claude,
        Ask {
            title: "Pick the lowering rule".into(),
            priority: Priority::P1,
            issue: Some("hgl-compiler#980".into()),
            context: "Secret context that never leaves the console.".into(),
            question: "Which rule lowers first?".into(),
            options: vec![
                QOption::parse("a:The first").unwrap(),
                QOption::parse("b:The second").unwrap(),
            ],
            suggested: Some("a".into()),
        },
    )
    .await
    .unwrap();
    let question = admin.event_find(&id).await.unwrap().unwrap();
    assert_eq!(question.kind, hgl_ai_proto::EventKind::Question);
    assert_eq!(question.by, "claude");
    assert_eq!(question.repo.as_deref(), Some("hgl-compiler"));
    assert_eq!(question.task.as_ref().unwrap().issue, 980);
    assert!(
        !serde_json::to_string(&question)
            .unwrap()
            .contains("Secret context")
    );
    until("the fold", || async {
        owner::show(&seat_bus, &id).await.unwrap()
    })
    .await;
    let push = until("the push", || async {
        pushes.lock().unwrap().first().cloned()
    })
    .await;
    assert_eq!(push.0, "p1 question: Pick the lowering rule");
    assert_eq!(push.1, format!("{ORIGIN}/t/{id}"));
    assert!(
        !push.2.contains("Secret context"),
        "a notification never carries the context"
    );

    let questions: Value = b.get("/api/questions").await.json().await.unwrap();
    assert_eq!(questions["open"][0]["title"], "Pick the lowering rule");
    assert!(questions["open"][0].get("context").is_none());
    let token = b.csrf().await;
    let answer = format!("/api/threads/{id}/answer");
    assert_eq!(
        b.post_json(&answer, &json!({"csrf":"wrong","choice":"accept"}))
            .await
            .status(),
        403
    );
    let fields = json!({"csrf":token,"choice":"accept","note":"keep it simple","user":"impostor"});
    assert_eq!(
        b.post_json_from(&answer, &fields, "https://other.example")
            .await
            .status(),
        403
    );
    let unknown_option = format!("token=private-value {}", "x".repeat(1500));
    let rejected = b
        .post_json(
            &answer,
            &json!({"csrf":token,"choice":"option","option":unknown_option}),
        )
        .await;
    assert_eq!(rejected.status(), 400);
    let diagnostic: Value = rejected.json().await.unwrap();
    let diagnostic = diagnostic["error"].as_str().unwrap();
    assert!(diagnostic.len() <= 512 && !diagnostic.contains("private-value"));
    let r = b.post_json(&answer, &fields).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let t = owner::show(&seat_bus, &id).await.unwrap().unwrap();
    assert_eq!(t.state, ThreadState::Answered);
    assert_eq!(t.answer.as_ref().unwrap().user, "owner@example.com");

    let got = inbox.fetch(10, Duration::from_secs(5)).await.unwrap();
    let ans: Vec<_> = got.iter().filter(|d| d.note.kind == Kind::Answer).collect();
    assert_eq!(ans.len(), 1);
    let n = &ans[0].note;
    assert!(n.sender.is_owner());
    assert_eq!((n.repo.as_deref(), n.issue), (Some("hgl-compiler"), 980));
    assert_eq!(n.by.as_deref(), Some("This Dude"));
    assert!(
        n.body.starts_with("[owner] Answer from This Dude:")
            && n.body
                .contains("accept a: The first (note: keep it simple) [This Dude, ")
            && n.body.contains("`This Dude, 20"),
        "{}",
        n.body
    );
    assert_eq!(
        t.answer.as_ref().unwrap().handle.as_deref(),
        Some("This Dude")
    );
    for d in &got {
        d.ack().await.unwrap();
    }
    let log = owner::decisions_tail(&seat_bus, 5).await.unwrap();
    assert!(
        log.iter()
            .any(|l| l.contains(&id) && l.contains("This Dude (owner@example.com): accept a")),
        "{log:?}"
    );

    // A seat forges the owner's answer to a second question on the subject it may use.
    let id2 = owner::ask(
        &seat_bus,
        &claude,
        Ask {
            title: "Second".into(),
            priority: Priority::P3,
            issue: None,
            context: String::new(),
            question: "Q?".into(),
            options: vec![],
            suggested: None,
        },
    )
    .await
    .unwrap();
    until("the second fold", || async {
        owner::show(&seat_bus, &id2).await.unwrap()
    })
    .await;
    let forged = Event {
        v: 1,
        id: id2.clone(),
        sender: "owner".into(),
        user: Some("owner@example.com".into()),
        handle: Some("This Dude".into()),
        at: hgl_ai_proto::utc_now_stamp(),
        body: Body::Answer {
            choice: hgl_ai_owner::Choice::Reject,
            option: None,
            text: String::new(),
            note: String::new(),
        },
    };
    seat_bus
        .publish_event(
            &format!("hgl.console.thread.{id2}"),
            &serde_json::to_vec(&forged).unwrap(),
            "forged-1",
        )
        .await
        .unwrap();
    // A reply after it, so we know the forgery was folded (or refused) first.
    let seq = owner::reply(&seat_bus, &claude, &id2, "after the forgery")
        .await
        .unwrap();
    let t2 = until("the reply", || async {
        owner::show(&seat_bus, &id2)
            .await
            .unwrap()
            .filter(|t| t.seq >= seq)
    })
    .await;
    assert_eq!(t2.state, ThreadState::Open, "the forged answer was refused");
    assert!(t2.answer.is_none());
    assert_eq!(
        pushes.lock().unwrap().len(),
        1,
        "p3 shows only in the console"
    );

    // A conversation from the owner reaches the controller; its reply shows in the thread.
    let r = b
        .post_json(
            "/api/conversations",
            &json!({"csrf":token,"title":"Release timing","body":"Can we tag this week?"}),
        )
        .await;
    assert_eq!(r.status(), 200);
    let created: Value = r.json().await.unwrap();
    let cid = created["id"].as_str().unwrap().to_string();
    let loc = format!("/api/threads/{cid}");
    let got = inbox.fetch(10, Duration::from_secs(5)).await.unwrap();
    let conv = got
        .iter()
        .find(|d| d.note.body.contains("Can we tag this week?"))
        .expect("the controller's note");
    assert!(conv.note.sender.is_owner() && conv.note.kind == Kind::Note);
    for d in &got {
        d.ack().await.unwrap();
    }
    let seq = owner::reply(&seat_bus, &claude, &cid, "Thursday, after #980 lands.")
        .await
        .unwrap();
    until("the controller's reply", || async {
        owner::show(&seat_bus, &cid)
            .await
            .unwrap()
            .filter(|t| t.seq >= seq)
    })
    .await;
    let detail: Value = b.get(&loc).await.json().await.unwrap();
    assert_eq!(detail["messages"][0]["author"], "This Dude");
    assert_eq!(detail["messages"][0]["owner"], true);
    assert_eq!(detail["messages"][1]["body"], "Thursday, after #980 lands.");
    assert!(!detail.to_string().contains("owner@example"));
    let hits: Value = b
        .get("/api/conversations?kind=conversation&q=release&state=open")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(hits["count"], 1);
    assert_eq!(hits["threads"][0]["title"], "Release timing");

    let reply = b
        .post_json(
            &format!("{loc}/message"),
            &json!({"csrf":token,"body":"Thursday works."}),
        )
        .await;
    assert_eq!(reply.status(), 200);
    // Two console clients race on the same record. The fold's revision check permits
    // one close. A published loser can return 202 while its fold is refused.
    let mut other = Browser::new(&base);
    other.jar = b.jar.clone();
    let close = format!("{loc}/close");
    let payload = json!({"csrf":token});
    let (first, second) = tokio::join!(
        b.post_json(&close, &payload),
        other.post_json(&close, &payload)
    );
    let codes = [first.status().as_u16(), second.status().as_u16()];
    assert!(
        codes.contains(&200) && codes.iter().all(|s| matches!(s, 200 | 202 | 400)),
        "{codes:?}"
    );
    let detail: Value = b.get(&loc).await.json().await.unwrap();
    assert_eq!(detail["thread"]["state"], "closed");
    assert_eq!(detail["messages"][2]["body"], "Thursday works.");
    let messages = detail["messages"].as_array().unwrap();
    assert_eq!(messages.iter().filter(|m| m["body"] == "closed").count(), 1);

    let report_seq = owner::status_post(&seat_bus, &claude, "**Landed** hgl-compiler#980.")
        .await
        .unwrap();
    let reports: Value = b.get("/api/reports").await.json().await.unwrap();
    assert_eq!(reports[0]["seq"], report_seq.to_string());
    assert_eq!(reports[0]["sender"], "claude");
    assert_eq!(reports[0]["body"], "**Landed** hgl-compiler#980.");
    // The controller log parses existing lines: the owner's answer names its thread and
    // handle, and a judgement belongs to the configured controller seat.
    owner::decision_append(&seat_bus, "20261202T140000Z claude: a judgement of claude")
        .await
        .unwrap();
    owner::decision_append(&seat_bus, "20261202T140100Z doc2: another seat")
        .await
        .unwrap();
    let decisions: Value = b.get("/api/decisions").await.json().await.unwrap();
    let entries = decisions["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["source"] == "owner"
            && e["thread"] == id
            && e["author"] == "This Dude"
            && e["issue"] == "hgl-compiler#980"),
        "{decisions}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["source"] == "controller" && e["body"] == "a judgement of claude"),
        "{decisions}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["source"] == "other" && e["body"] == "another seat"),
        "{decisions}"
    );
    let owner_only: Value = b
        .get("/api/decisions?source=owner")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        owner_only["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["source"] == "owner"),
        "{owner_only}"
    );
    assert_eq!(b.get("/api/decisions?source=nobody").await.status(), 400);
    let one: Value = b
        .get("/api/decisions?limit=1&page=0")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(one["limit"], 1);
    assert_eq!(one["pages"], one["total"], "{one}");
    assert_eq!(one["entries"].as_array().unwrap().len(), 1, "{one}");
    assert!(one["entries"][0]["ordinal"].is_number(), "{one}");

    // The Runbook page's API reads the current document and its history as the console's
    // hub user, redacted and in revision order.
    let doc = |revision: u64, text: &str| {
        json!({
            "v": 1, "revision": revision, "author": "controller",
            "date": "20261202T140000Z", "source": "hgl-ai@abc skill/controller-runbook.md",
            "reason": "a reason", "text": text, "status_post_secs": 10_800,
        })
        .to_string()
    };
    admin
        .state_put(
            "controller.runbook.r1",
            &doc(1, "# Runbook\n\ntoken=synthetic-secret\n"),
        )
        .await
        .unwrap();
    admin
        .state_put(
            "controller.runbook.r2",
            &doc(2, "# Runbook 2\n\ntoken=synthetic-secret\n"),
        )
        .await
        .unwrap();
    admin
        .state_put(
            "controller.runbook",
            &doc(2, "# Runbook 2\n\ntoken=synthetic-secret\n"),
        )
        .await
        .unwrap();
    let runbook: Value = b.get("/api/runbook").await.json().await.unwrap();
    assert_eq!(runbook["current"]["revision"], 2, "{runbook}");
    assert_eq!(runbook["current"]["status_post_secs"], 10_800);
    assert!(
        !runbook.to_string().contains("synthetic-secret"),
        "a credential reached the page: {runbook}"
    );
    assert_eq!(runbook["history"][0]["revision"], 2, "{runbook}");
    assert_eq!(runbook["history"][1]["revision"], 1, "{runbook}");
    assert!(
        runbook["history"][0].get("text").is_none(),
        "history carries metadata only"
    );
    let first: Value = b.get("/api/runbook/1").await.json().await.unwrap();
    assert_eq!(first["key"], "controller.runbook.r1");
    assert!(
        first["text"].as_str().unwrap().contains("[redacted]"),
        "{first}"
    );
    for missing in [
        "/api/runbook/0",
        "/api/runbook/9",
        "/api/runbook/01",
        "/api/runbook/x",
    ] {
        assert_eq!(b.get(missing).await.status(), 404, "{missing}");
    }

    // The Screen rules page's API prints the listing the CLI prints, read as the console's
    // user: the fixed list, the rule without counts, redacted.
    let rule: hgl_ai_proto::screen::ScreenRule = serde_json::from_value(json!({
        "id": "progress", "kinds": ["note"], "roles": ["implementor"],
        "when": "Routine progress token=synthetic-secret.", "action": "close",
        "cites": "hgl-ai#185", "expires": "20300101T000000Z",
    }))
    .unwrap();
    admin.screen_rule_update(&rule, 0, None).await.unwrap();
    let listing: Value = b.get("/api/screen-rules").await.json().await.unwrap();
    let text = listing["text"].as_str().unwrap();
    assert_eq!(listing["rules"], 1, "{listing}");
    assert!(
        text.contains("## Always the main controller, at once"),
        "{text}"
    );
    assert!(text.contains("### progress (shadow, active)"), "{text}");
    assert!(
        !text.contains("Counts"),
        "no count is read, so none is shown: {text}"
    );
    assert!(
        !listing.to_string().contains("synthetic-secret"),
        "a credential reached the page: {listing}"
    );

    // The page's API counts open questions by priority, read as the console's user.
    let mut snap = serde_json::Value::Null;
    for _ in 0..150 {
        snap = b.get("/api/session").await.json().await.unwrap();
        if snap["open_questions"]["p3"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(snap["open_questions"]["p3"], 1, "{snap}");
}

/// A console restart keeps who is signed in and the pending p2 batch (both on the hub,
/// in `HGL_CONSOLE`); sign-out still ends a session. Seats cannot read it.
#[tokio::test]
async fn sessions_and_the_p2_batch_survive_a_restart() {
    let Some(hub) = start_hub() else { return };
    let admin = Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    h.cfg.hub.url = hub.url.clone();
    // A channel that takes nothing: an urgent notification stays undelivered.
    h.cfg.console.as_mut().unwrap().notify = vec![hgl_ai_config::Notify::Ntfy {
        url: "http://127.0.0.1:1/nobody".into(),
        token_file: None,
    }];
    let start = || async {
        let app = Arc::new(App::new(h.cfg.clone()).unwrap());
        let bus = Arc::new(
            Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
                .await
                .unwrap(),
        );
        app.set_hub(bus.clone());
        hgl_ai_console::service::restore(&app, &bus).await;
        let base = serve(app.clone()).await;
        (app, base)
    };

    let (first, base) = start().await;
    let (mut b, _key) = signed_in(&base).await;
    assert_eq!(b.get("/telemetry").await.status(), 200);
    let t = owner::Thread {
        id: "q-0000000a".into(),
        kind: owner::ThreadKind::Question,
        title: "Later".into(),
        issue: None,
        priority: Some(Priority::P2),
        state: ThreadState::Open,
        seat: "claude".into(),
        created_at: "20261127T000000Z".into(),
        updated_at: "20261127T000000Z".into(),
        context: String::new(),
        question: "q".into(),
        options: vec![],
        suggested: None,
        answer: None,
        messages: vec![],
        seq: 1,
        older: 0,
        cut: false,
    };
    assert!(hgl_ai_console::service::on_new_question(&first, &t).is_none());
    let mut urgent = t.clone();
    urgent.id = "q-0000000c".into();
    urgent.title = "Now".into();
    urgent.priority = Some(Priority::P1);
    hgl_ai_console::service::tell_new_question(&first, &urgent).await;
    assert!(hgl_ai_console::service::undelivered(&first).is_some());
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The console restarts: the same cookie is still signed in, the batch still waits.
    let (second, base2) = start().await;
    b.base = base2;
    assert_eq!(b.get("/telemetry").await.status(), 200, "still signed in");
    let info: Value = b.get("/api/session").await.json().await.unwrap();
    let page = info["notification_warning"].as_str().unwrap();
    assert!(
        page.contains("Not delivered yet") && page.contains("p1 Now"),
        "kept across the restart"
    );
    let batch = hgl_ai_console::service::p2_batch(&second).unwrap();
    assert_eq!(batch.title, "p2 question: Later");
    hgl_ai_console::service::p2_sent(&second, &["q-0000000a".into()]);

    // Seats cannot read the console's state.
    let seat_bus = Bus::connect_with(&hub.url, Some(hub.creds["hub"].clone()))
        .await
        .unwrap();
    let read = tokio::time::timeout(
        Duration::from_secs(8),
        seat_bus.console_list::<serde_json::Value>("session."),
    )
    .await;
    assert!(
        !matches!(read, Ok(Ok(ref v)) if !v.is_empty()),
        "a seat read the sessions"
    );

    // Sign-out reaches the hub: a third start does not bring the session back, and
    // the sent batch stays sent.
    let token = b.csrf().await;
    let before = b.jar.clone();
    let r = b
        .post_form("/auth/signout", &[("csrf", &token)], Some(ORIGIN))
        .await;
    assert_eq!(r.status(), 303);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (third, base3) = start().await;
    // Replay the cookie from before the sign-out.
    let mut old = Browser::new(&base3);
    old.jar = before;
    assert_eq!(
        old.get("/telemetry").await.status(),
        303,
        "signed out stays signed out"
    );
    assert!(
        hgl_ai_console::service::p2_batch(&third).is_none(),
        "the batch was sent"
    );
    // A question no longer open (here: not in HGL_THREADS at all) leaves the batch
    // before it is sent.
    let mut gone = t.clone();
    gone.id = "q-0000000b".into();
    hgl_ai_console::service::on_new_question(&third, &gone);
    assert!(!hgl_ai_console::service::p2_round(&third, third.hub().map(|b| &**b)).await);
    assert!(
        hgl_ai_console::service::p2_batch(&third).is_none(),
        "pruned"
    );
}

/// hgl-ai#586: a malformed `disk.notices` keeps its restore retrying without preventing
/// the console's HTTP listener from serving unrelated pages.
#[tokio::test]
async fn unreadable_disk_notices_do_not_block_http_startup() {
    let Some(hub) = start_hub() else { return };
    let admin = Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let console_bus = Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
        .await
        .unwrap();
    console_bus
        .console_put("disk.notices", &"not a disk-notice record")
        .await
        .unwrap();
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    h.cfg.hub.url = hub.url.clone();
    h.cfg.hub.token_file = hub.cred_files["console"].display().to_string();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    h.cfg.console.as_mut().unwrap().listen = format!("127.0.0.1:{port}");
    let server = tokio::spawn(hgl_ai_console::service::run(
        h.cfg.clone(),
        std::future::pending(),
    ));

    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/signin");
    let response = until("HTTP while disk restoration keeps failing", || async {
        client.get(&url).send().await.ok()
    })
    .await;
    assert_eq!(response.status(), 200);
    assert!(
        console_bus
            .console_get::<hgl_ai_console::DiskNotices>("disk.notices")
            .await
            .is_err(),
        "the key is still unreadable while HTTP works"
    );
    server.abort();
}

/// A healthy restart through `run` attaches the persisted sessions before the listener
/// accepts its first authenticated request, rather than redirecting once and recovering.
#[tokio::test]
async fn run_restores_sessions_before_the_first_request() {
    let Some(hub) = start_hub() else { return };
    let admin = Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let console_bus = Arc::new(
        Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
            .await
            .unwrap(),
    );
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    h.cfg.hub.url = hub.url.clone();
    h.cfg.hub.token_file = hub.cred_files["console"].display().to_string();

    let app = Arc::new(App::new(h.cfg.clone()).unwrap());
    app.set_hub(console_bus.clone());
    hgl_ai_console::service::restore(&app, &console_bus).await;
    let base = serve(app).await;
    let (mut browser, _key) = signed_in(&base).await;
    until("the persisted session", || async {
        let sessions = console_bus.console_list::<Value>("session.").await.unwrap();
        (!sessions.is_empty()).then_some(())
    })
    .await;

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    h.cfg.console.as_mut().unwrap().listen = addr.clone();
    let server = tokio::spawn(hgl_ai_console::service::run(
        h.cfg.clone(),
        std::future::pending(),
    ));
    until("the restarted listener", || async {
        tokio::net::TcpStream::connect(&addr).await.ok().map(|_| ())
    })
    .await;
    browser.base = format!("http://{addr}");
    assert_eq!(
        browser.get("/telemetry").await.status(),
        200,
        "the first request with the saved cookie succeeds"
    );
    server.abort();
}

/// hgl-ai#728 phase 3: a bridge's seat user publishes one turn record and the console's
/// hub user reads it; the telemetry viewer may neither publish nor read `HGL_TURNS`.
#[tokio::test]
async fn a_turn_record_is_read_by_the_console_only() {
    use hgl_ai_proto::turns::{
        RECORD_VERSION, TurnAction, TurnRecord, TurnRunbook, TurnTarget, TurnThinking, TurnTrigger,
    };
    use hgl_ai_proto::{Family, Kind, Role, Runtime, Seat};

    let Some(hub) = start_hub() else { return };
    let admin = Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let seat = Bus::connect_with(&hub.url, Some(hub.creds["hub"].clone()))
        .await
        .unwrap();
    let console = Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
        .await
        .unwrap();
    let viewer = Bus::connect_with(&hub.url, Some(hub.creds["viewer"].clone()))
        .await
        .unwrap();

    let controller = Seat::new("controller").unwrap();
    let record = TurnRecord {
        v: RECORD_VERSION,
        id: "20261202T143100Z-build-1-controller-4242-7".into(),
        host: "build-1".into(),
        seat: controller.clone(),
        role: Role::Controller,
        runtime: Runtime::Claude,
        family: Family::Claude,
        model: "claude-opus-5-5".into(),
        effort: Some("high".into()),
        target: TurnTarget::Tree {
            repo: "hgl-ai".into(),
            issue: 728,
            review: false,
        },
        started_at: "20261202T143100Z".into(),
        ended_at: "20261202T143512Z".into(),
        duration_ms: 252_000,
        outcome: "clean".into(),
        trigger: vec![TurnTrigger {
            seq: 1,
            delivery: 1,
            kind: Kind::Answer,
            from: Seat::owner(),
            to: controller,
            repo: Some("hgl-ai".into()),
            issue: 728,
            at: "20261202T143050Z".into(),
            preview: "Use a stream".into(),
        }],
        actions: vec![TurnAction::Command {
            at: "20261202T143300Z".into(),
            argv: "cargo test -p hgl-ai-console".into(),
            exit: Some(0),
        }],
        summary: Some("Landed #712.".into()),
        error: None,
        thinking: Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: "Weighed the two receipts.".into(),
            truncated: false,
        }),
        runbook: Some(TurnRunbook::new(0)),
        files_changed: 0,
    };
    let seq = seat.turn_put(&record).await.unwrap();
    assert!(seq > 0);

    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let msgs = console
        .history(hgl_ai_proto::STREAM_TURNS, "hgl.turns.record.>", since, 10)
        .await
        .unwrap();
    assert_eq!(msgs.len(), 1);
    let served: TurnRecord = serde_json::from_slice(&msgs[0].payload).unwrap();
    assert_eq!(served, record);
    assert_eq!(msgs[0].subject, record.subject());

    assert!(
        viewer
            .history(hgl_ai_proto::STREAM_TURNS, "hgl.turns.record.>", since, 10)
            .await
            .is_err(),
        "the viewer reads no turn records"
    );
    assert!(
        viewer.turn_put(&record).await.is_err(),
        "the viewer publishes no turn records"
    );
}

#[tokio::test]
async fn schedules_tab_lists_adds_triggers_and_removes_schedules() {
    use hgl_ai_bus::scheduler::{BusSchedulerBackend, SchedulerEngine};
    use hgl_ai_bus::timers::TimerStore;
    use hgl_ai_proto::timer::{DesiredSchedule, Schedule, ScheduleSource, ScheduleSpec, TimerName};

    let Some(hub) = start_hub() else { return };
    let admin = Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let console_bus = Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
        .await
        .unwrap();
    let sched_bus = Bus::connect_with(&hub.url, Some(hub.creds["scheduler"].clone()))
        .await
        .unwrap();

    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    h.cfg.hub.url = hub.url.clone();
    let app = Arc::new(App::new(h.cfg.clone()).unwrap());
    app.set_hub(Arc::new(console_bus));
    let base = serve(app.clone()).await;
    let (mut b, _key) = signed_in(&base).await;
    let token = b.csrf().await;

    // `/schedules` SPA route serves HTML when signed in.
    assert_eq!(b.get("/schedules").await.status(), 200);

    // Seed one configured schedule via scheduler role.
    let cfg_schedules = vec![DesiredSchedule {
        name: TimerName::new("watch").unwrap(),
        source: ScheduleSource::Config,
        spec: ScheduleSpec {
            schedule: Schedule::Every {
                period: 300,
                offset: 0,
            },
            not_after: 120,
            grace: 60,
        },
        registered_at: None,
    }];
    let store = TimerStore::try_acquire(&sched_bus, "hub-1:1")
        .await
        .unwrap();
    let mut backend = BusSchedulerBackend::new(&sched_bus, store);
    let mut engine = SchedulerEngine::new("hub-1:1", cfg_schedules);
    engine.step(&mut backend, 100).await.unwrap();

    // GET /api/schedules lists `watch` and heartbeat.
    let list: Value = b.get("/api/schedules").await.json().await.unwrap();
    assert_eq!(list["heartbeat"]["instance"], "hub-1:1");
    assert_eq!(list["schedules"].as_array().unwrap().len(), 1);
    assert_eq!(list["schedules"][0]["name"], "watch");
    assert_eq!(list["schedules"][0]["source"], "config");

    // CSRF mismatch is refused.
    assert_eq!(
        b.post_json(
            "/api/schedules",
            &json!({"csrf": "wrong", "name": "dyn", "kind": "every", "value": "1m"})
        )
        .await
        .status(),
        403
    );

    // Owner adds dynamic schedule `dyn`, and cannot overwrite config schedule `watch`.
    assert_eq!(
        b.post_json(
            "/api/schedules",
            &json!({"csrf": token, "name": "watch", "kind": "every", "value": "1m"})
        )
        .await
        .status(),
        409
    );
    let r = b
        .post_json(
            "/api/schedules",
            &json!({"csrf": token, "name": "dyn", "kind": "every", "value": "1m"}),
        )
        .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    engine.step(&mut backend, 110).await.unwrap();

    // Owner triggers `watch` manually; scheduler emits a manual tick on HGL_EVENTS.
    let r = b
        .post_json("/api/schedules/watch/trigger", &json!({"csrf": token}))
        .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let step = engine.step(&mut backend, 150).await.unwrap();
    assert_eq!(step.manual_ticks_published, 1);

    // Owner cannot remove config schedule `watch`, CAN remove dynamic schedule `dyn`.
    assert_eq!(
        b.post_json("/api/schedules/watch/remove", &json!({"csrf": token}))
            .await
            .status(),
        409
    );
    let r = b
        .post_json("/api/schedules/dyn/remove", &json!({"csrf": token}))
        .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    engine.step(&mut backend, 160).await.unwrap();

    let after: Value = b.get("/api/schedules").await.json().await.unwrap();
    assert_eq!(after["schedules"].as_array().unwrap().len(), 1);
    assert_eq!(after["schedules"][0]["name"], "watch");
    assert_eq!(after["schedules"][0]["seq"], 1);
    assert!(backend.into_store().release().await.unwrap());
}
