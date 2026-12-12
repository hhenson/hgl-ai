//! The owner's web console (docs/owner.md): status reports, questions, conversations and
//! live telemetry, behind passkey sign-in (OWN-6). `hgl-ai console run` serves it; its
//! user service gives it the console's own hub user, the only one that may publish the
//! owner's words (OWN-5).
//!
//! The embedded SPA reads owner threads and reports through the signed-in console API.
//! Telemetry uses the viewer's read-only hub connection. Passkey sign-in is server-rendered.

pub mod api;
pub mod auth;
mod builders;
mod decisions;
mod digest;
mod html;
pub mod jwt;
mod pages;
mod rules;
mod runbook;
mod schedules;
pub mod service;
mod text;
mod threads;
mod turns;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use hgl_ai_bus::Bus;
use hgl_ai_config::{Config, Console};
use hgl_ai_proto::Seat;

pub use auth::{Auth, AuthError, Session};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("{0}")]
    Io(String),
}

/// The coordinator's disk reports the console notifies of (hgl-ai#538): each is handled
/// once by its status sequence (a redelivery is not sent again), and kept until a channel
/// takes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiskNotices {
    /// The last status sequence handled.
    pub through: u64,
    /// Not delivered yet: sequence, title, urgent.
    pub unsent: Vec<(u64, String, bool)>,
}

/// The console's state, shared by every request and background task.
pub struct App {
    pub cfg: Config,
    pub console: Console,
    pub auth: Auth,
    pub controller: Seat,
    hub: tokio::sync::OnceCell<Arc<Bus>>,
    pub(crate) notifier: Option<hgl_ai_notify::Notifier>,
    /// `p2` questions waiting for the hourly notification: id and title.
    pub(crate) pending_p2: Mutex<Vec<(String, String)>>,
    /// `p1` notifications no channel took yet, retried with backoff: id and title.
    pub(crate) unsent_p1: Mutex<Vec<(String, String)>>,
    /// The coordinator's disk reports: handled through which status sequence, and those no
    /// channel took yet, retried with the `p1` ones (hgl-ai#538).
    pub(crate) disk: Mutex<DiskNotices>,
    /// The status sequences a disk notification is being sent for: one sender each.
    pub(crate) disk_sending: Mutex<std::collections::HashSet<u64>>,
    /// Held across each snapshot, hub write and memory update of `disk`: one writer at a time.
    pub(crate) disk_write: tokio::sync::Mutex<()>,
    /// The decision-log records the Screen rules page has counted; one refresh at a time
    /// reads only the records after them (hgl-ai#1786).
    pub(crate) rule_tally: tokio::sync::Mutex<hgl_ai_bus::RuleTally>,
    /// The state kept on the hub has been taken back.
    pub(crate) restored: std::sync::atomic::AtomicBool,
    /// Writes queued state to the hub; ends once [`Auth::detach`] drops its queue.
    pub(crate) persisting: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// This app's fold, watched and steered by its own test only.
    #[cfg(test)]
    pub(crate) fold_probe: service::tests::FoldProbe,
}

impl App {
    /// From the host configuration, which must have `[console]`.
    pub fn new(cfg: Config) -> Result<App, Error> {
        let console = cfg.console.clone().ok_or_else(|| {
            Error::Config("no [console] in the configuration (docs/install.md)".into())
        })?;
        console.validate().map_err(Error::Config)?;
        let dir = cfg
            .console_dir()
            .map_err(|e| Error::Config(e.to_string()))?;
        let auth = Auth::new(&console, &dir)?;
        let controller = cfg.controller().map_err(|e| Error::Config(e.to_string()))?;
        let notifier = if console.notify.is_empty() {
            None
        } else {
            Some(
                hgl_ai_notify::Notifier::new(channels(&console))
                    .map_err(|e| Error::Config(format!("notifications: {e}")))?,
            )
        };
        Ok(App {
            cfg,
            console,
            auth,
            controller,
            hub: tokio::sync::OnceCell::new(),
            notifier,
            pending_p2: Mutex::default(),
            unsent_p1: Mutex::default(),
            disk: Mutex::default(),
            disk_sending: Mutex::default(),
            disk_write: tokio::sync::Mutex::new(()),
            rule_tally: tokio::sync::Mutex::default(),
            restored: std::sync::atomic::AtomicBool::new(false),
            persisting: Mutex::default(),
            #[cfg(test)]
            fold_probe: Default::default(),
        })
    }

    /// The hub, once connected.
    pub fn hub(&self) -> Option<&Arc<Bus>> {
        self.hub.get()
    }

    /// Use this connection to the hub (the service connects by itself).
    pub fn set_hub(&self, bus: Arc<Bus>) {
        let _ = self.hub.set(bus);
    }

    /// `<url>/t/<id>`
    pub fn thread_link(&self, id: &str) -> String {
        format!("{}/t/{id}", self.auth.origin())
    }
}

/// The notification channels, an email channel without `to` addressed to every user's
/// email (OWN-9).
pub fn channels(c: &Console) -> Vec<hgl_ai_config::Notify> {
    let emails = c.emails();
    c.notify
        .iter()
        .cloned()
        .map(|mut n| {
            if let hgl_ai_config::Notify::Email { to, .. } = &mut n
                && to.is_empty()
            {
                to.clone_from(&emails);
            }
            n
        })
        .collect()
}

/// Headers every response carries.
async fn security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    let set = |h: &mut HeaderMap, k: header::HeaderName, v: &'static str| {
        h.entry(k).or_insert(HeaderValue::from_static(v));
    };
    set(
        h,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; \
         connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; \
         object-src 'none'",
    );
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::REFERRER_POLICY, "same-origin");
    set(h, header::X_FRAME_OPTIONS, "DENY");
    set(h, header::STRICT_TRANSPORT_SECURITY, "max-age=31536000");
    set(h, header::CACHE_CONTROL, "no-store");
    r
}

/// The console SPA: `web/dist`, the output of `npm run build` in `web/`, checked in so
/// that building the binary needs no Node (docs/design.md).
static WEB: include_dir::Dir<'static> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/web/dist");

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

fn asset(kind: &'static str, cache: &'static str, body: &'static [u8]) -> Response {
    (
        [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, cache)],
        body,
    )
        .into_response()
}

/// `/app/<file>`: the page's files. Vite names them by their content, so they never change.
async fn web_file(Path(file): Path<String>) -> Response {
    match WEB.get_file(&file) {
        Some(f) if file != "index.html" => asset(
            content_type(&file),
            if file.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            },
            f.contents(),
        ),
        _ => (StatusCode::NOT_FOUND, "not found\n").into_response(),
    }
}

/// The SPA shell, for a signed-in browser.
async fn spa(State(app): State<Arc<App>>, h: HeaderMap) -> Response {
    let cookies = h.get(header::COOKIE).and_then(|v| v.to_str().ok());
    if app.auth.session(cookies).is_none() {
        return axum::response::Redirect::to("/signin").into_response();
    }
    match WEB.get_file("index.html") {
        Some(f) => asset(content_type("index.html"), "no-store", f.contents()),
        None => (StatusCode::NOT_FOUND, "not built\n").into_response(),
    }
}

async fn recent_reports(
    bus: &hgl_ai_bus::Bus,
) -> hgl_ai_owner::Result<Vec<(u64, hgl_ai_owner::Status)>> {
    let since = chrono::Utc::now() - chrono::Duration::days(30);
    hgl_ai_owner::statuses(bus, since, 50).await
}

/// Every route of the console.
pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(spa))
        .route("/status", get(spa))
        .route("/questions", get(spa))
        .route("/conversations", get(spa))
        .route("/t/{id}", get(spa))
        .route("/decisions", get(spa))
        .route("/runbook", get(spa))
        .route("/screen-rules", get(spa))
        .route("/schedules", get(spa))
        .route("/turns", get(spa))
        .route("/turns/{id}", get(spa))
        .route("/telemetry", get(spa))
        .route("/api/questions", get(threads::questions))
        .route(
            "/api/conversations",
            get(threads::conversations).post(threads::start),
        )
        .route("/api/threads/{id}", get(threads::thread))
        .route("/api/threads/{id}/answer", post(threads::answer))
        .route("/api/threads/{id}/message", post(threads::message))
        .route("/api/threads/{id}/close", post(threads::close))
        .route("/api/decisions", get(threads::decisions))
        .route("/api/runbook", get(threads::runbook))
        .route("/api/runbook/{revision}", get(threads::runbook_revision))
        .route("/api/screen-rules", get(rules::list))
        .route("/api/schedules", get(schedules::list).post(schedules::add))
        .route("/api/schedules/{name}/remove", post(schedules::remove))
        .route("/api/schedules/{name}/trigger", post(schedules::trigger))
        .route("/api/turns", get(turns::list))
        .route("/api/turns/{id}", get(turns::detail))
        .route("/api/telemetry/builders", get(builders::list))
        .route("/app/{*file}", get(web_file))
        .route("/api/session", get(api::session_info))
        .route("/api/reports", get(api::reports))
        .route("/api/viewer", get(api::viewer))
        .route("/signin", get(pages::signin))
        .route("/auth/github", get(pages::github_start))
        .route("/auth/github/callback", get(pages::github_callback))
        .route("/auth/apple", get(pages::apple_start))
        .route("/auth/apple/callback", post(pages::apple_callback))
        .route("/auth/google", get(pages::google_start))
        .route("/auth/google/callback", get(pages::google_callback))
        .route("/auth/passkey/register/start", post(pages::register_start))
        .route(
            "/auth/passkey/register/finish",
            post(pages::register_finish),
        )
        .route("/auth/passkey/login/start", post(pages::login_start))
        .route("/auth/passkey/login/finish", post(pages::login_finish))
        .route("/auth/signout", post(pages::signout))
        .route("/healthz", get(|| async { "ok\n" }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found\n") })
        .layer(axum::middleware::map_response(security_headers))
        .with_state(app)
}
