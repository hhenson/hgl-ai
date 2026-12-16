use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, Uri, header::AUTHORIZATION};
use axum::response::{IntoResponse, Redirect};
use tokio::net::TcpListener;

use super::{ForgejoForge, lander_identity};
use crate::forge::{ForgeProvider, ResolvedRepo, RoleCredential};

#[tokio::test]
async fn primary_refuses_initial_redirects_for_push_and_read_but_mirror_follows() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        log.lock()
            .unwrap()
            .push((uri.to_string(), headers.contains_key(AUTHORIZATION)));
        async move {
            if uri.path() == "/checked.git/info/refs" {
                return Redirect::temporary(&uri.to_string().replace("checked.git", "other.git"))
                    .into_response();
            }
            format!("{}\trefs/heads/main\n", "a".repeat(40)).into_response()
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Exercise both endpoints through the actual landing workspace. Use the same
    // URL so only the primary/mirror policy distinguishes the two requests.
    let url = format!("{base}/checked.git");
    let token = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(token.path(), "fixture").unwrap();
    let r = ForgejoForge::from_resolved(
        ResolvedRepo::new("checked", ForgeProvider::Forgejo, "org", &base, &base, &url),
        RoleCredential {
            role: Some("lander".into()),
            token_file: None,
            landing_token_file: Some(token.path().to_owned()),
        },
    )
    .unwrap()
    .with_landing_mirror(&url)
    .remotes()
    .await
    .unwrap();
    let tree =
        r.ws.run_checked(&["mktree"], None, Some(b""))
            .await
            .unwrap();
    let commit =
        r.ws.commit_tree(
            tree.trim(),
            &[],
            "fixture",
            &lander_identity(),
            chrono::DateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let main = "refs/heads/main";
    assert!(
        r.ws.push_ref_status(&r.forge, &commit, main, Some(""))
            .await
            .is_err()
    );
    assert!(r.ws.remote_ref(&r.forge, main).await.is_err());
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (
                "/checked.git/info/refs?service=git-receive-pack".into(),
                true
            ),
            (
                "/checked.git/info/refs?service=git-upload-pack".into(),
                true
            ),
        ]
    );
    seen.lock().unwrap().clear();
    assert_eq!(
        r.ws.remote_ref(&r.mirror, main).await.unwrap(),
        Some("a".repeat(40))
    );
    server.abort();
    let requests = seen.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|(path, _)| path.starts_with("/other.git/"))
    );
    assert!(requests.iter().all(|(_, authenticated)| !authenticated));
}
