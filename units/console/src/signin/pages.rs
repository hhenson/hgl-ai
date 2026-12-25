//! Server-rendered sign-in pages, passkeys and sign-out.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use webauthn_rs::prelude::{
    PublicKeyCredential, RegisterPublicKeyCredential, RequestChallengeResponse,
};

use super::auth::{AuthError, FLOW_COOKIE, LOGIN_COOKIE, OWN_COOKIES, Provider, Session};
use super::settings::Identity;
use super::store::Known;
use crate::web::App;

type AppState = State<Arc<App>>;

/// The header in which the page sends its key ([`super::Auth::page_key`]).
pub const PAGE_KEY_HEADER: &str = "x-hgl-page-key";

/// Take every cookie off a request that is not the console's own. A browser sends a cookie to
/// all ports of its host name, so those of v2's console come here too (hgl-ai#3931). Nothing
/// after this can read, keep or pass on one, nor does an odd one hide the console's.
pub fn only_own_cookies(h: &mut HeaderMap) {
    let is_own = |cookie: &&[u8]| {
        let name = cookie.split(|b| *b == b'=').next().unwrap_or_default();
        cookie.is_ascii() && OWN_COOKIES.iter().any(|own| own.as_bytes() == name)
    };
    let sent = h.get_all(header::COOKIE).iter();
    let own: Vec<&[u8]> = sent
        .flat_map(|v| v.as_bytes().split(|b| *b == b';'))
        .map(<[u8]>::trim_ascii)
        .filter(is_own)
        .collect();
    let own = own.join(&b"; "[..]);
    h.remove(header::COOKIE);
    if !own.is_empty()
        && let Ok(mut own) = HeaderValue::from_bytes(&own)
    {
        own.set_sensitive(true);
        h.insert(header::COOKIE, own);
    }
}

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
         <script type=\"module\" src=\"/passkey.js\"></script></head><body class=\"signin\">\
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

fn page_key(h: &HeaderMap) -> Option<&str> {
    h.get(PAGE_KEY_HEADER).and_then(|v| v.to_str().ok())
}

/// The signed-in user of a request: it has the session's cookie and its page key.
pub fn session(app: &App, h: &HeaderMap) -> Option<Session> {
    app.auth.session(cookies(h), page_key(h))
}

/// Why [`poster`] takes a request for nobody's, or a route that acts for the user refuses them.
#[derive(Debug)]
pub struct Refused(pub(crate) StatusCode, pub(crate) &'static str);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        json_error(self.0, self.1)
    }
}

/// The user behind a request that acts for them: signed in, and from the console's own page.
/// Every route that writes asks this first.
pub fn poster(app: &App, h: &HeaderMap) -> Result<Session, Refused> {
    let s = session(app, h).ok_or(Refused(StatusCode::UNAUTHORIZED, "not signed in"))?;
    if !same_origin(app, h) {
        return Err(Refused(
            StatusCode::FORBIDDEN,
            "not from the console's page",
        ));
    }
    Ok(s)
}

/// `GET /api/session`: who is signed in, by the handle and never the email. `id` tells two
/// users apart, since a handle can go to another one, and some have none (hgl-ai#4654). Without
/// a session, whether there is a sign-in at all.
pub async fn session_info(State(app): AppState, h: HeaderMap) -> Response {
    match session(&app, &h) {
        Some(s) => match app.auth.id_of(&s.user) {
            Some(id) => Json(json!({
                "id": id,
                "user": app.auth.handle_only(&s.user),
                "may_enrol": app.auth.may_enrol(&s),
            }))
            .into_response(),
            None => json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the console cannot read who you are; try again",
            ),
        },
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

/// The sign-in page, for a signed-in browser too: opening a page sends no page key.
pub async fn signin(State(app): AppState) -> Response {
    if let Err(e) = app.auth.ready() {
        return auth_failure(e);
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
    match app
        .auth
        .google_callback(&q.code, &q.state, cookies(&h))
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
    let who = format!(
        "Signed in as <strong>{}</strong> through {}.",
        esc(&app.auth.display(&user)),
        esc(&via.to_string())
    );
    with_cookies(
        register_page(&who, &ticket),
        [Ok(app.auth.clear_cookie(FLOW_COOKIE))],
    )
}

/// `who` is HTML. The ticket is for the page's script.
fn register_page(who: &str, ticket: &str) -> Response {
    let body = format!(
        "<p>{who} Register a passkey for this device; you sign in with it from now on.</p>\
         <p><button type=\"button\" id=\"passkey-register\" data-ticket=\"{}\">Register a passkey</button></p>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>",
        esc(ticket)
    );
    Html(page("Register a passkey", &body)).into_response()
}

/// Signed in by a passkey that is already known, such as a phone's: one for this device.
/// The tab takes the ticket along to [`device`].
pub async fn enrol_known(State(app): AppState, h: HeaderMap) -> Response {
    match poster(&app, &h).map(|s| app.auth.enrol_known(&s)) {
        Ok(Ok(ticket)) => {
            Json(json!({ "redirect": "/auth/device", "ticket": ticket })).into_response()
        }
        Ok(Err(e)) => json_auth_error(e),
        Err(r) => r.into_response(),
    }
}

/// The page to which [`enrol_known`] sends. It is the same for everybody.
pub async fn device() -> Response {
    register_page("You signed in with a passkey of another device.", "")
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
    match app
        .auth
        .github_callback(&q.code, &q.state, cookies(&h))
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
    match app
        .auth
        .apple_callback(&q.code, &q.state, cookies(&h))
        .await
    {
        Ok(id) => enrol_page(&app, id),
        Err(e) => auth_failure(e),
    }
}

fn json_error(status: StatusCode, m: &str) -> Response {
    (status, Json::<Value>(json!({ "error": m }))).into_response()
}

pub(crate) fn json_auth_error(e: AuthError) -> Response {
    let status = match e {
        AuthError::NotAllowed(_) => StatusCode::FORBIDDEN,
        AuthError::Setup(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    json_error(status, &told(&e))
}

/// The one answer that gives the page key. What the browser was signed in with before ends.
fn signed_in(app: &App, h: &HeaderMap, s: &Session) -> Response {
    if let Err(e) = app.auth.end_earlier(s, cookies(h), page_key(h)) {
        return json_auth_error(e);
    }
    let key = match app.auth.page_key(s) {
        Ok(key) => key,
        Err(e) => return json_auth_error(e),
    };
    with_cookies(
        Json(json!({ "redirect": "/", "page_key": key })).into_response(),
        [
            app.auth.session_cookie(s),
            Ok(app.auth.clear_cookie(LOGIN_COOKIE)),
        ],
    )
}

#[derive(Deserialize)]
pub struct Start {
    #[serde(default)]
    ticket: String,
}

pub async fn register_start(State(app): AppState, h: HeaderMap, Json(r): Json<Start>) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    match app.auth.register_start(&r.ticket) {
        Ok(ccr) => Json(ccr).into_response(),
        Err(e) => json_auth_error(e),
    }
}

#[derive(Deserialize)]
pub struct Finish {
    ticket: String,
    credential: RegisterPublicKeyCredential,
}

pub async fn register_finish(
    State(app): AppState,
    h: HeaderMap,
    Json(r): Json<Finish>,
) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    match app.auth.register_finish(&r.ticket, &r.credential) {
        Ok(s) => signed_in(&app, &h, &s),
        Err(e) => json_auth_error(e),
    }
}

/// The challenge, and what the page sends back with the passkey's answer.
#[derive(Serialize)]
struct Asked {
    #[serde(flatten)]
    ask: RequestChallengeResponse,
    started: String,
}

#[derive(Deserialize)]
pub struct Answered {
    started: String,
    credential: PublicKeyCredential,
}

pub async fn login_start(State(app): AppState, h: HeaderMap) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    match app.auth.login_start() {
        Ok((ask, login)) => with_cookies(
            Json(Asked {
                ask,
                started: login.sealed,
            })
            .into_response(),
            [app.auth.pending_cookie(LOGIN_COOKIE, &login.id)],
        ),
        Err(e) => json_auth_error(e),
    }
}

/// The challenge for a new touch, which a tap on what the deputy may do needs
/// ([`crate::tap`]). Its answer goes with the tap.
pub async fn touch_start(State(app): AppState, h: HeaderMap) -> Response {
    match poster(&app, &h).map(|s| app.auth.touch_start(&s)) {
        Ok(Ok((ask, started))) => Json(Asked { ask, started }).into_response(),
        Ok(Err(e)) => json_auth_error(e),
        Err(refused) => refused.into_response(),
    }
}

pub async fn login_finish(State(app): AppState, h: HeaderMap, Json(r): Json<Answered>) -> Response {
    if !same_origin(&app, &h) {
        return json_error(StatusCode::FORBIDDEN, "not from the console's page");
    }
    let Some(login) = app.auth.started_login(cookies(&h), r.started) else {
        return json_error(StatusCode::BAD_REQUEST, "the sign-in expired; try again");
    };
    match app.auth.login_finish(&login, &r.credential) {
        Ok(s) => signed_in(&app, &h, &s),
        Err(e) => json_auth_error(e),
    }
}

/// The page of the user's passkeys. Its script asks for the list ([`own_passkeys`]) with the
/// page key, and sends whoever has none to the sign-in.
pub async fn passkeys() -> Response {
    let body = "<p>The passkeys that can sign in as you. Remove a lost device's: every device that signed in with it is signed out at once.</p>\
         <p>One passkey can be on several devices, or have signed in another one. If the lost device has the one that you are signed in with, remove that one too.</p>\
         <ul class=\"passkeys\"></ul>\
         <p id=\"auth-status\" role=\"status\" aria-live=\"polite\"></p>\
         <noscript><p>The list needs JavaScript.</p></noscript>\
         <p>Then sign the device out at GitHub, Apple and Google too, before you add a passkey again. Else it can register one through them, or be given your new one.</p>";
    Html(page("Your passkeys", body)).into_response()
}

/// `GET /api/passkeys`: the user's own, and which one this session began with.
pub async fn own_passkeys(State(app): AppState, h: HeaderMap) -> Response {
    let Some(s) = session(&app, &h) else {
        return json_error(StatusCode::UNAUTHORIZED, "not signed in");
    };
    match app.auth.own_passkeys(&s) {
        Ok(own) => {
            let row = |p: &Known| {
                json!({
                    "id": p.id, "added_at": p.added_at, "last_used": p.last_used,
                    "in_use": p.id == s.passkey,
                })
            };
            let rows: Vec<Value> = own.iter().map(row).collect();
            Json(json!({ "passkeys": rows })).into_response()
        }
        Err(e) => json_auth_error(e),
    }
}

#[derive(Deserialize)]
pub struct Removal {
    id: String,
}

pub async fn remove(State(app): AppState, h: HeaderMap, Json(r): Json<Removal>) -> Response {
    let s = match poster(&app, &h) {
        Ok(s) => s,
        Err(refused) => return refused.into_response(),
    };
    match app.auth.remove_own(&s, &r.id) {
        Ok(()) => Json(json!({ "removed": r.id })).into_response(),
        Err(e) => json_auth_error(e),
    }
}

/// End the session of the request. Its cookie stays, and opens nothing: an answer that takes it
/// away can reach the browser after a new sign-in, and would take that one's (hgl-ai#5000).
pub async fn signout(State(app): AppState, h: HeaderMap) -> Response {
    let s = match poster(&app, &h) {
        Ok(s) => s,
        Err(r) => return r.into_response(),
    };
    match app.auth.sign_out(&s) {
        Ok(()) => Redirect::to("/").into_response(),
        Err(e) => json_auth_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_consoles_own_cookies_stay_on_a_request() {
        let left = |sent: &[&'static [u8]]| {
            let mut h = HeaderMap::new();
            for cookies in sent {
                h.append(
                    header::COOKIE,
                    HeaderValue::from_bytes(cookies).expect("a header"),
                );
            }
            only_own_cookies(&mut h);
            assert!(h.get_all(header::COOKIE).iter().count() <= 1);
            // Whoever prints the headers prints none of the console's either.
            assert!(!format!("{h:?}").contains("hgl_v3"), "{h:?}");
            cookies(&h).map(str::to_owned)
        };
        let v2: &[u8] = b"hgl_session=a; hgl_flow=b; hgl_login=c";
        assert_eq!(left(&[]), None);
        assert_eq!(left(&[v2, b""]), None);
        assert_eq!(left(&[v2, b"hgl_v3_sessions=a; x=hgl_v3_session=b"]), None);
        assert_eq!(
            left(&[
                b"caf\xe9=d;hgl_v3_flow=1;hgl_session=a",
                b"hgl_v3_session=2; hgl_v3_login=\xe9;  hgl_v3_session=3",
            ])
            .as_deref(),
            Some("hgl_v3_flow=1; hgl_v3_session=2; hgl_v3_session=3")
        );
    }
}
