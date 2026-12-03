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

/// Whether every path segment keeps its boundary after one percent-decoding. A proxy
/// that unescapes separators before normalizing must not move a generated link outside
/// its configured root; ordinary escaped text (a space, a unicode letter) stays public.
fn stable_public_path(path: &str) -> bool {
    path.split('/').all(|raw| {
        let lower = raw.to_ascii_lowercase();
        !lower.contains("%2f") && !lower.contains("%5c") && {
            let decoded = lower.replace("%2e", ".");
            decoded != "." && decoded != ".."
        }
    })
}

/// A public HTTPS deployment root: only the origin and path, so credentials, query and
/// fragment never reach the browser. Empty for anything but a stable parsed HTTPS URL.
fn public_web_base(value: &str) -> String {
    let Ok(url) = url::Url::parse(value) else {
        return String::new();
    };
    if url.scheme() != "https" || url.host_str().is_none() || !stable_public_path(url.path()) {
        return String::new();
    }
    let mut base = url.origin().ascii_serialization();
    base.push_str(url.path().trim_end_matches('/'));
    base
}

/// A URL path segment a forge owner or repository name may occupy.
fn public_segment(value: &str) -> Option<&str> {
    let safe = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    safe.then_some(value)
}

/// The page's public link metadata from the shared resolver. The session shape stays
/// `<repo> -> {owner, web_base}`; provider, API and clone settings never leave the server.
fn public_links(
    config: &hgl_ai_config::Config,
) -> Result<std::collections::BTreeMap<String, ForgeLink>, ApiError> {
    let resolved = match config.resolve_forge_repos() {
        Ok(resolved) => resolved,
        Err(_) if config.forge.is_none() => {
            return Ok(config
                .github
                .repos
                .iter()
                .map(|repo| {
                    (
                        repo.clone(),
                        ForgeLink {
                            owner: String::new(),
                            web_base: String::new(),
                        },
                    )
                })
                .collect());
        }
        Err(_) => {
            return Err(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid forge configuration",
            ));
        }
    };
    Ok(resolved
        .into_iter()
        .map(|(repo, profile)| {
            let link = match (public_segment(&profile.owner), public_segment(&repo)) {
                (Some(owner), Some(_)) => ForgeLink {
                    owner: owner.to_owned(),
                    web_base: public_web_base(&profile.web_base),
                },
                _ => ForgeLink {
                    owner: String::new(),
                    web_base: String::new(),
                },
            };
            (repo, link)
        })
        .collect())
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
        forge_links: public_links(&app.cfg)?,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn links(
        owner: &str,
        web_url: &str,
        repos: &[&str],
    ) -> std::collections::BTreeMap<String, ForgeLink> {
        let mut config = hgl_ai_config::Config::new("test");
        config.github = hgl_ai_config::Github {
            owner: owner.into(),
            web_url: web_url.into(),
            repos: repos.iter().map(|r| (*r).to_string()).collect(),
            ..hgl_ai_config::Github::default()
        };
        public_links(&config).unwrap()
    }

    #[test]
    fn public_links_project_only_an_https_origin_and_path() {
        let l = links(
            "acme",
            "https://user:secret@forge.invalid/root/?token=secret#frag",
            &["widgets"],
        );
        assert_eq!(l["widgets"].owner, "acme");
        assert_eq!(l["widgets"].web_base, "https://forge.invalid/root");
        assert!(!serde_json::to_string(&l).unwrap().contains("secret"));

        for bad in [
            "http://forge.invalid/root",
            "javascript:alert(1)",
            "ftp://forge.invalid/root",
            "not a url",
            "",
        ] {
            assert_eq!(
                links("acme", bad, &["widgets"])["widgets"].web_base,
                "",
                "{bad}"
            );
        }
        assert_eq!(
            links("acme", "https://forge.invalid/", &["widgets"])["widgets"].web_base,
            "https://forge.invalid"
        );
        // Ordinary escaped text stays public; a decoding boundary change does not.
        assert_eq!(
            links("acme", "https://forge.invalid/my%20root", &["widgets"])["widgets"].web_base,
            "https://forge.invalid/my%20root"
        );
        for bad in [
            "https://forge.invalid/root%2F..%2Fevil",
            "https://forge.invalid/root/a%5Cb",
        ] {
            assert_eq!(
                links("acme", bad, &["widgets"])["widgets"].web_base,
                "",
                "{bad}"
            );
        }
        // The URL parser normalizes dot segments, so the projection is still a clean path.
        assert_eq!(
            links(
                "acme",
                "https://forge.invalid/root/%2e%2e/evil",
                &["widgets"]
            )["widgets"]
                .web_base,
            "https://forge.invalid/evil"
        );
    }

    #[test]
    fn public_links_refuse_unsafe_owners_and_repositories() {
        for owner in ["", ".", "..", "ac/me", "acme?x", "acme#x", "acme@evil"] {
            let l = links(owner, "https://forge.invalid/root", &["widgets"]);
            assert_eq!(l["widgets"].owner, "", "{owner}");
            assert_eq!(l["widgets"].web_base, "", "{owner}");
        }
        for repo in ["bad/repo", "..", "widgets?x"] {
            let l = links("acme", "https://forge.invalid/root", &[repo]);
            assert_eq!(l[repo].owner, "", "{repo}");
            assert_eq!(l[repo].web_base, "", "{repo}");
        }
    }
}
