//! Layer tests (docs/design.md §13.5, CRATE-2): the page loop over the scripted fake, and
//! the reqwest transport against a loopback server.

#[cfg(feature = "integration")]
use std::sync::{Arc, Mutex};

use serde_json::json;
#[cfg(feature = "integration")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "integration")]
use tokio::net::TcpListener;

use super::scripted::Scripted;
use super::transport::reply_headers;
use super::{Flow, JSON, Links, Method, Pages, Paging, Reply, Request, Transport};
use crate::{Error, Result};

const BASE: &str = "https://forge.example/api/v1";
const SECRET: &str = "layer-secret-token";

fn paging(max_pages: usize, max_total: usize) -> Paging<'static> {
    Paging {
        what: "items",
        links: Links::Scoped(BASE),
        max_pages,
        max_total,
        over_cap: None,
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
    let mut pages = Pages::new(url, paging);
    while let Some(next) = pages.next_url()? {
        let reply = transport
            .send(Request::get(&next, JSON, Some(&authorization), 1 << 10))
            .await?;
        match reply.status {
            200 => {}
            404 => {
                pages.absent()?;
                return Ok(None);
            }
            status => {
                return Err(Error::Response {
                    what: "items".into(),
                    msg: format!("HTTP {status}"),
                });
            }
        }
        pages.receive(&reply)?;
        bodies.push(reply.body.clone());
        pages.advance(&reply, Flow::Follow)?;
    }
    Ok(Some(bodies))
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

#[cfg(feature = "integration")]
use super::Http;
#[cfg(feature = "integration")]
mod live {
    use super::*;
    /// One request as the loopback server saw it: its request line, whether it carried an
    /// `Authorization` header, and its `User-Agent`.
    type Seen = Arc<Mutex<Vec<(String, bool, Option<String>)>>>;

    /// Serve `answer(path)` (a whole HTTP response) to each request on a loopback port.
    pub(super) async fn serve(answer: fn(&str) -> Vec<u8>) -> (String, Seen) {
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

    pub(super) fn redirecting(path: &str) -> Vec<u8> {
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
    assert!(fake.seen().is_empty());
}

#[tokio::test]
async fn the_scripted_handler_handles_writes_enforces_max_and_redacts_recorded_debug() {
    let fake = Scripted::handler(BASE, |r| match (r.method, r.url) {
        (Method::Post, u) if u.ends_with("/items?token=layer-secret-token") => {
            Ok(Reply::new(201, "{\"ok\":true}"))
        }
        (Method::Get, u) if u.ends_with("/huge") => Ok(Reply::new(200, "x".repeat(64))),
        _ => Ok(Reply::new(404, "{}")),
    });
    let auth = format!("token {SECRET}");
    let body = json!({ "token": SECRET });
    let post_url = format!("{BASE}/items?token={SECRET}");
    let reply = fake
        .send(Request::write(
            Method::Post,
            &post_url,
            Some(&body),
            Some(&auth),
            1 << 10,
        ))
        .await
        .unwrap();
    assert_eq!(reply.status, 201);
    let huge_url = format!("{BASE}/huge");
    let err = fake
        .send(Request::get(&huge_url, JSON, None, 32))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge), "{err:?}");
    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].method, Method::Post);
    assert_eq!(seen[0].authorization.as_deref(), Some(auth.as_str()));
    assert_eq!(seen[0].body.as_ref(), Some(&body));
    let shown = format!("{:?}", seen[0]);
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(shown.contains("forge.example/api/v1/items"), "{shown}");
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn without_idle_pool_completes_a_request() {
    use live::*;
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
    let links: Vec<_> = reply.header_values("link").collect();
    assert_eq!(
        links,
        [
            Some("<https://forge.example/a>; rel=next"),
            Some("<https://forge.example/b>; rel=next")
        ]
    );
    let totals: Vec<_> = reply.header_values("x-total-count").collect();
    assert_eq!(totals, [None, Some("3")], "every field is kept, in order");
}

#[test]
fn the_checked_reader_reads_every_link_field_and_refuses_conflicts_and_strangers() {
    use super::next_link_checked;

    let page = |n: u32| format!("{BASE}/items?page={n}");
    let ok = Reply::new(200, "")
        .with_header("link", format!("<{}>; rel=\"prev\"", page(1)))
        .with_header("link", format!("<{}>; rel=next", page(3)));
    assert_eq!(next_link_checked(&ok, BASE).unwrap(), Some(page(3)));

    let same = Reply::new(200, "").with_header(
        "link",
        format!("<{}>; rel=next, <{}>; rel=\"next\"", page(2), page(2)),
    );
    assert_eq!(next_link_checked(&same, BASE).unwrap(), Some(page(2)));

    let conflict = Reply::new(200, "")
        .with_header("link", format!("<{}>; rel=next", page(2)))
        .with_header("link", format!("<{}>; rel=next", page(3)));
    let err = next_link_checked(&conflict, BASE).unwrap_err().to_string();
    assert!(err.contains("conflicting pagination continuation"), "{err}");

    for (next, want) in [
        (
            "https://elsewhere.example/api/v1/items",
            "foreign pagination continuation",
        ),
        (
            "https://forge.example:8443/api/v1/items",
            "foreign pagination continuation",
        ),
        (
            "https://forge.example/other/items",
            "outside configured API prefix",
        ),
        (
            &format!("https://u:{SECRET}@forge.example/api/v1/items") as &str,
            "embedded credentials",
        ),
    ] {
        let reply = Reply::new(200, "").with_header("link", format!("<{next}>; rel=next"));
        let err = next_link_checked(&reply, BASE).unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(text.contains(want), "{next}: {text}");
        assert!(!text.contains(SECRET), "{text}");
    }

    let mut unreadable = Reply::new(200, "");
    unreadable.headers.push(("link".into(), None));
    let err = next_link_checked(&unreadable, BASE)
        .unwrap_err()
        .to_string();
    assert!(err.contains("non-UTF-8 Link header"), "{err}");
}

/// Every page's body through a checked read whose pages fall back to `page=N+1` when full.
async fn read_checked(fake: &Scripted, max_pages: usize) -> Result<Vec<String>> {
    let over_cap = || Error::Invalid("caller's own cap error".into());
    let mut pages = Pages::new(
        format!("{BASE}/items?page=1"),
        Paging {
            what: "items",
            links: Links::Checked(BASE),
            max_pages,
            max_total: 1 << 20,
            over_cap: Some(&over_cap),
        },
    );
    let mut bodies = Vec::new();
    while let Some(url) = pages.next_url()? {
        let reply = fake.send(Request::get(&url, JSON, None, 1 << 10)).await?;
        if reply.status == 404 {
            pages.absent()?;
            return Ok(bodies);
        }
        pages.receive(&reply)?;
        let flow = if reply.body == "full" {
            Flow::FollowOr(format!("{BASE}/items?page={}", pages.number() + 1))
        } else {
            Flow::Follow
        };
        bodies.push(reply.body.clone());
        pages.advance(&reply, flow)?;
    }
    Ok(bodies)
}

#[tokio::test]
async fn a_full_page_without_a_next_link_falls_back_to_the_given_url() {
    let fake = Scripted::new(BASE)
        .ok("items?page=1", "full")
        .reply(
            "items?page=2",
            200,
            "full",
            None,
            Some(&format!("<{BASE}/items?page=7>; rel=next")),
        )
        .ok("items?page=7", "last");
    assert_eq!(
        read_checked(&fake, 10).await.unwrap(),
        ["full", "full", "last"],
        "a next link wins over the fallback"
    );
    assert_eq!(
        fake.calls(),
        ["items?page=1", "items?page=2", "items?page=7"]
    );

    // A later page absent is an error, never a short list.
    let fake = Scripted::new(BASE)
        .ok("items?page=1", "full")
        .status("items?page=2", 404);
    let err = read_checked(&fake, 10).await.unwrap_err().to_string();
    assert!(err.contains("a continuation page is missing"), "{err}");
}

#[tokio::test]
async fn the_page_cap_gives_the_callers_error() {
    let fake = Scripted::new(BASE)
        .ok("items?page=1", "full")
        .ok("items?page=2", "full")
        .ok("items?page=3", "last");
    let err = read_checked(&fake, 2).await.unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(m) if m == "caller's own cap error"),
        "{err:?}"
    );
    assert_eq!(fake.calls(), ["items?page=1", "items?page=2"]);
}

#[tokio::test]
async fn a_checked_read_refuses_a_foreign_next_link_before_taking_the_page() {
    let fake = Scripted::new(BASE).reply(
        "items?page=1",
        200,
        "first",
        None,
        Some("<https://elsewhere.example/api/v1/items?page=2>; rel=next"),
    );
    let mut pages = Pages::new(
        format!("{BASE}/items?page=1"),
        Paging {
            what: "items",
            links: Links::Checked(BASE),
            max_pages: 10,
            max_total: 1 << 20,
            over_cap: None,
        },
    );
    let url = pages.next_url().unwrap().unwrap();
    let reply = fake
        .send(Request::get(&url, JSON, None, 1 << 10))
        .await
        .unwrap();
    let err = pages.receive(&reply).unwrap_err().to_string();
    assert!(err.contains("foreign pagination continuation"), "{err}");
}

#[test]
fn an_included_answer_reads_as_a_reply() {
    let reply = Reply::from_included(
        "HTTP/2.0 404 Not Found\r\nLink: <https://forge.example/a>; rel=next\r\nX-Total: 3\r\n\r\n{}",
    );
    assert_eq!(reply.status, 404);
    assert_eq!(
        reply.header("link"),
        Some("<https://forge.example/a>; rel=next")
    );
    assert_eq!(reply.header("x-total"), Some("3"));
    assert_eq!(reply.body, "{}");

    // Not an included answer: all body.
    assert_eq!(Reply::from_included("[1][2]"), Reply::new(200, "[1][2]"));
    // A status line and fields with no blank line after them: an empty body.
    let reply = Reply::from_included("HTTP/2 200\r\nX-A: b");
    assert_eq!((reply.status, reply.body.as_str()), (200, ""));
    assert_eq!(reply.header("x-a"), Some("b"));
    // The first blank line ends the fields, whichever form it takes.
    let reply = Reply::from_included("HTTP/1.1 200 OK\nX-A: b\n\nx\r\n\r\ny");
    assert_eq!(reply.body, "x\r\n\r\ny");
    assert_eq!(reply.header("x-a"), Some("b"));
}

#[test]
fn a_guarded_read_takes_the_first_next_across_fields_and_returns_the_guards_error() {
    let page = |n: u32| format!("{BASE}/items?page={n}");
    let refuse = |next: &str| {
        if next.ends_with("page=9") {
            Err(Error::Response {
                what: "guard".into(),
                msg: "refused by the caller".into(),
            })
        } else {
            Ok(())
        }
    };
    let advance = |reply: &Reply| {
        let mut pages = Pages::new(
            page(1),
            Paging {
                what: "items",
                links: Links::Guarded(&refuse),
                max_pages: 10,
                max_total: 1 << 10,
                over_cap: None,
            },
        );
        pages.next_url().unwrap();
        pages.receive(reply)?;
        pages.advance(reply, Flow::Follow)?;
        pages.next_url()
    };

    // A field with no next relation does not end the read: a later field's next is taken.
    let reply = Reply::new(200, "[]")
        .with_header("link", format!("<{}>; rel=\"prev\"", page(1)))
        .with_header("link", format!("<{}>; rel=next", page(2)))
        .with_header("link", format!("<{}>; rel=next", page(3)));
    assert_eq!(advance(&reply).unwrap(), Some(page(2)));
    assert_eq!(advance(&Reply::new(200, "[]")).unwrap(), None);

    let refused = Reply::new(200, "[]").with_header("link", format!("<{}>; rel=next", page(9)));
    let err = advance(&refused).unwrap_err().to_string();
    assert!(err.contains("refused by the caller"), "{err}");

    let malformed = Reply::new(200, "[]").with_header("link", format!("<{}; rel=next", page(2)));
    let err = advance(&malformed).unwrap_err().to_string();
    assert!(err.contains("malformed Link header"), "{err}");

    let mut not_text = Reply::new(200, "[]");
    not_text.headers.push(("link".into(), None));
    let err = advance(&not_text).unwrap_err().to_string();
    assert!(err.contains("malformed Link header"), "{err}");
}

#[test]
fn scoped_next_uses_the_path_the_client_will_send() {
    assert!(!super::continuation_in_scope(
        BASE,
        &format!(r"{BASE}/..\..\outside")
    ));
    assert!(super::continuation_in_scope(
        BASE,
        &format!("{BASE}/pulls?page=2")
    ));
}
