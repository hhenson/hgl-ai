//! Server-rendered sign-in pages, passkeys and sign-out.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};

use axum::response::{Html, IntoResponse, Redirect, Response};

use serde::Deserialize;
use webauthn_rs::prelude::{PublicKeyCredential, RegisterPublicKeyCredential};

use crate::App;
use crate::auth::{
    AuthError, ENROL_COOKIE, FLOW_COOKIE, LOGIN_COOKIE, PENDING_TTL, Provider, SESSION_COOKIE,
    Session,
};
use crate::html::{esc, page};

type AppState = State<Arc<App>>;

fn cookies(h: &HeaderMap) -> Option<&str> {
    h.get(header::COOKIE).and_then(|v| v.to_str().ok())
}

/// A POST from one of our own pages: `Origin` is the console's (or, without it, the
/// browser says the request is same-origin).
pub(super) fn same_origin(app: &App, h: &HeaderMap) -> bool {
    match h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(o) => o == app.auth.origin(),
        None => h
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s == "same-origin"),
    }
}

pub async fn signin(State(app): AppState, h: HeaderMap) -> Response {
    if app.auth.session(cookies(&h)).is_some() {
        return Redirect::to("/").into_response();
    }
    let mut body = String::from(
        "<p>Sign in with the passkey you registered on this device.</p>\
         <p><button type=\"button\" id=\"passkey-signin\">Sign in with a passkey</button></p>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>\
         <noscript><p>Passkeys need JavaScript.</p></noscript>\
         <h2>First sign-in, or a new device</h2><p>Prove who you are once; the console then registers a passkey for this device.</p><ul class=\"providers\">",
    );
    if app.auth.has_github() {
        body.push_str(
            "<li><a class=\"button\" href=\"/auth/github\">Continue with GitHub</a></li>",
        );
    }
    if app.auth.has_apple() {
        body.push_str("<li><a class=\"button\" href=\"/auth/apple\">Sign in with Apple</a></li>");
    }
    if app.auth.has_google() {
        body.push_str("<li><a class=\"button\" href=\"/auth/google\">Sign in with Google</a></li>");
    }
    if !app.auth.has_github() && !app.auth.has_apple() && !app.auth.has_google() {
        body.push_str("<li>No provider is configured: set <code>[console.github]</code>, <code>[console.apple]</code> or <code>[console.google]</code>.</li>");
    }
    body.push_str("</ul>");
    Html(page("Sign in", &body)).into_response()
}

fn oauth_start(app: &App, p: Provider) -> Response {
    match app.auth.oauth_start(p) {
        Ok((url, binding)) => {
            let mut r = Redirect::to(&url).into_response();
            if let Ok(v) = app
                .auth
                .set_cookie(FLOW_COOKIE, &binding, PENDING_TTL)
                .parse()
            {
                r.headers_mut().append(header::SET_COOKIE, v);
            }
            r
        }
        Err(e) => (
            StatusCode::NOT_FOUND,
            Html(page("Sign-in", &esc(&e.to_string()))),
        )
            .into_response(),
    }
}

pub async fn github_start(State(app): AppState) -> Response {
    oauth_start(&app, Provider::Github)
}

pub async fn apple_start(State(app): AppState) -> Response {
    oauth_start(&app, Provider::Apple)
}

pub async fn google_start(State(app): AppState) -> Response {
    oauth_start(&app, Provider::Google)
}

pub async fn google_callback(
    State(app): AppState,
    h: HeaderMap,
    Query(q): Query<Callback>,
) -> Response {
    if !q.error.is_empty() {
        return auth_failure(AuthError::Bad(format!("Google: {}", q.error)));
    }
    let binding = app.auth.cookie(cookies(&h), FLOW_COOKIE);
    match app
        .auth
        .google_callback(&q.code, &q.state, binding.as_deref())
        .await
    {
        Ok(id) => enrol_page(&app, id),
        Err(e) => auth_failure(e),
    }
}

fn auth_failure(e: AuthError) -> Response {
    let status = match e {
        AuthError::NotAllowed(_) => StatusCode::FORBIDDEN,
        AuthError::Provider(_) => StatusCode::BAD_GATEWAY,
        AuthError::Setup(_) => StatusCode::INTERNAL_SERVER_ERROR,
        AuthError::Bad(_) => StatusCode::BAD_REQUEST,
    };
    let body = format!(
        "<p>{}</p><p><a href=\"/signin\">Back to sign-in</a></p>",
        esc(&e.to_string())
    );
    (status, Html(page("Sign-in failed", &body))).into_response()
}

/// The page after a provider vouched: register this device's passkey.
fn enrol_page(app: &App, (user, via): (String, hgl_ai_config::Identity)) -> Response {
    let ticket = app.auth.enrol_ticket(user.clone(), via.clone());
    let body = format!(
        "<p>Signed in as <strong>{}</strong> through {}. Register a passkey for this device; you sign in with it from now on.</p>\
         <p><button type=\"button\" id=\"passkey-register\">Register a passkey</button></p>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>",
        esc(&app.auth.display(&user)),
        esc(&via.to_string())
    );
    let mut r = Html(page("Register a passkey", &body)).into_response();
    let h = r.headers_mut();
    for c in [
        app.auth.set_cookie(ENROL_COOKIE, &ticket, PENDING_TTL),
        app.auth.clear_cookie(FLOW_COOKIE),
    ] {
        if let Ok(v) = c.parse() {
            h.append(header::SET_COOKIE, v);
        }
    }
    r
}

#[derive(Deserialize)]
pub struct Callback {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    error: String,
}

pub async fn github_callback(
    State(app): AppState,
    h: HeaderMap,
    Query(q): Query<Callback>,
) -> Response {
    if !q.error.is_empty() {
        return auth_failure(AuthError::Bad(format!("GitHub: {}", q.error)));
    }
    let binding = app.auth.cookie(cookies(&h), FLOW_COOKIE);
    match app
        .auth
        .github_callback(&q.code, &q.state, binding.as_deref())
        .await
    {
        Ok(id) => enrol_page(&app, id),
        Err(e) => auth_failure(e),
    }
}

pub async fn apple_callback(
    State(app): AppState,
    h: HeaderMap,
    Form(q): Form<Callback>,
) -> Response {
    if !q.error.is_empty() {
        return auth_failure(AuthError::Bad(format!("Apple: {}", q.error)));
    }
    let binding = app.auth.cookie(cookies(&h), FLOW_COOKIE);
    match app
        .auth
        .apple_callback(&q.code, &q.state, binding.as_deref())
        .await
    {
        Ok(id) => enrol_page(&app, id),
        Err(e) => auth_failure(e),
    }
}

fn json_error(status: StatusCode, m: &str) -> Response {
    (status, Json(serde_json::json!({ "error": m }))).into_response()
}

fn json_auth_error(e: AuthError) -> Response {
    let status = match e {
        AuthError::NotAllowed(_) => StatusCode::FORBIDDEN,
        AuthError::Setup(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    json_error(status, &e.to_string())
}

fn signed_in(app: &App, s: &Session, clear: &str) -> Response {
    let mut r = Json(serde_json::json!({ "redirect": "/" })).into_response();
    let h = r.headers_mut();
    for c in [app.auth.session_cookie(s), app.auth.clear_cookie(clear)] {
        if let Ok(v) = c.parse() {
            h.append(header::SET_COOKIE, v);
        }
    }
    r
}

pub async fn register_start(State(app): AppState, h: HeaderMap) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    let Some(t) = app.auth.cookie(cookies(&h), ENROL_COOKIE) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "no enrolment: sign in with GitHub or Apple first",
        );
    };
    match app.auth.register_start(&t) {
        Ok(ccr) => Json(ccr).into_response(),
        Err(e) => json_auth_error(e),
    }
}

pub async fn register_finish(
    State(app): AppState,
    h: HeaderMap,
    Json(cred): Json<RegisterPublicKeyCredential>,
) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    let Some(t) = app.auth.cookie(cookies(&h), ENROL_COOKIE) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "no enrolment: sign in with GitHub or Apple first",
        );
    };
    match app.auth.register_finish(&t, &cred) {
        Ok(s) => signed_in(&app, &s, ENROL_COOKIE),
        Err(e) => json_auth_error(e),
    }
}

pub async fn login_start(State(app): AppState, h: HeaderMap) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    match app.auth.login_start() {
        Ok((rcr, login)) => {
            let mut r = Json(rcr).into_response();
            if let Ok(v) = app
                .auth
                .set_cookie(LOGIN_COOKIE, &login, PENDING_TTL)
                .parse()
            {
                r.headers_mut().append(header::SET_COOKIE, v);
            }
            r
        }
        Err(e) => json_auth_error(e),
    }
}

pub async fn login_finish(
    State(app): AppState,
    h: HeaderMap,
    Json(cred): Json<PublicKeyCredential>,
) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    let Some(l) = app.auth.cookie(cookies(&h), LOGIN_COOKIE) else {
        return json_error(StatusCode::BAD_REQUEST, "the sign-in expired; try again");
    };
    match app.auth.login_finish(&l, &cred) {
        Ok(s) => signed_in(&app, &s, LOGIN_COOKIE),
        Err(e) => json_auth_error(e),
    }
}

pub async fn signout(
    State(app): AppState,
    h: HeaderMap,
    Form(f): Form<crate::api::CsrfForm>,
) -> Response {
    let s = match crate::api::poster(&app, &h, &f.csrf) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    app.auth.sign_out(&s.id);
    let mut r = Redirect::to("/signin").into_response();
    if let Ok(v) = app.auth.clear_cookie(SESSION_COOKIE).parse() {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}
