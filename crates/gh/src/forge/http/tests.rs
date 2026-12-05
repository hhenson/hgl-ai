//! Layer tests (docs/design.md §13.5, CRATE-2): the page loop over the scripted fake, and
//! the reqwest transport against a loopback server.

use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::scripted::Scripted;
use super::transport::reply_headers;
use super::{Http, JSON, Method, Paging, Reply, Request, Transport, read_pages};
use crate::{Error, Result};

const BASE: &str = "https://forge.example/api/v1";
const SECRET: &str = "layer-secret-token";

fn paging(max_pages: usize, max_total: usize) -> Paging<'static> {
    Paging {
        what: "items",
        scope: BASE,
        max_pages,
        max_total,
    }
}

/// Every page's body, through the page loop; `None` when the first page is absent.
async fn read_all(
    transport: &Scripted,
    first: &str,
    paging: Paging<'_>,
) -> Result<Option<Vec<String>>> {
    let url = format!("{BASE}/{first}");
    let authorization = format!("token {SECRET}");
    let mut bodies = Vec::new();
    let found = read_pages(
        transport,
        Request::get(&url, JSON, Some(&authorization), 1 << 10),
        paging,
        |reply| match reply.status {
            200 => Ok(true),
            404 => Ok(false),
            status => Err(Error::Response {
                what: "items".into(),
                msg: format!("HTTP {status}"),
            }),
        },
        |reply| {
            bodies.push(reply.body.clone());
            Ok(())
        },
    )
    .await?;
    Ok(found.then_some(bodies))
}

#[tokio::test]
async fn quoted_and_unquoted_next_each_fetch_page_two_once_and_stop() {
    for link in [
        format!("<{BASE}/items?page=2>; rel=\"next\""),
        format!("<{BASE}/items?page=2>; rel=next"),
    ] {
        let fake = Scripted::new(BASE)
            .reply("items", 200, "one", None, Some(&link))
            .reply(
                "items?page=2",
                200,
                "two",
                None,
                Some(&format!("<{BASE}/items>; rel=\"prev\"")),
            );
        let bodies = read_all(&fake, "items", paging(10, 1 << 10)).await.unwrap();
        assert_eq!(bodies, Some(vec!["one".to_owned(), "two".to_owned()]));
        assert_eq!(fake.calls(), ["items", "items?page=2"], "{link}");
        assert!(fake.all_authenticated());
    }
}

#[tokio::test]
async fn an_absent_first_page_is_none_and_a_later_one_is_an_error() {
    let fake = Scripted::new(BASE).status("items", 404);
    assert_eq!(
        read_all(&fake, "items", paging(10, 1 << 10)).await.unwrap(),
        None
    );

    let fake = Scripted::new(BASE)
        .page("items", "one", 2, Some(&format!("{BASE}/items?page=2")))
        .status("items?page=2", 404);
    let err = read_all(&fake, "items", paging(10, 1 << 10))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("a continuation page is missing"),
        "{err}"
    );
}

#[tokio::test]
async fn a_next_link_to_another_origin_is_refused() {
    for next in [
        format!("https://elsewhere.example/api/v1/items?page=2&token={SECRET}"),
        format!("http://forge.example/api/v1/items?page=2&token={SECRET}"),
        format!("https://{SECRET}@forge.example/api/v1/items?page=2"),
        format!("https://forge.example/other/items?page=2&token={SECRET}"),
    ] {
        let fake = Scripted::new(BASE).page("items", "one", 2, Some(&next));
        let err = read_all(&fake, "items", paging(10, 1 << 10))
            .await
            .unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(
            text.contains("outside the configured API base"),
            "{next}: {text}"
        );
        assert!(!text.contains(SECRET), "{text}");
        assert_eq!(fake.calls(), ["items"], "{next} is never asked");
    }
}

#[tokio::test]
async fn the_page_cap_is_an_error_not_a_short_list() {
    let fake = Scripted::new(BASE)
        .page("items", "one", 3, Some(&format!("{BASE}/items?page=2")))
        .page(
            "items?page=2",
            "two",
            3,
            Some(&format!("{BASE}/items?page=3")),
        )
        .page("items?page=3", "three", 3, None);
    let err = read_all(&fake, "items", paging(2, 1 << 10))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("too many pages"), "{err}");
    assert_eq!(fake.calls(), ["items", "items?page=2"]);
    // The same pages under a cap they fit are read whole.
    let bodies = read_all(&fake, "items", paging(3, 1 << 10)).await.unwrap();
    assert_eq!(bodies.unwrap().len(), 3);
}

#[tokio::test]
async fn an_oversized_page_or_total_is_an_error() {
    // One page over the request's bound.
    let fake = Scripted::new(BASE).ok("items", &"x".repeat((1 << 10) + 1));
    let err = read_all(&fake, "items", paging(10, 1 << 20))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge), "{err:?}");
    // Pages each in bound whose total is not.
    let fake = Scripted::new(BASE)
        .page(
            "items",
            &"x".repeat(600),
            2,
            Some(&format!("{BASE}/items?page=2")),
        )
        .page("items?page=2", &"y".repeat(600), 2, None);
    let err = read_all(&fake, "items", paging(10, 1000))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge), "{err:?}");
}

#[tokio::test]
async fn a_malformed_link_header_is_an_error() {
    let fake =
        Scripted::new(BASE).reply("items", 200, "one", None, Some("<unterminated; rel=next"));
    let err = read_all(&fake, "items", paging(10, 1 << 10))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("malformed Link header"), "{err}");
}

#[test]
fn a_token_in_a_url_header_or_body_does_not_reach_debug() {
    let body = json!({ "token": SECRET });
    let authorization = format!("token {SECRET}");
    for url in [
        format!("https://forge.example/api/v1/items?token={SECRET}"),
        format!("https://user:{SECRET}@forge.example/api/v1/items"),
        format!("https://forge.example/api/v1/items#{SECRET}"),
    ] {
        let request = Request::write(Method::Post, &url, Some(&body), Some(&authorization), 1);
        let shown = format!("{request:?}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(shown.contains("forge.example/api/v1/items"), "{shown}");
    }
    let reply =
        Reply::new(200, format!("{{\"token\":\"{SECRET}\"}}")).with_header("x-echo", SECRET);
    let shown = format!("{reply:?}");
    assert!(!shown.contains(SECRET), "{shown}");
}

/// One request as the loopback server saw it: its request line and whether it carried an
/// `Authorization` header.
type Seen = Arc<Mutex<Vec<(String, bool)>>>;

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
            let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
            log.lock().unwrap().push((line, auth));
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
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        [("GET /start HTTP/1.1".to_owned(), true)],
        "/target is never asked"
    );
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
async fn the_scripted_fake_cannot_write() {
    let fake = Scripted::new(BASE).ok("items", "[]");
    let url = format!("{BASE}/items");
    let err = fake
        .send(Request::write(Method::Post, &url, None, None, 1 << 10))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
    assert!(fake.calls().is_empty());
}

#[test]
fn a_header_keeps_its_first_wire_value_even_when_that_is_not_text() {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    let total = HeaderName::from_static("x-total-count");
    let link = HeaderName::from_static("link");
    let mut map = HeaderMap::new();
    map.append(&total, HeaderValue::from_bytes(b"\xff3").unwrap());
    map.append(&total, HeaderValue::from_static("3"));
    map.append(
        &link,
        HeaderValue::from_static("<https://forge.example/a>; rel=next"),
    );
    map.append(
        &link,
        HeaderValue::from_static("<https://forge.example/b>; rel=next"),
    );
    let reply = Reply {
        status: 200,
        headers: reply_headers(&map),
        body: String::new(),
    };
    assert_eq!(
        reply.header("x-total-count"),
        None,
        "a later value never stands in"
    );
    assert_eq!(
        reply.header("link"),
        Some("<https://forge.example/a>; rel=next")
    );
    assert_eq!(reply.headers.len(), 1);
}
