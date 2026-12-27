//! Who is at the page (hgl-ai#3857, question 3): a passkey for each device. Reading needs no
//! sign-in; a route that acts for the user asks [`poster`] first. Moved from v2's console.

pub mod auth;
mod jwt;
pub mod keep;
mod pages;
pub mod sessions;
pub mod settings;
mod store;

use std::sync::Arc;

use axum::{
    Router,
    http::header::CONTENT_TYPE,
    routing::{get, post},
};

pub use auth::{Auth, Session};
pub use pages::{PAGE_KEY_HEADER, Refused, poster, session};
pub(crate) use pages::{json_auth_error, only_own_cookies};
pub use store::{Known, passkeys, remove_passkey};
pub(crate) use store::{Unguarded, guarded, look};

use crate::web::App;

/// A test's own directory, by a path without links, in one that others can write: a farm
/// builder has its temporary directories below such a one. It goes with the first value.
#[cfg(test)]
pub(crate) fn below_open() -> (tempfile::TempDir, std::path::PathBuf) {
    let open = tempfile::tempdir().unwrap();
    let own = open.path().canonicalize().unwrap().join("test");
    std::fs::create_dir(&own).unwrap();
    #[cfg(unix)]
    for (dir, mode) in [(open.path(), 0o775), (own.as_path(), 0o755)] {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    (open, own)
}

pub fn routes() -> Router<Arc<App>> {
    let file = |kind: &'static str, text: &'static str| {
        get(move || async move { ([(CONTENT_TYPE, kind)], text) })
    };
    let (css, js) = ("text/css; charset=utf-8", "text/javascript; charset=utf-8");
    Router::new()
        .route(
            "/signin.css",
            file(css, include_str!("../../web/signin.css")),
        )
        .route("/key.js", file(js, include_str!("../../web/key.js")))
        .route("/proof.js", file(js, include_str!("../../web/proof.js")))
        .route(
            "/passkey.js",
            file(js, include_str!("../../web/passkey.js")),
        )
        .route(
            "/session.js",
            file(js, include_str!("../../web/session.js")),
        )
        .route("/signin", get(pages::signin))
        .route("/api/session", get(pages::session_info))
        .route("/api/passkeys", get(pages::own_passkeys))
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
        .route("/auth/passkey/touch/start", post(pages::touch_start))
        .route("/auth/passkey/enrol", post(pages::enrol_known))
        .route("/auth/device", get(pages::device))
        .route("/auth/passkeys", get(pages::passkeys))
        .route("/auth/passkey/remove", post(pages::remove))
        .route("/auth/signout", post(pages::signout))
}
