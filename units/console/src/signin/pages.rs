//! Server-rendered sign-in pages, passkeys and sign-out.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use webauthn_rs::prelude::{PublicKeyCredential, RegisterPublicKeyCredential};

use super::auth::{
    Auth, AuthError, ENROL_COOKIE, FLOW_COOKIE, LOGIN_COOKIE, Provider, SESSION_COOKIE, Session,
};
use super::settings::Identity;
use crate::web::App;

type AppState = State<Arc<App>>;

fn cookies(h: &HeaderMap) -> Option<&str> {
    h.get(header::COOKIE).and_then(|v| v.to_str().ok())
}

/// Escape text for HTML element content and quoted attribute values.
fn esc(s: &str) -> String {
    let mut output = String::with_capacity(s.len());
    pulldown_cmark_escape::escape_html(&mut output, s).expect("writing to a string");
    output
}

/// The frame of a page. Every value from a form or a provider passes through [`esc`]. The
/// addresses are absolute: a sign-in needs the console at the root of its origin.
fn page(title: &str, body: &str) -> String {
    let title = esc(title);
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} · hgl-ai v3</title>\
         <link rel=\"stylesheet\" href=\"/app.css\"><link rel=\"stylesheet\" href=\"/signin.css\">\
         <script src=\"/passkey.js\" defer></script></head><body class=\"signin\">\
         <header><h1><a href=\"/\">hgl-ai <span>v3</span></a></h1></header>\
         <main id=\"main\"><h2>{title}</h2>{body}</main></body></html>"
    )
}

/// A POST from one of our own pages: `Origin` is the console's (or, without it, the
/// browser says the request is same-origin).
fn same_origin(app: &App, h: &HeaderMap) -> bool {
    match h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(o) => app.auth.origin().is_ok_and(|own| o == own),
        None => h
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s == "same-origin"),
    }
}

/// The signed-in user of a request.
pub fn session(app: &App, h: &HeaderMap) -> Option<Session> {
    app.auth.session(cookies(h))
}

/// Why [`poster`] takes a request for nobody's.
#[derive(Debug)]
pub struct Refused(StatusCode, &'static str);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        json_error(self.0, self.1)
    }
}

/// The user behind a request that acts for them: signed in, from the console's own page and
/// with the session's token. Every route that writes asks this first.
pub fn poster(app: &App, h: &HeaderMap, token: &str) -> Result<Session, Refused> {
    let s = session(app, h).ok_or(Refused(StatusCode::UNAUTHORIZED, "not signed in"))?;
    if !same_origin(app, h) || token.is_empty() || token != s.csrf {
        return Err(Refused(
            StatusCode::FORBIDDEN,
            "Invalid origin or session token. Reload the page.",
        ));
    }
    Ok(s)
}

/// `GET /api/session`: who is signed in, by the handle and never the email, with the token
/// for [`poster`]. Without one, whether there is a sign-in at all.
pub async fn session_info(State(app): AppState, h: HeaderMap) -> Response {
    match session(&app, &h) {
        Some(s) => Json(json!({
            "user": app.auth.handle_only(&s.user),
            "csrf": s.csrf,
            "may_enrol": app.auth.may_enrol(&s),
        }))
        .into_response(),
        None => {
            let ready = app.auth.ready().is_ok();
            let answer = json!({ "error": "not signed in", "sign_in": ready });
            (StatusCode::UNAUTHORIZED, Json(answer)).into_response()
        }
    }
}

/// `r` with what the browser is to keep.
fn with_cookies<const N: usize>(
    mut r: Response,
    cookies: [Result<String, AuthError>; N],
) -> Response {
    for c in cookies {
        match c.map(|c| c.parse()) {
            Ok(Ok(v)) => drop(r.headers_mut().append(header::SET_COOKIE, v)),
            Ok(Err(_)) => return auth_failure(AuthError::Setup("an unusable cookie".into())),
            Err(e) => return auth_failure(e),
        }
    }
    r
}

pub async fn signin(State(app): AppState, h: HeaderMap) -> Response {
    if let Err(e) = app.auth.ready() {
        return auth_failure(e);
    }
    if session(&app, &h).is_some() {
        return Redirect::to("/").into_response();
    }
    let mut body = String::from(
        "<p>Sign in with the passkey you registered on this device.</p>\
         <p><button type=\"button\" id=\"passkey-signin\">Sign in with a passkey</button></p>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>\
         <noscript><p>Passkeys need JavaScript.</p></noscript>\
         <h2>First sign-in, or a new device</h2><p>Prove who you are once; the console then registers a passkey for this device. With a passkey of another device you can also sign in above and then add one here.</p><ul class=\"providers\">",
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
        body.push_str("<li>No provider is configured: set <code>[console.sign_in.github]</code>, <code>[console.sign_in.apple]</code> or <code>[console.sign_in.google]</code>.</li>");
    }
    body.push_str("</ul>");
    Html(page("Sign in", &body)).into_response()
}

fn oauth_start(app: &App, p: Provider) -> Response {
    match app.auth.oauth_start(p) {
        Ok((url, binding)) => with_cookies(
            Redirect::to(&url).into_response(),
            [app.auth.pending_cookie(FLOW_COOKIE, &binding)],
        ),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Html(page("Sign-in", &esc(&told(&e)))),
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

/// What a reader is told: anyone reads these pages, so not which file is wrong.
fn told(e: &AuthError) -> String {
    if let AuthError::Setup(why) = e {
        tracing::warn!("the sign-in: {why}");
        return "The sign-in is not set up. The console's health check says what is missing."
            .into();
    }
    e.to_string()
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
        esc(&told(&e))
    );
    (status, Html(page("Sign-in failed", &body))).into_response()
}

/// The page after a provider vouched: register this device's passkey.
fn enrol_page(app: &App, (user, via): (String, Identity)) -> Response {
    let ticket = app.auth.enrol_ticket(user.clone(), &via);
    with_cookies(
        register_page(&app.auth, &user, &via.to_string()),
        [
            app.auth.pending_cookie(ENROL_COOKIE, &ticket),
            Ok(app.auth.clear_cookie(FLOW_COOKIE)),
        ],
    )
}

fn register_page(auth: &Auth, user: &str, via: &str) -> Response {
    let body = format!(
        "<p>Signed in as <strong>{}</strong> through {}. Register a passkey for this device; you sign in with it from now on.</p>\
         <p><button type=\"button\" id=\"passkey-register\">Register a passkey</button></p>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>",
        esc(&auth.display(user)),
        esc(via)
    );
    Html(page("Register a passkey", &body)).into_response()
}

#[derive(Deserialize)]
pub struct CsrfForm {
    #[serde(default)]
    csrf: String,
}

/// Signed in by a passkey that is already known, such as a phone's: one for this device.
pub async fn enrol_known(State(app): AppState, h: HeaderMap, Form(f): Form<CsrfForm>) -> Response {
    let ticket = poster(&app, &h, &f.csrf).map(|s| app.auth.enrol_known(&s));
    match ticket {
        Ok(Ok(ticket)) => with_cookies(
            Json(json!({ "redirect": "/auth/device" })).into_response(),
            [app.auth.pending_cookie(ENROL_COOKIE, &ticket)],
        ),
        Ok(Err(e)) => json_auth_error(e),
        Err(r) => r.into_response(),
    }
}

/// The page to which [`enrol_known`] sends.
pub async fn device(State(app): AppState, h: HeaderMap) -> Response {
    let ticket = app.auth.cookie(cookies(&h), ENROL_COOKIE);
    match ticket.and_then(|t| app.auth.enrolling(&t)) {
        Some((user, via)) => register_page(&app.auth, &user, &via),
        None => Redirect::to("/signin").into_response(),
    }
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
    (status, Json::<Value>(json!({ "error": m }))).into_response()
}

fn json_auth_error(e: AuthError) -> Response {
    let status = match e {
        AuthError::NotAllowed(_) => StatusCode::FORBIDDEN,
        AuthError::Setup(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    json_error(status, &told(&e))
}

fn signed_in(app: &App, s: &Session, clear: &str) -> Response {
    with_cookies(
        Json(json!({ "redirect": "/" })).into_response(),
        [app.auth.session_cookie(s), Ok(app.auth.clear_cookie(clear))],
    )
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
        Ok(s) => {
            // The session that asked for one more passkey ends with it.
            if let Some(Err(e)) = session(&app, &h).map(|old| app.auth.sign_out(&old)) {
                return json_auth_error(e);
            }
            signed_in(&app, &s, ENROL_COOKIE)
        }
        Err(e) => json_auth_error(e),
    }
}

pub async fn login_start(State(app): AppState, h: HeaderMap) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    match app.auth.login_start() {
        Ok((rcr, login)) => with_cookies(
            Json(rcr).into_response(),
            [app.auth.pending_cookie(LOGIN_COOKIE, &login)],
        ),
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

/// The user's passkeys, and a way to take a lost device's off.
pub async fn passkeys(State(app): AppState, h: HeaderMap) -> Response {
    let Some(s) = session(&app, &h) else {
        return Redirect::to("/signin").into_response();
    };
    let own = match app.auth.own_passkeys(&s) {
        Ok(own) => own,
        Err(e) => return auth_failure(e),
    };
    let rows: String = (own.iter())
        .map(|p| {
            let (here, in_use) = if p.id == s.passkey {
                (
                    "<strong>You are signed in with this one.</strong> ",
                    "data-in-use ",
                )
            } else {
                ("", "")
            };
            format!(
                "<li>Added {}, last used {} {here}\
                 <button type=\"button\" {in_use}data-remove=\"{}\">Remove</button></li>",
                esc(&p.added_at),
                esc(p.last_used.as_deref().unwrap_or("never")),
                esc(&p.id)
            )
        })
        .collect();
    let body = format!(
        "<p>The passkeys that can sign in as you. Remove a lost device's: every device that signed in with it is signed out at once.</p>\
         <p>One passkey can be on several devices, or have signed in another one. If the lost device has the one that you are signed in with, remove that one too.</p>\
         <ul class=\"passkeys\" data-csrf=\"{}\">{rows}</ul>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>\
         <p>Then sign the device out at GitHub, Apple and Google too, before you add a passkey again. Else it can register one through them, or be given your new one.</p>",
        esc(&s.csrf)
    );
    Html(page("Your passkeys", &body)).into_response()
}

#[derive(Deserialize)]
pub struct Removal {
    #[serde(default)]
    csrf: String,
    id: String,
}

pub async fn remove(State(app): AppState, h: HeaderMap, Json(r): Json<Removal>) -> Response {
    let s = match poster(&app, &h, &r.csrf) {
        Ok(s) => s,
        Err(refused) => return refused.into_response(),
    };
    match app.auth.remove_own(&s, &r.id) {
        Ok(()) => Json(json!({ "removed": r.id })).into_response(),
        Err(e) => json_auth_error(e),
    }
}

pub async fn signout(State(app): AppState, h: HeaderMap, Form(f): Form<CsrfForm>) -> Response {
    let s = match poster(&app, &h, &f.csrf) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    if let Err(e) = app.auth.sign_out(&s) {
        return json_auth_error(e);
    }
    with_cookies(
        Redirect::to("/").into_response(),
        [Ok(app.auth.clear_cookie(SESSION_COOKIE))],
    )
}
