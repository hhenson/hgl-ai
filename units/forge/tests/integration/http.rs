//! Exercise the reqwest transport against a real loopback server.
use hgl_ai_forge::{
    Error,
    http::{Http, JSON, Method, Request, Transport},
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const SECRET: &str = "layer-secret-token";

/// One request as the loopback server saw it: its request line, whether it carried an
/// `Authorization` header, and its `User-Agent`.
type Seen = Arc<Mutex<Vec<(String, bool, Option<String>)>>>;

/// Serve `answer(path)` (a whole HTTP response) to each request on a loopback port.
async fn serve(answer: fn(&str) -> Vec<u8>) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let head = loop {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    break text[..end].to_owned();
                }
                if n == 0 {
                    break text;
                }
            };
            let line = head.lines().next().unwrap_or_default().to_owned();
            let auth = head
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
            let agent = head.lines().find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("user-agent")
                    .then(|| value.trim().to_owned())
            });
            let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
            log.lock().unwrap().push((line, auth, agent));
            let _ = stream.write_all(&answer(&path)).await;
            let _ = stream.shutdown().await;
        }
    });
    (base, seen)
}

fn redirecting(path: &str) -> Vec<u8> {
    match path {
    "/start" => b"HTTP/1.1 302 Found\r\nLocation: /target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    _ => b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
}
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let (base, seen) = serve(redirecting).await;
    let http = Http::new().unwrap();
    let url = format!("{base}/start");
    let authorization = format!("token {SECRET}");
    let reply = http
        .send(Request::get(&url, JSON, Some(&authorization), 1 << 10))
        .await
        .unwrap();
    assert_eq!(reply.status, 302);
    assert_eq!(reply.header("location"), Some("/target"));
    let seen: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(line, auth, _)| (line.clone(), *auth))
        .collect();
    assert_eq!(
        seen,
        [("GET /start HTTP/1.1".to_owned(), true)],
        "/target is never asked"
    );
}

#[tokio::test]
async fn the_user_agent_is_hgl_ai_and_its_version() {
    let (base, seen) = serve(redirecting).await;
    let http = Http::new().unwrap();
    let url = format!("{base}/ok");
    http.send(Request::get(&url, JSON, None, 1 << 10))
        .await
        .unwrap();
    let agents: Vec<_> = seen.lock().unwrap().iter().map(|s| s.2.clone()).collect();
    assert_eq!(
        agents,
        [Some(
            concat!("hgl-ai/", env!("CARGO_PKG_VERSION")).to_owned()
        )]
    );
}

/// A `Link` well over 4096 characters: a next link with a long query.
fn long_link() -> String {
    format!(
        "<https://forge.example/api/v1/items?page=2&q={}>; rel=\"next\"",
        "a".repeat(6000)
    )
}

fn long_header(_: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nLink: {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        long_link()
    )
    .into_bytes()
}

#[tokio::test]
async fn a_header_over_4096_characters_is_kept_whole() {
    let (base, _) = serve(long_header).await;
    let http = Http::new().unwrap();
    let url = format!("{base}/items");
    let reply = http
        .send(Request::get(&url, JSON, None, 1 << 10))
        .await
        .unwrap();
    let link = long_link();
    assert!(link.len() > 4096);
    assert_eq!(reply.header("link"), Some(link.as_str()));
}

fn oversized(path: &str) -> Vec<u8> {
    let body = "x".repeat(64);
    match path {
        // A declared length over the bound.
        "/declared" => {
            format!("HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{body}")
        }
        // No declared length: the bound holds as the body streams.
        _ => format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}"),
    }
    .into_bytes()
}

#[tokio::test]
async fn an_oversized_body_is_an_error() {
    let (base, _) = serve(oversized).await;
    let http = Http::new().unwrap();
    for path in ["/declared", "/streamed"] {
        let url = format!("{base}{path}");
        let err = http
            .send(Request::get(&url, JSON, None, 32))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ResponseTooLarge), "{path}: {err:?}");
        let reply = http.send(Request::get(&url, JSON, None, 64)).await.unwrap();
        assert_eq!(
            reply.body.len(),
            64,
            "{path} within its bound is read whole"
        );
    }
}

fn oversized_error(path: &str) -> Vec<u8> {
    let body = "x".repeat(64);
    match path {
    "/declared" => format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{body}"
    ),
    _ => format!("HTTP/1.1 422 Unprocessable Entity\r\nConnection: close\r\n\r\n{body}"),
}
.into_bytes()
}

#[tokio::test]
async fn create_distinguishes_connection_refusal_rejection_and_a_lost_response() {
    // Reserve a port without listening. No other process can accept this POST.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let http = Http::new().unwrap();
    let post = |url| Request::write(Method::Post, url, None, None, 1024);
    assert!(matches!(
        http.send_create(post(&url)).await,
        Err(Error::NotSent)
    ));

    let (base, _) = serve(|_| {
        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{"
            .to_vec()
    })
    .await;
    assert_eq!(http.send_create(post(&base)).await.unwrap().status, 429);

    let (base, seen) = serve(|_| Vec::new()).await;
    let err = http.send_create(post(&base)).await.unwrap_err();
    assert!(!matches!(err, Error::NotSent));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_status_only_post_keeps_created_when_the_response_body_breaks() {
    let (base, _) = serve(|_| {
        b"HTTP/1.1 201 Created\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{".to_vec()
    })
    .await;
    let http = Http::new().unwrap();
    let request = Request::write(Method::Post, &base, None, None, 1024);
    assert!(http.send(request).await.is_err());
    assert_eq!(http.send_status(request).await.unwrap(), 201);
}

#[tokio::test]
async fn an_oversized_error_or_write_reply_is_too_large_not_its_status() {
    let (base, _) = serve(oversized_error).await;
    let http = Http::new().unwrap();
    for path in ["/declared", "/streamed"] {
        let url = format!("{base}{path}");
        // The write sends no body, so the fixture never closes on unread request bytes.
        for request in [
            Request::get(&url, JSON, None, 32),
            Request::write(Method::Delete, &url, None, None, 32),
        ] {
            let err = http.send(request).await.unwrap_err();
            assert!(matches!(err, Error::ResponseTooLarge), "{path}: {err:?}");
        }
        let reply = http.send(Request::get(&url, JSON, None, 64)).await.unwrap();
        assert_eq!(
            reply.body.len(),
            64,
            "{path} within its bound is read whole"
        );
    }
}

#[tokio::test]
async fn a_token_in_a_url_header_or_body_does_not_reach_an_error() {
    // A listener that closes each connection unanswered: the request fails before any
    // reply, and the port stays this test's while it runs.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let http = Http::new().unwrap();
    let body = json!({ "token": SECRET });
    let authorization = format!("token {SECRET}");
    for url in [
        format!("http://127.0.0.1:{port}/api/v1/items?token={SECRET}"),
        format!("http://user:{SECRET}@127.0.0.1:{port}/api/v1/items"),
    ] {
        let err = http
            .send(Request::write(
                Method::Post,
                &url,
                Some(&body),
                Some(&authorization),
                1 << 10,
            ))
            .await
            .unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(!text.contains(SECRET), "{text}");
    }
}

#[tokio::test]
async fn without_idle_pool_completes_a_request() {
    let (base, _) = serve(redirecting).await;
    let http = Http::without_idle_pool().unwrap();
    let url = format!("{base}/ok");
    let reply = http
        .send(Request::get(&url, JSON, None, 1 << 10))
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, "ok");
}

#[tokio::test]
async fn stalled_tls_setup_does_not_spend_a_create() {
    assert!(matches!(stalled_create("https").await, Error::NotSent));
}

#[tokio::test]
async fn stalled_response_after_transmission_keeps_creation_uncertain() {
    assert!(matches!(
        stalled_create("http").await,
        Error::Response { msg, .. } if msg == "timed out"
    ));
}

async fn stalled_create(scheme: &str) -> Error {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("{scheme}://{}", listener.local_addr().unwrap());
    let http = Http::new().unwrap();
    let mut post = http.send_create(Request::write(Method::Post, &url, None, None, 1024));
    let receive = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut prefix = [0; 5];
        stream.read_exact(&mut prefix).await.unwrap();
        if scheme == "https" {
            assert_eq!(prefix[0], 22); // TLS handshake
        } else {
            assert_eq!(&prefix, b"POST ");
        }
        stream
    };
    // Keep the socket open. Let virtual time advance only once the peer
    // has seen the handshake or the HTTP request, respectively.
    let _peer = tokio::select! {
        stream = receive => stream,
        result = &mut post => panic!("create ended before peer read: {result:?}"),
    };
    tokio::time::pause();
    post.await.unwrap_err()
}
