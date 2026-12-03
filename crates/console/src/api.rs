//! Authenticated session, viewer credential and status reports for the console SPA.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use hgl_ai_owner::{self as owner, Priority, ThreadKind};
use serde::Serialize;
use serde_json::{Value, json};

use crate::App;

type AppState = State<Arc<App>>;

pub type ApiError = (StatusCode, Json<Value>);

pub(super) fn error(status: StatusCode, text: &str) -> ApiError {
    (status, Json(json!({ "error": text })))
}

pub(super) fn session(app: &App, h: &HeaderMap) -> Result<crate::Session, ApiError> {
    let cookies = h.get(header::COOKIE).and_then(|v| v.to_str().ok());
    app.auth
        .session(cookies)
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "not signed in"))
}

#[derive(serde::Deserialize)]
pub struct CsrfForm {
    #[serde(default)]
    pub(super) csrf: String,
}

pub(super) fn poster(app: &App, h: &HeaderMap, token: &str) -> Result<crate::Session, ApiError> {
    let s = session(app, h)?;
    if !crate::pages::same_origin(app, h) || token.is_empty() || token != s.csrf {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Invalid origin or session token. Reload the page.",
        ));
    }
    Ok(s)
}

/// One repository's resolved public link metadata: the owner and web root the console
/// builds issue, pull request and commit links under. Credentials, API bases and clone
/// URLs stay server-side.
#[derive(Serialize)]
pub struct ForgeLink {
    pub owner: String,
    pub web_base: String,
}

#[derive(Serialize)]
pub struct SessionOut {
    /// The user's handle, never the email.
    pub user: String,
    /// For owner actions and sign-out.
    pub csrf: String,
    /// Open questions by priority (`p1`, `p2`, `p3`); absent while the hub is away.
    pub open_questions: Option<std::collections::BTreeMap<String, usize>>,
    pub notification_warning: Option<String>,
    /// `[limits] stale_after`: a worktree older than this is stale.
    pub stale_after_secs: u64,
    /// How long a host or builder record lives without a heartbeat. Its expiry sends a
    /// watch nothing, so the page drops a record older than this itself.
    pub hosts_ttl_secs: u64,
    /// `[github] repos`: the page shows a landing only of one of these.
    pub github_repos: Vec<String>,
    /// Resolved public per-repository link metadata (`<repo>` -> owner and web root).
    /// Repositories absent here, or with an empty web root, link nothing.
    pub forge_links: std::collections::BTreeMap<String, ForgeLink>,
    /// Configured names for the work classes in the backlog snapshot.
    pub work_labels: std::collections::BTreeMap<String, hgl_ai_config::WorkLabels>,
    /// `[owner] timezone`: IANA zone for display.
    pub timezone: &'static str,
}

/// The page's public link metadata from the legacy `[github]` settings: every configured
/// repository gets the same owner and web root. The shared `[forge]` resolver replaces
/// this projection; the session shape stays the same.
fn public_links(github: &hgl_ai_config::Github) -> std::collections::BTreeMap<String, ForgeLink> {
    github
        .repos
        .iter()
        .map(|repo| {
            (
                repo.clone(),
                ForgeLink {
                    owner: github.owner.clone(),
                    web_base: github.web_url.clone(),
                },
            )
        })
        .collect()
}

/// `GET /api/session`
pub async fn session_info(
    State(app): AppState,
    h: HeaderMap,
) -> Result<Json<SessionOut>, ApiError> {
    let s = session(&app, &h)?;
    let open_questions = match app.hub() {
        Some(b) => owner::list(b).await.ok().map(|v| {
            Priority::ALL
                .iter()
                .map(|p| {
                    let n = v
                        .iter()
                        .filter(|t| {
                            t.kind == ThreadKind::Question && t.is_open() && t.priority == Some(*p)
                        })
                        .count();
                    (p.to_string(), n)
                })
                .collect()
        }),
        None => None,
    };
    Ok(Json(SessionOut {
        user: app.auth.handle_only(&s.user),
        csrf: s.csrf,
        open_questions,
        notification_warning: crate::service::undelivered(&app)
            .map(|s| hgl_ai_proto::redact::single_line(&s, 2048)),
        stale_after_secs: app.cfg.stale_after().as_secs(),
        hosts_ttl_secs: hgl_ai_bus::HOSTS_TTL.as_secs(),
        github_repos: app.cfg.github.repos.clone(),
        forge_links: public_links(&app.cfg.github),
        work_labels: app.cfg.github.work_labels.clone(),
        timezone: app.cfg.owner.timezone.name(),
    }))
}

#[derive(Serialize)]
pub struct ViewerOut {
    /// The hub user (`viewer`): read-only subject permissions on the telemetry buckets
    /// (replies are not enforced until hgl-ai#141).
    pub user: String,
    /// Its NKey seed: the page keeps it in memory only.
    pub seed: String,
    /// Where the hub's WebSocket listener is, on the console's own origin.
    pub path: &'static str,
}

/// The path the TLS proxy serves the hub's WebSocket listener at (docs/install.md).
pub const NATS_PATH: &str = "/nats";

/// `GET /api/viewer`: the `viewer` credential, for a signed-in page only.
pub async fn viewer(State(app): AppState, h: HeaderMap) -> Result<Json<ViewerOut>, ApiError> {
    session(&app, &h)?;
    let Some(path) = app.console.viewer_credential.as_deref() else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no [console] viewer_credential: rerun `hgl-ai server install` (docs/install.md)",
        ));
    };
    let file = hgl_ai_config::expand(path).unwrap_or_else(|_| path.into());
    match hgl_ai_bus::read_credential(&file) {
        Ok(Some(hgl_ai_bus::Credential::Nkey { seed, user, .. })) => Ok(Json(ViewerOut {
            user: user.unwrap_or_else(|| "viewer".into()),
            seed,
            path: NATS_PATH,
        })),
        Ok(_) => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the viewer credential is not a hub user's",
        )),
        Err(e) => {
            tracing::warn!("reading the viewer credential: {e}");
            Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the viewer credential cannot be read",
            ))
        }
    }
}

/// `GET /api/reports` serves redacted Markdown and the public fields the tab displays.
pub async fn reports(State(app): AppState, h: HeaderMap) -> Result<Json<Vec<Value>>, ApiError> {
    session(&app, &h)?;
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not read the status reports.",
        )
    };
    let Some(bus) = app.hub() else {
        return Err(unavailable());
    };
    match crate::recent_reports(bus).await {
        Ok(rows) => Ok(Json(
            rows.into_iter()
                .map(|(seq, status)| {
                    let at = hgl_ai_proto::parse_stamp(&status.at).map(|_| status.at);
                    json!({
                        "seq": seq.to_string(),
                        "at": at,
                        "sender": status.sender,
                        "body": hgl_ai_proto::redact::redact(&status.body)
                    })
                })
                .collect::<Vec<_>>(),
        )),
        Err(_) => Err(unavailable()),
    }
}
