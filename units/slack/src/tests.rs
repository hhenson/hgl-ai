use std::os::unix::fs::PermissionsExt as _;

use hgl_ai_kit::clock::ScriptedClock;
use hgl_ai_kit::hub::memory::MemoryHub;

use super::*;
use crate::settings::{APP_TOKEN_FILE, BOT_TOKEN_FILE};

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
    assert!(
        owner_reply(
            &serde_json::from_value(good.clone()).unwrap(),
            &cfg,
            &bot,
            SLACK_TEXT_LIMIT
        )
        .is_some()
    );
    for (path, value) in refused() {
        let bad = replace(good.clone(), path, value);
        assert!(
            owner_reply(
                &serde_json::from_value(bad).unwrap(),
                &cfg,
                &bot,
                SLACK_TEXT_LIMIT
            )
            .is_none(),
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
    let parse = |env: Value, cfg: &Slack| {
        owner_topic(
            &serde_json::from_value(env).unwrap(),
            cfg,
            &bot,
            SLACK_TEXT_LIMIT,
        )
    };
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

crate::integration_items! {
    #[path = "../tests/support/slack.rs"]
    mod slack_fixture;
}
crate::integration_items!("src_tests.rs");

#[tokio::test]
async fn operating_rules_follow_document_changes() {
    let (memory, _) = memory_hub();
    let writer = memory.connect("rules");
    let reader = memory.connect("slack");
    let operating = crate::rules::Reader::default();
    let read = || operating.read(&reader, None);

    assert!(read().await.answer_seconds.is_none());
    let rev = writer
        .doc_create(
            RULES_DOC,
            json!({"slack": {"answer_seconds": 42, "timezone": "Asia/Dubai", "text_limit": 3}}),
        )
        .await
        .unwrap();
    let rules = read().await;
    assert_eq!(rules.answer_seconds.unwrap().get(), 42);
    assert_eq!(rules.timezone.unwrap().name(), "Asia/Dubai");
    assert_eq!(escaped_text("abcd", rules.text_limit()), "abc");
    assert_eq!(escaped_text("<", rules.text_limit()), ".");

    let rev = writer
        .doc_update(RULES_DOC, json!({"slack": {"answer_seconds": 12}}), rev)
        .await
        .unwrap();
    let rules = read().await;
    assert_eq!(rules.answer_seconds.unwrap().get(), 12);
    assert!(rules.timezone.is_none());
    assert_eq!(rules.text_limit(), SLACK_TEXT_LIMIT);

    let mut rev = rev;
    for value in [
        Value::Null,
        json!(7),
        json!([]),
        json!({"slack": {"answer_seconds": 121}}),
        json!({"slack": {"answer_seconds": 5, "timezone": "Invalid/Zone"}}),
        json!({"slack": {"web_timeout": 0}}),
    ] {
        rev = writer.doc_update(RULES_DOC, value, rev).await.unwrap();
        assert_eq!(read().await.answer_seconds.unwrap().get(), 12);
    }

    let gate = memory.gate(&format!("get:{RULES_DOC}"));
    let (refreshed, cached) = tokio::join!(read(), async {
        gate.reached().await;
        let cached = read().await;
        gate.open();
        cached
    });
    assert_eq!(refreshed.answer_seconds.unwrap().get(), 12);
    assert_eq!(cached.answer_seconds.unwrap().get(), 12);

    writer.doc_delete(RULES_DOC, rev).await.unwrap();
    assert!(read().await.answer_seconds.is_none());
}

#[test]
fn clipping_notice_only_replaces_text_that_exceeds_the_limit() {
    let suffix = "\n… (full text in hgl-ai)";
    assert_eq!(escaped_text("a", suffix.len()), "a");
    assert_eq!(escaped_text("<&", "&lt;&amp;".len()), "&lt;&amp;");
    assert_eq!(
        escaped_text(&format!("é<{}", "x".repeat(suffix.len())), suffix.len() + 3),
        format!("é{suffix}")
    );
}
