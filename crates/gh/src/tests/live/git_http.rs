//! Forgejo projection fetches use HTTP. Serve just smart HTTP reads from one local bare repo.
use std::{
    collections::BTreeSet,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::Bytes,
    http::{
        HeaderMap,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    routing::{get, post},
};
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Command};
use tokio_util::task::AbortOnDropHandle;

pub(crate) struct GitHttp {
    pub url: String,
    fetches: Arc<AtomicUsize>,
    wanted: Arc<Mutex<BTreeSet<String>>>,
    authorization: Arc<Mutex<Option<String>>>,
    _server: AbortOnDropHandle<()>,
}

impl GitHttp {
    pub async fn start(bare: PathBuf) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}/repo.git", listener.local_addr().unwrap());
        let advertise = bare.clone();
        let fetches = Arc::new(AtomicUsize::new(0));
        let asked = fetches.clone();
        let wanted = Arc::new(Mutex::new(BTreeSet::new()));
        let wants = wanted.clone();
        let authorization = Arc::new(Mutex::new(None));
        let presented = authorization.clone();
        let routes = Router::new()
            .route(
                "/repo.git/info/refs",
                get(move |headers: HeaderMap| async move {
                    *presented.lock().unwrap() = headers
                        .get(AUTHORIZATION)
                        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
                    asked.fetch_add(1, Ordering::SeqCst);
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
                    let request = String::from_utf8_lossy(&body);
                    let ids = request.split("want ").skip(1).map(|w| w[..40].to_owned());
                    wants.lock().unwrap().extend(ids);
                    (
                        [(CONTENT_TYPE, "application/x-git-upload-pack-result")],
                        upload_pack(bare, Some(body)).await,
                    )
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self {
            url,
            fetches,
            wanted,
            authorization,
            _server: AbortOnDropHandle::new(server),
        }
    }

    /// Fetches begun since this was last asked.
    pub fn fetches(&self) -> usize {
        self.fetches.swap(0, Ordering::SeqCst)
    }

    /// The `Authorization` header of the last fetch begun.
    pub fn authorization(&self) -> Option<String> {
        self.authorization.lock().unwrap().clone()
    }

    /// Commits asked for since this was last asked.
    pub fn wanted(&self) -> Vec<String> {
        std::mem::take(&mut *self.wanted.lock().unwrap())
            .into_iter()
            .collect()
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
