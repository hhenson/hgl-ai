//! The adaptor program with the kit's JetStream layout and a loopback API. A Mac has the
//! client alone, which starts no adaptor.
#![cfg(target_os = "linux")]
#[path = "live/http.rs"]
mod http;
#[path = "live/ready.rs"]
mod ready;
#[path = "live/receiver.rs"]
mod receiver;
#[path = "live/standby.rs"]
mod standby;
#[path = "live/turn.rs"]
mod turn;

use axum::{Router, routing::get};
use futures::StreamExt;
use hgl_ai_kit::{
    Deliveries, Hub, Message, UtcClock,
    testing::layout::{LaidOut, Layout},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    net::TcpListener,
    process::{Child, Command},
};

/// The built command: `bin/hgl-ai-forge` beside the pack's `tests/`, else Cargo's. A
/// pack without it fails; it never falls back to the build that made it.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/hgl-ai-forge");
    }
    env!("CARGO_BIN_EXE_hgl-ai-forge").into()
}

/// A new file that only its owner reads.
fn private(dir: &Path, name: &str, text: &str) -> PathBuf {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    path
}

/// The host file of an adaptor for `owner/demo` on the API `base`, and its webhook address,
/// which is free. `ready` is its `[[forge.ready]]` rows.
fn host_file(
    hub: &LaidOut,
    dir: &Path,
    base: &str,
    events: &[&str],
    ready: Value,
) -> (PathBuf, String) {
    let hook = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", hook.local_addr().unwrap());
    let settings = json!({"forge":{
        "hub":{"url":hub.url(),"credential":private(dir,"key",&hub.credential("forge").render())},
        "url":url,"api_base":base,"owner":"owner","repositories":["demo"],"main_branch":"main",
        "review_bot":"advisory","events":events,"ready":ready,
        "find":{"dir":dir.join("copy"),"pace_ms":1},
        "token_file":private(dir,"token","fixture"),"secret_file":private(dir,"sign",SECRET)
    }});
    let file = private(dir, "host.toml", &toml::to_string(&settings).unwrap());
    (file, url)
}

/// The adaptor's program with this host file.
fn adaptor(host_file: &Path) -> Child {
    Command::new(program())
        .env("HGL_AI_HOST_FILE", host_file)
        .env("HGL_AI_LOG", "info")
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// What `story` gives, while the program runs.
async fn beside<T>(child: &mut Child, story: impl Future<Output = T>) -> T {
    tokio::select! {
        status = child.wait() => panic!("adaptor exited {status:?}"),
        done = story => done,
    }
}

async fn next(events: &mut Deliveries, kind: &str) -> Message {
    let d = events.next().await.unwrap().unwrap();
    d.ack().await.unwrap();
    let m = d.message.unwrap();
    assert_eq!(m.env.kind, format!("evt.forge.{kind}"));
    m
}

const SECRET: &str = "fixture signing key";
fn sign(body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

async fn post(
    client: &reqwest::Client,
    url: &str,
    event: &str,
    payload: Value,
    valid: bool,
) -> u16 {
    let body = payload.to_string();
    client
        .post(url)
        .header("x-forgejo-event", event)
        .header(
            "x-forgejo-signature",
            sign(if valid { &body } else { "another body" }),
        )
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn signed_deliveries_after_catch_up_and_restart() {
    let layout = Layout::from_files(include!(concat!(env!("OUT_DIR"), "/layout.rs"))).unwrap();
    let hub = LaidOut::start(
        &layout,
        &[
            "forge",
            "state",
            "bridge.host-a",
            "bridge.host-b",
            "operator",
            "lander",
            "coordinator",
        ],
    )
    .await;
    let operator = hub.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let reader = hub.connect("state", Arc::new(UtcClock)).await.unwrap();
    let lander = hub.connect("lander", Arc::new(UtcClock)).await.unwrap();
    let coordinator = hub
        .connect("coordinator", Arc::new(UtcClock))
        .await
        .unwrap();
    let forge = hub.connect("forge", Arc::new(UtcClock)).await.unwrap();
    let mut events = reader
        .consume("observe", &["evt.forge.>".into()])
        .await
        .unwrap();
    let date = "2026-12-18T17:00:00Z";
    let issue = json!({"number":12,"state":"open","title":"First","body":"details","labels":[],"created_at":date,"updated_at":date});
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", api.local_addr().unwrap());
    let item = issue.to_string();
    let reading = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let started = reading.clone();
    let initial = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_read = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let reset = first_read.clone();
    let proceed = release.clone();
    let first_list = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let router = Router::new()
        .route(
            "/api/v1/repos/owner/demo/issues",
            get(move |uri: axum::http::Uri| async move {
                // The full read of the copy of the texts.
                if uri.query().is_some_and(|q| q.contains("state=all")) {
                    return ([("x-total-count", "0")], "[]");
                }
                // An issue closes between pages on the first startup.
                if first_list.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return ([("x-total-count", "2")], r#"[{"number":11}]"#);
                }
                if uri.query().is_some_and(|q| q.contains("page=2")) {
                    return ([("x-total-count", "1")], "[]");
                }
                reset.store(true, std::sync::atomic::Ordering::SeqCst);
                ([("x-total-count", "1")], r#"[{"number":12}]"#)
            }),
        )
        .route(
            "/api/v1/repos/owner/demo/issues/12",
            get(move || async move {
                if first_read.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    started.notify_one();
                    proceed.notified().await;
                    if initial.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        let mut stale: Value = serde_json::from_str(&item).unwrap();
                        stale["title"] = json!("before the concurrent change");
                        return stale.to_string();
                    }
                }
                item
            }),
        );
    let router = router
        .route(
            "/api/v1/repos/owner/demo",
            get(|| async { json!({"private":true,"internal":false}).to_string() }),
        )
        .route(
            "/api/v1/repos/owner/demo/issues/comments",
            get(|| async { ([("x-total-count", "0")], "[]") }),
        );
    let router = router.route(
        "/api/v1/repos/owner/demo/issues/comments/4",
        get(move || async move { json!({"id":4,"body":"two","updated_at":date}).to_string() }),
    );
    // Neither item was in the startup scan. The merged PR's source
    // branch has advanced beyond the preserved pull ref.
    let router = router
        .route(
            "/api/v1/repos/owner/demo/issues/99",
            get(move || async move {
                json!({"number":99,"state":"open","title":"New","created_at":date,"updated_at":date,
                "repository":{"full_name":"owner/demo"},
                "labels":[{"id":1,"name":"ready"},{"id":2,"name":"risk:sensitive"}]})
                .to_string()
            }),
        )
        .route(
            "/api/v1/repos/owner/demo/pulls/40",
            get(move || async move {
                json!({"number":40,"state":"closed","merged":true,"head":{"sha":"c".repeat(40)},
                "updated_at":date,"labels":[]})
                .to_string()
            }),
        )
        .route(
            "/api/v1/repos/owner/demo/git/refs/pull/40/head",
            get(|| async {
                json!([{"ref":"refs/pull/40/head","object":{"type":"commit","sha":"a".repeat(40)}}])
                    .to_string()
            }),
        );
    let unavailable = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (labels, mut written) = tokio::sync::mpsc::unbounded_channel();
    let router = ready::routes(router, unavailable.clone(), labels);
    let bridge = hub
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    ready::bind(&bridge).await;
    let stranger = hub
        .connect("bridge.host-b", Arc::new(UtcClock))
        .await
        .unwrap();
    let server = tokio::spawn(async move { axum::serve(api, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let private = |name: &str, text: &str| private(dir.path(), name, text);
    let subscribed = [
        "issues",
        "issue_label",
        "issue_comment",
        "pull_request_label",
        "pull_request_review",
    ];
    let rows =
        json!([{"repo":"demo","writer_id":7,"scope":[{"label":"ready","paths":["units/demo/"]}]}]);
    let (config, url) = host_file(&hub, dir.path(), &base, &subscribed, rows);
    let settings = json!({"hub":{"url":hub.url(),
        "credential":private("operator",&hub.credential("operator").render())}});
    let caller = private("caller.toml", &toml::to_string(&settings).unwrap());
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let repo = json!({"full_name":"owner/demo"});
    let comment =
        json!({"repository":repo,"action":"created","issue":issue,"comment":{"id":4,"body":"one"}});
    for first in [true, false] {
        if !first {
            ready::old_forge(&forge, &coordinator, &bridge, 3).await;
        }
        let mut child = Command::new(program())
            .env("HGL_AI_HOST_FILE", &config)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let story = async {
            reading.notified().await;
            // Hold the REST read for issue 12 while its comment arrives.
            assert_eq!(
                post(&client, &url, "issue_comment", comment.clone(), true).await,
                204
            );
            if first {
                assert_eq!(next(&mut events, "comment").await.body["comment"], 4);
            }
            release.notify_one();
            if first {
                let opened = next(&mut events, "issue").await;
                assert_eq!(opened.body["kind"], "issue-opened");
                assert_eq!(opened.body["title"], "First");
                assert_eq!(
                    next(&mut events, "issue").await.body["kind"],
                    "issue-labelled"
                );
            }
            next(&mut events, "up").await;
            let opened = json!({"repository":repo,"issue":{"number":99},"action":"opened"});
            let labels =
                json!({"repository":repo,"pull_request":{"number":40},"action":"label_updated"});
            assert_eq!(post(&client, &url, "issues", opened, true).await, 204);
            assert_eq!(post(&client, &url, "pull_request", labels, true).await, 204);
            if first {
                assert_eq!(
                    next(&mut events, "issue").await.body["kind"],
                    "issue-opened"
                );
                let labelled = next(&mut events, "issue").await;
                assert_eq!(labelled.body["kind"], "issue-labelled");
                assert_eq!(labelled.body["names"], json!(["ready", "risk:sensitive"]));
                let pr = next(&mut events, "pr").await;
                assert_eq!(pr.body["kind"], "pull-request-labelled");
                assert_eq!(pr.env.about.unwrap().head, Some("a".repeat(40)));
            }
            assert_eq!(
                post(
                    &client,
                    &url,
                    "issues",
                    json!({"repository":repo,"issue":issue,"action":"opened"}),
                    true
                )
                .await,
                204
            );
            assert_eq!(
                post(&client, &url, "issue_comment", comment.clone(), false).await,
                401
            );
            assert_eq!(
                post(&client, &url, "issue_comment", comment.clone(), true).await,
                204
            );
            ready::observe(&bridge, &mut events).await;
            if first {
                ready::approval(&client, &url, &mut events).await;
            }
            ready::risk(&lander, first).await;
            ready::owner_review(&lander, &forge, first).await;
            ready::write(&bridge, first).await;
            // The consumer gives the first decision. It has passed the second one, which
            // the start finds, and the first label is not written again.
            if first {
                coordinator.publish(ready::candidate(2)).await.unwrap();
            }
            let tier = if first { 2 } else { 3 };
            ready::labelled(&forge, &mut written, tier).await;
            // The publication precedes the kit's ack of Ready. Wait for
            // the same service loop to accept another request before kill.
            let reply = operator
                .request(
                    hgl_ai_kit::Draft::new("req.forge.health", json!({})),
                    operator.clock().now() + chrono::Duration::minutes(1),
                )
                .await
                .unwrap();
            assert!(matches!(reply, hgl_ai_kit::Answer::Reply(_)));
            // The same program is the command. What it finds depends on how far the copy is.
            let search = Command::new(program())
                .args(["issues", "find", "details", "--json"])
                .env("HGL_AI_HOST_FILE", &caller)
                .kill_on_drop(true)
                .output()
                .await
                .unwrap();
            assert!(search.status.success(), "{search:?}");
            let found: Value = serde_json::from_slice(&search.stdout).unwrap();
            assert!(
                found["issues"].is_array() && found["as_of"].is_string(),
                "{found}"
            );
            if !first {
                let changed = json!({"repository":repo,"action":"edited","issue":issue,"comment":{"id":4,"body":"two","updated_at":date}});
                assert_eq!(
                    post(&client, &url, "issue_comment", changed, true).await,
                    204
                );
                assert_eq!(next(&mut events, "comment").await.body["body"], "two");
                ready::repair(&bridge, &operator, &forge, &mut events, &unavailable).await;
                ready::refused(&stranger, &mut events).await;
            }
        };
        tokio::select! {
            status=child.wait()=>panic!("adaptor exited {status:?}"),
            ()=story=>{}
        }
        child.kill().await.unwrap();
    }
    server.abort();
}
