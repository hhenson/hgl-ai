//! Forgejo projection fetches use HTTP. Serve just smart HTTP reads from one local bare repo.
use std::{path::PathBuf, process::Stdio};

use axum::{
    Router,
    body::Bytes,
    http::header::CONTENT_TYPE,
    routing::{get, post},
};
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Command};
use tokio_util::task::AbortOnDropHandle;

pub(crate) struct GitHttp {
    pub url: String,
    _server: AbortOnDropHandle<()>,
}

impl GitHttp {
    pub async fn start(bare: PathBuf) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}/repo.git", listener.local_addr().unwrap());
        let advertise = bare.clone();
        let routes = Router::new()
            .route(
                "/repo.git/info/refs",
                get(move || async move {
                    // Smart HTTP v0 service announcement and flush, then Git's advertised refs.
                    let mut body = b"001e# service=git-upload-pack\n0000".to_vec();
                    body.extend(upload_pack(advertise, None).await);
                    (
                        [(CONTENT_TYPE, "application/x-git-upload-pack-advertisement")],
                        body,
                    )
                }),
            )
            .route(
                "/repo.git/git-upload-pack",
                post(move |body: Bytes| async move {
                    (
                        [(CONTENT_TYPE, "application/x-git-upload-pack-result")],
                        upload_pack(bare, Some(body)).await,
                    )
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self {
            url,
            _server: AbortOnDropHandle::new(server),
        }
    }
}

async fn upload_pack(bare: PathBuf, request: Option<Bytes>) -> Vec<u8> {
    let mut git = Command::new("git");
    git.args(["upload-pack", "--stateless-rpc"])
        .env_remove("GIT_PROTOCOL")
        .kill_on_drop(true)
        .stdout(Stdio::piped());
    if request.is_none() {
        git.arg("--advertise-refs");
    } else {
        git.stdin(Stdio::piped());
    }
    let mut child = git.arg(bare).spawn().unwrap();
    if let Some(body) = request {
        child.stdin.take().unwrap().write_all(&body).await.unwrap();
    }
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
    out.stdout
}
