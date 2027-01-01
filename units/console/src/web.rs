//! The page and its data, over plain HTTP on loopback. A TLS proxy gives it to the private
//! network, as it does v2's console. No route here writes: those that do are in `answer`,
//! `chat`, `tap` and `ways`, and those of the sign-in are in `signin`. That in `find` asks unit owner
//! and changes nothing.

use std::{convert::Infallible, net::SocketAddr, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use futures::Stream;
use hgl_ai_kit::{Hub, HubError, redact::single_line};
use serde_json::{Value, json};

use crate::{
    answer, chat,
    feed::{self, Feed, Turns},
    find,
    settings::Live,
    signin::{self, Auth},
    tap,
    ways::{self, Past},
};

pub struct App {
    /// Where the page listens, which `port` 0 leaves to the host.
    pub address: SocketAddr,
    pub feed: Arc<Feed>,
    pub hub: Arc<dyn Hub>,
    pub live: Arc<Live>,
    pub auth: Arc<Auth>,
    /// The earlier versions of the ways of working.
    pub past: Past,
    /// The events of turns that were read for a task's page.
    pub turns: Turns,
}

/// v2's headers, for a page that loads its own files and nothing else.
const HEADERS: [(header::HeaderName, &str); 6] = [
    (
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    ),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (header::REFERRER_POLICY, "no-referrer"),
    (header::X_FRAME_OPTIONS, "DENY"),
    (header::STRICT_TRANSPORT_SECURITY, "max-age=31536000"),
    (header::CACHE_CONTROL, "no-store"),
];

/// The page is read without a sign-in, so a page of another site must not reach it by a
/// name of its own that it points at this address: the request names the console itself.
fn names_us(headers: &HeaderMap, address: SocketAddr, url: Option<&str>) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let port = address.port();
    let ours = url
        .and_then(|url| url.split_once("://"))
        .is_some_and(|(_, rest)| {
            let name = rest.split('/').next().unwrap_or_default();
            name.eq_ignore_ascii_case(host)
        });
    ours || host == address.to_string() || host == format!("localhost:{port}")
}

async fn guard(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    signin::only_own_cookies(request.headers_mut());
    let url = app.live.now().url;
    let mut response = if names_us(request.headers(), app.address, url.as_deref()) {
        next.run(request).await
    } else {
        let why = "this name is not the console's: set url in [console] of the host file\n";
        (StatusCode::MISDIRECTED_REQUEST, why).into_response()
    };
    for (name, value) in HEADERS {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

/// One stream for each open page: all there is, then each change as it comes, and a beat
/// where nothing changes. A slow page is given the last of several changes.
async fn live<const SUMMARIES: bool>(
    State(app): State<Arc<App>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let changes = app.feed.changes();
    let updates =
        futures::stream::unfold((app, changes, 0), |(app, mut changes, from)| async move {
            if from > 0 {
                let beat = app.live.now().tuning.beat();
                // The feed lives as long as `app`, so its sender does too.
                let _ = tokio::time::timeout(beat, changes.changed()).await;
            }
            changes.borrow_and_update();
            let (at, update) = app.feed.update(from, app.hub.clock().now(), SUMMARIES);
            let event = Event::default().data(update.to_string());
            Some((Ok(event), (app, changes, at)))
        });
    Sse::new(updates)
}

/// The rows of the task's timeline, or the answer that there are none.
async fn rows(app: &App, key: &str) -> Result<Vec<Value>, Box<Response>> {
    let none =
        |why: &str| Box::new((StatusCode::NOT_FOUND, Json(json!({ "why": why }))).into_response());
    if key.split('.').count() != 2 {
        return Err(none("no such task"));
    }
    (feed::timeline(app.hub.as_ref(), key).await)
        .map_err(|e| Box::new(failed(&e)))?
        .ok_or_else(|| none("the hub has no timeline of this task"))
}

/// The answer where the hub did not give what was asked.
fn failed(e: &HubError) -> Response {
    let status = match e {
        HubError::Unreachable { .. } => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    };
    let why = single_line(&e.to_string(), 300);
    (status, Json(json!({ "why": why }))).into_response()
}

/// The same masked thread used to check search hits, including recent message bodies.
async fn thread(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    match app.feed.doc(&format!("doc.owner.thread.{id}")) {
        Some(doc) => Json(doc).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn timeline(State(app): State<Arc<App>>, Path(key): Path<String>) -> Response {
    let rows = match rows(&app, &key).await {
        Ok(rows) => rows,
        Err(answer) => return *answer,
    };
    // The timeline stands without them, and the page says that they are missing.
    let (reviews, why) = match feed::reviews(app.hub.as_ref(), &key).await {
        Ok(reviews) => (reviews, None),
        Err(e) => (Vec::new(), Some(single_line(&e.to_string(), 300))),
    };
    Json(json!({ "rows": rows, "reviews": reviews, "no_reviews": why })).into_response()
}

/// The count of a task's turns. It has a route of its own, since it can take many reads and
/// can fail alone: the timeline does not wait for it.
async fn turns(State(app): State<Arc<App>>, Path(key): Path<String>) -> Response {
    let rows = match rows(&app, &key).await {
        Ok(rows) => rows,
        Err(answer) => return *answer,
    };
    match app.turns.count(app.hub.as_ref(), &rows, &app.live).await {
        Ok(count) => Json(count).into_response(),
        Err(e) => failed(&e),
    }
}

pub fn router(app: Arc<App>) -> Router {
    let file = |kind: &'static str, text: &'static str| {
        get(move || async move { ([(header::CONTENT_TYPE, kind)], text) })
    };
    let (html, css, js) = (
        "text/html; charset=utf-8",
        "text/css; charset=utf-8",
        "text/javascript; charset=utf-8",
    );
    Router::new()
        .route("/", file(html, include_str!("../web/index.html")))
        .route("/app.css", file(css, include_str!("../web/app.css")))
        .route("/app.js", file(js, include_str!("../web/app.js")))
        .route("/live.js", file(js, include_str!("../web/live.js")))
        .route("/model.js", file(js, include_str!("../web/model.js")))
        .route("/chat.js", file(js, include_str!("../web/chat.js")))
        .route("/find.js", file(js, include_str!("../web/find.js")))
        .route("/drafts.js", file(js, include_str!("../web/drafts.js")))
        .route("/smooth.js", file(js, include_str!("../web/smooth.js")))
        .route("/tap.js", file(js, include_str!("../web/tap.js")))
        .route("/api/live", get(live::<false>))
        .route("/api/live/v2", get(live::<true>))
        .route("/api/timeline/{key}", get(timeline))
        .route("/api/turns/{key}", get(turns))
        .route("/api/find", post(find::find))
        .route("/api/chat", post(chat::say))
        .route("/api/threads/{id}", get(thread))
        .route("/api/threads/{id}/answer", post(answer::answer))
        .route("/api/ways", get(ways::past))
        .route("/api/ways/{id}", post(ways::change))
        .route(
            "/api/threads/{id}/proposals/{proposal}/{what}",
            post(tap::tap),
        )
        .route("/healthz", get(|| async { "ok\n" }))
        .merge(signin::routes())
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found\n") })
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_consoles_own_names_are_served() {
        let asked = |host: Option<&'static str>, url| {
            let mut headers = HeaderMap::new();
            if let Some(host) = host {
                headers.insert(header::HOST, HeaderValue::from_static(host));
            }
            names_us(&headers, "127.0.0.1:1".parse().unwrap(), url)
        };
        let url = Some("https://console.example/v3");
        for (host, url, served) in [
            ("127.0.0.1:1", None, true),
            ("localhost:1", None, true),
            ("Console.example", url, true),
            ("console.example", None, false),
            ("other.example", url, false),
            ("other.example:1", url, false),
            ("localhost:2", url, false),
        ] {
            assert_eq!(asked(Some(host), url), served, "{host} {url:?}");
        }
        assert!(!asked(None, url));
    }
}
