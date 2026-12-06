//! Conformance of the public-side provider over a scripted loopback transport (FORGE-2).

use std::sync::{Arc, Mutex};

use hgl_ai_config::{ForgeProvider, ResolvedRepo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::super::public::{ForgejoPublicProvider, GithubPublicProvider, ReleasePublicPort};
use crate::Error;

const R: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";
const SECRET: &str = "test-public-secret";

fn resolved(provider: ForgeProvider, api_base: String) -> ResolvedRepo {
    ResolvedRepo {
        repo: "alpha".into(),
        profile_id: "public".into(),
        provider,
        owner: "acme".into(),
        web_base: String::new(),
        api_base,
        clone_url: String::new(),
        legacy_github: false,
    }
}

/// Serve one scripted answer per request, by method and path; log what was asked.
async fn serve(log: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}/api");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + len || n == 0 {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf).to_string();
            let line = req.lines().next().unwrap_or_default().to_string();
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let authed = req
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {SECRET}"));
            log.lock()
                .unwrap()
                .push(format!("{method} {path} auth={authed}"));
            let runs = "/api/repos/acme/alpha/actions/runs";
            let (status, link, body) = match (method.as_str(), path.as_str()) {
                ("GET", p) if p == format!("{runs}?head_sha={R}&per_page=100") => (
                    "200 OK",
                    format!("Link: <http://{addr}{runs}?head_sha={R}&per_page=100&page=2>; rel=\"next\"\r\n"),
                    serde_json::json!({"workflow_runs": [{"id": 1, "path": ".github/workflows/ci.yml", "event": "push", "head_branch": "release/candidate-a1", "head_sha": R}]}).to_string(),
                ),
                ("GET", p) if p == format!("{runs}?head_sha={R}&per_page=100&page=2") => (
                    "200 OK",
                    String::new(),
                    serde_json::json!({"workflow_runs": [{"id": 2, "path": ".github/workflows/lint.yml", "event": "push", "head_branch": "main", "head_sha": R}]}).to_string(),
                ),
                ("GET", p) if p == format!("{runs}?head_sha={OTHER}&per_page=100") => (
                    "200 OK",
                    "Link: <https://evil.example.invalid/api/page2>; rel=\"next\"\r\n".to_string(),
                    serde_json::json!({"workflow_runs": []}).to_string(),
                ),
                ("GET", p) if p == format!("{runs}/1/jobs?per_page=100") => (
                    "200 OK",
                    String::new(),
                    serde_json::json!({"jobs": [{"name": "test", "status": "completed", "conclusion": "success"}]}).to_string(),
                ),
                ("GET", p) if p == format!("{runs}/2/jobs?per_page=100") => (
                    "200 OK",
                    String::new(),
                    serde_json::json!({"jobs": [{"name": "test", "status": "in_progress", "conclusion": null}]}).to_string(),
                ),
                ("GET", "/api/repos/acme/alpha/issues/501/comments?per_page=100") => (
                    "200 OK",
                    String::new(),
                    serde_json::json!([{"id": 9, "user": {"login": "release-app[bot]"}, "created_at": "2026-12-03T10:00:00Z", "body": "x".repeat(70_000)}]).to_string(),
                ),
                ("POST", "/api/repos/acme/alpha/issues/501/comments") => ("201 Created", String::new(), "{}".into()),
                ("POST", "/api/repos/acme/alpha/issues/666/comments") => ("401 Unauthorized", String::new(), format!("{{\"message\":\"bad {SECRET}\"}}")),
                ("DELETE", "/api/repos/acme/alpha/issues/comments/9") => ("204 No Content", String::new(), String::new()),
                ("DELETE", "/api/repos/acme/alpha/issues/comments/10") => ("404 Not Found", String::new(), "{}".into()),
                ("GET", "/api/repos/acme/alpha/issues/501") => (
                    "200 OK",
                    String::new(),
                    serde_json::json!({"state": "closed", "closed_at": "2026-12-03T11:00:00Z"}).to_string(),
                ),
                _ => ("500 Internal Server Error", String::new(), "{}".into()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{link}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    base
}

#[tokio::test]
async fn github_dialect_meets_each_entry_and_refuses_partial_answers() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = serve(Arc::clone(&log)).await;
    let gh = GithubPublicProvider::new(&resolved(ForgeProvider::Github, base), Some(SECRET.into()))
        .unwrap();

    // Runs at R across pages, each with its jobs.
    let runs = gh.runs_at("alpha", R).await.unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(
        (
            runs[0].workflow_path.as_str(),
            runs[0].event.as_str(),
            runs[0].head_branch.as_str()
        ),
        (".github/workflows/ci.yml", "push", "release/candidate-a1")
    );
    assert_eq!(runs[0].jobs[0].conclusion.as_deref(), Some("success"));
    assert_eq!(
        (
            runs[1].jobs[0].status.as_str(),
            runs[1].jobs[0].conclusion.as_deref()
        ),
        ("in_progress", None)
    );

    // A continuation to another host is refused, never part of an answer.
    assert!(gh.runs_at("alpha", OTHER).await.is_err());

    // Comments are read whole but bounded (PC-4).
    let comments = gh.comments("alpha", 501).await.unwrap();
    assert_eq!(
        (comments[0].id, comments[0].author.as_str()),
        (9, "release-app[bot]")
    );
    assert!(comments[0].body.len() <= 64 * 1024);

    gh.post_comment("alpha", 501, "Released").await.unwrap();
    gh.delete_comment("alpha", 9).await.unwrap();
    gh.delete_comment("alpha", 10).await.unwrap();
    let state = gh.item_state("alpha", 501).await.unwrap();
    assert!(!state.open);
    assert_eq!(state.closed_at.as_deref(), Some("2026-12-03T11:00:00Z"));

    // A refused write is an authentication error that never echoes the token.
    let err = gh.post_comment("alpha", 666, "Released").await.unwrap_err();
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(!err.to_string().contains(SECRET));

    assert!(
        log.lock().unwrap().iter().all(|l| l.ends_with("auth=true")),
        "{:?}",
        log.lock().unwrap()
    );
}

#[tokio::test]
async fn forgejo_dialect_cannot_satisfy_run_jobs_and_sends_nothing() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = serve(Arc::clone(&log)).await;
    let fj = ForgejoPublicProvider::new(&resolved(ForgeProvider::Forgejo, base), None).unwrap();
    let err = fj.runs_at("alpha", R).await.unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref m) if m.contains("cannot satisfy")),
        "{err}"
    );
    assert!(log.lock().unwrap().is_empty());
}
