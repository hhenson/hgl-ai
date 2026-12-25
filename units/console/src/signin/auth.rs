//! Sign-in (OWN-6): passkeys (WebAuthn), with a user's first sign-in and each new
//! device's passkey enrolled through GitHub or Sign in with Apple, or right after a sign-in
//! by a passkey that is already known. Nothing that the network says about a request lets
//! anyone in (hgl-ai#3857). Only `[console.sign_in] users` get in. Sessions are random ids
//! in HMAC-signed cookies (HttpOnly, Secure, SameSite=Strict) kept in memory and, less the
//! id, on the hub. A browser sends a cookie to every port of the host name, so the cookie
//! alone is no session: a request also carries the page key ([`Auth::page_key`]), which the
//! page keeps by its origin, port included (hgl-ai#4030).
//!
//! The OAuth flows bind the browser that started them with a short-lived cookie that is
//! `SameSite=None`, because Apple returns with a cross-site form POST; that cookie only
//! ever names a pending flow, never a session. A started sign-in is kept by its browser
//! alone, so no number of others ends it (hgl-ai#4044).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use chrono::Duration;
use hgl_ai_kit::{Check, Clock, Time, clock::utc_stamp};
use hmac::{Hmac, Mac};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use webauthn_rs::prelude::{
    CreationChallengeResponse, Passkey, PasskeyAuthentication, PasskeyRegistration,
    PublicKeyCredential, RegisterPublicKeyCredential, RequestChallengeResponse, Url, Uuid,
    Webauthn, WebauthnBuilder,
};

use super::{
    jwt,
    settings::{AppleOAuth, GithubOAuth, Identity, Person, SignIn, Unresolved},
    store::{Files, Known, StoredPasskey, StoredUser, passkey_id, read_secret},
};
use crate::settings::{Live, OPEN_FIX, Settings};

// Not v2's names: a cookie knows no port, so beside v2's console on one host name each
// would overwrite the other's.
pub const SESSION_COOKIE: &str = "hgl_v3_session";
pub const FLOW_COOKIE: &str = "hgl_v3_flow";
pub const LOGIN_COOKIE: &str = "hgl_v3_login";
/// All that the console sets and reads.
pub const OWN_COOKIES: [&str; 3] = [SESSION_COOKIE, FLOW_COOKIE, LOGIN_COOKIE];

/// The name under which [`Auth::page_key`] is computed. No cookie has it.
const PAGE_KEY_MAC: &str = "hgl_v3_page_key";

/// [`Session::via`] of a sign-in by a passkey.
const PASSKEY: &str = "passkey";

/// The sessions on the hub, each by [`session_key`].
pub const SESSIONS: &str = "doc.console.session.";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("{0}")]
    Setup(String),
    /// The request is not acceptable (bad state, stale flow, failed ceremony).
    #[error("{0}")]
    Bad(String),
    /// The identity is not on the allow-list.
    #[error("{0} may not sign in to this console")]
    NotAllowed(String),
    /// The provider failed or answered oddly.
    #[error("{0}")]
    Provider(String),
}

fn bad(m: impl Into<String>) -> AuthError {
    AuthError::Bad(m.into())
}

fn random() -> [u8; 32] {
    use std::io::Read as _;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .expect("reading /dev/urandom");
    b
}

/// 32 random bytes as hex.
pub fn random_hex() -> String {
    hex::encode(random())
}

/// Whether two texts are the same, in constant time over equal lengths.
fn same(a: &str, b: &str) -> bool {
    let differ = |acc, (a, b)| acc | (a ^ b);
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, differ) == 0
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// A signed-in user: the user's key (their email, `[console.sign_in] users`), how they
/// signed in, and when it began and ends (UTC seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The id in the cookie; never stored on the hub, where a session is keyed by its
    /// SHA-256.
    #[serde(skip, default)]
    pub id: String,
    pub user: String,
    /// `github:<login>`, `apple:<email>`, `google:<email>` or `passkey`.
    pub via: String,
    /// The passkey that it began with, by its short name. The session ends with it.
    #[serde(default)]
    pub passkey: String,
    pub began_at: i64,
    pub expires_at: i64,
    /// Bulk revocation generation at sign-in; compared against `all` and `user:<email>` cutoffs.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rev_gen: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// `doc.console.session.<sha256 of the id>`: a session's document on the hub.
pub fn session_key(id: &str) -> String {
    use sha2::Digest as _;
    format!("{SESSIONS}{}", hex::encode(Sha256::digest(id.as_bytes())))
}

/// A write of a session to the hub, done in the background so a sign-in never waits on it.
#[derive(Debug, Clone)]
pub enum Persist {
    Put(String, Session),
    Del(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Github,
    Apple,
    Google,
}

/// What a started OAuth flow sends to the provider. It is computed from the flow cookie
/// ([`Auth::flow`]), so nothing is kept for a flow.
struct Flow {
    state: String,
    nonce: String,
    /// PKCE `code_verifier` (Google).
    verifier: String,
}

/// A started sign-in by a passkey, as the browser keeps it.
pub struct Login {
    /// In the login cookie.
    pub id: String,
    /// In the page: the challenge and its end, for the console alone to read.
    pub sealed: String,
}

struct Enrolment {
    user: String,
    /// As [`Session::via`].
    via: String,
    /// The session that asked for one more passkey, by [`session_key`].
    session: Option<String>,
    /// The passkey being made, and the id under which its authenticator has the user.
    reg: Option<(Uuid, PasskeyRegistration)>,
    started: Time,
}

fn expand(p: &str) -> PathBuf {
    hgl_ai_kit::settings::expand(p).unwrap_or_else(|_| PathBuf::from(p))
}

/// `[console] url` as the origin that passkeys are bound to. v2's `public_origin`.
fn public_origin(url: Option<&str>) -> Result<Url, AuthError> {
    let error = || {
        let why = "url in [console] must be an HTTPS origin with an optional port, and no path";
        AuthError::Setup(why.into())
    };
    let url = url.ok_or_else(error)?;
    let authority = url.strip_prefix("https://").ok_or_else(error)?;
    if authority.contains(['/', '\\', '@', '?', '#'])
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(error());
    }
    let url = Url::parse(url).map_err(|_| error())?;
    if url.host_str().is_none() || url.port() == Some(0) {
        return Err(error());
    }
    Ok(url)
}

/// The console's sign-in state. The settings are those in force at each request.
pub struct Auth {
    live: Arc<Live>,
    clock: Arc<dyn Clock>,
    /// Opened once somebody may sign in.
    files: Mutex<Option<Arc<Files>>>,
    /// By [`session_key`].
    sessions: Mutex<HashMap<String, Session>>,
    persist: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Persist>>>,
    /// Of this run alone, so a started sign-in ends with it. Anyone who reaches the page can
    /// start one, so the browser keeps it: what is kept here for each could be crowded out.
    started: [u8; 32],
    /// The `state` of each flow that came back, until it would have ended. A provider takes
    /// its code once too, so the oldest can make room.
    used_flows: Mutex<HashMap<String, Time>>,
    enrolments: Mutex<HashMap<String, Enrolment>>,
    /// Each sign-in that a passkey has finished, until it would have ended. Only a known
    /// passkey adds one, so none makes room.
    used_logins: Mutex<HashMap<String, Time>>,
    http: reqwest::Client,
    jwks: jwt::JwksCache,
}

impl Session {
    /// Its name for others, which opens nothing: the last part of its document's.
    pub fn name(&self) -> String {
        session_key(&self.id).split_off(SESSIONS.len())
    }
}

impl Auth {
    pub fn new(live: Arc<Live>, clock: Arc<dyn Clock>) -> Result<Auth, AuthError> {
        // TLS through ring, as everywhere in hgl-ai (no other provider is linked).
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("hgl-ai-console")
            .build()
            .map_err(|e| AuthError::Setup(format!("HTTP client: {e}")))?;
        Ok(Auth {
            live,
            clock,
            files: Mutex::default(),
            sessions: Mutex::default(),
            persist: Mutex::default(),
            started: random(),
            used_flows: Mutex::default(),
            enrolments: Mutex::default(),
            used_logins: Mutex::default(),
            http,
            jwks: jwt::JwksCache::default(),
        })
    }

    fn set(&self) -> SignIn {
        self.live.now().sign_in
    }

    fn files(&self) -> Result<Arc<Files>, AuthError> {
        let set = self.set();
        let missing = |what: &str| AuthError::Setup(format!("set {what} in [console.sign_in]"));
        if set.users.is_empty() {
            return Err(missing("users"));
        }
        let dir = set.dir.ok_or_else(|| missing("dir"))?;
        let mut files = self.files.lock().expect("files");
        let open = match &*files {
            Some(open) if open.dir == dir => open.clone(),
            _ => files.insert(Arc::new(Files::open(&dir)?)).clone(),
        };
        self.live.guarded()?;
        Ok(open)
    }

    pub fn origin(&self) -> Result<String, AuthError> {
        let url = public_origin(self.live.now().url.as_deref())?;
        Ok(url.origin().ascii_serialization())
    }

    /// The relying party is the host alone, so a passkey of another port of it serves too.
    fn webauthn(&self) -> Result<Webauthn, AuthError> {
        let url = public_origin(self.live.now().url.as_deref())?;
        let rp_id = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        WebauthnBuilder::new(rp_id, &url)
            .and_then(|b| b.rp_name("hgl-ai console").build())
            .map_err(|e| AuthError::Setup(format!("passkeys for {url}: {e}")))
    }

    /// Whether somebody can sign in, or what is missing for it.
    pub fn ready(&self) -> Result<(), AuthError> {
        self.files()?.readable()?;
        self.webauthn().map(drop)
    }

    /// For the health check, which names no user.
    pub fn check(&self) -> Check {
        const NAME: &str = "sign-in";
        let Settings { sign_in: set, .. } = self.live.now();
        if set.users.is_empty() {
            return Check::ok(NAME, "off: [console.sign_in] has no users");
        }
        match self.ready() {
            Ok(()) => {
                let files = (self.files().and_then(|f| f.store()))
                    .map(|st| st.users.iter().map(|u| u.passkeys.len()).sum::<usize>());
                let (keys, sessions) = (
                    files.unwrap_or_default(),
                    self.sessions.lock().expect("sessions").len(),
                );
                Check::ok(NAME, format!("{keys} passkeys, {sessions} sessions"))
            }
            Err(e) => {
                let open = self.live.guarded().is_err_and(|e| e.open);
                let fix = if open {
                    OPEN_FIX
                } else {
                    "correct [console.sign_in], or the files it names; no restart is needed"
                };
                Check::warn(NAME, format!("nobody can sign in: {e}"), fix)
            }
        }
    }

    /// Until a failed read or write of the hub is tried again.
    pub fn retry(&self) -> std::time::Duration {
        self.live.now().tuning.hub_check()
    }

    pub fn has_github(&self) -> bool {
        self.set().github.is_some()
    }
    pub fn has_apple(&self) -> bool {
        self.set().apple.is_some()
    }
    pub fn has_google(&self) -> bool {
        self.set().google.is_some()
    }

    fn member(&self, user: &str) -> Option<Person> {
        self.set().member(user).cloned()
    }

    /// The handle that signs this user's words (OWN-10), if the settings give one.
    pub fn handle_of(&self, user: &str) -> Option<String> {
        self.member(user)?.handle
    }

    /// The user in a record that is read without a sign-in: `console:<uuid>`, by the random
    /// id that their passkeys are registered under. It gives no email away, stays when the
    /// settings change the handle, and is never another user's.
    pub fn id_of(&self, user: &str) -> Option<String> {
        let store = self.files().ok()?.store().ok()?;
        let known = store.users.iter().find(|u| u.user == user)?;
        Some(format!("console:{}", known.uuid))
    }

    /// The user as the page's header shows them: the handle only, never the email;
    /// `signed in` without a handle.
    pub fn handle_only(&self, user: &str) -> String {
        self.handle_of(user).unwrap_or_else(|| "signed in".into())
    }

    /// `This Dude (owner@example.com)`, or the key alone without a handle.
    pub fn display(&self, user: &str) -> String {
        match self.handle_of(user) {
            Some(h) => format!("{h} ({user})"),
            None => user.to_string(),
        }
    }

    fn pending(&self, started: Time) -> bool {
        self.clock.now() - started < self.set().figures.pending()
    }

    /// Add `v`, in the place of the oldest where there are `pending_most`.
    fn add<V>(&self, all: &mut HashMap<String, V>, id: String, v: V, at: fn(&V) -> Time) {
        let most = self.set().figures.pending_most as usize;
        while all.len() >= most {
            let oldest = all
                .iter()
                .min_by_key(|(_, v)| at(v))
                .map(|(k, _)| k.clone());
            all.remove(&oldest.expect("at least one"));
        }
        all.insert(id, v);
    }

    /// 32 bytes that only this run of the console can compute.
    fn derived(&self, what: &str, of: &str) -> [u8; 32] {
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&self.started).expect("any key length");
        m.update(what.as_bytes());
        m.update(b"=");
        m.update(of.as_bytes());
        m.finalize().into_bytes().into()
    }

    /// When what starts now ends (UTC seconds). The browser keeps it with the rest, so a
    /// later `pending_minutes` brings back nothing that was used and forgotten.
    fn end(&self) -> i64 {
        (self.clock.now() + self.set().figures.pending()).timestamp()
    }

    /// The end `at` (UTC seconds) of a started sign-in, while it is still to come.
    fn ahead(&self, at: i64) -> Option<Time> {
        Time::from_timestamp(at, 0).filter(|end| self.clock.now() < *end)
    }

    /// When a sign-in began that did so at `at` (UTC seconds), while it is pending.
    fn pending_since(&self, at: i64) -> Option<Time> {
        Time::from_timestamp(at, 0).filter(|at| self.pending(*at))
    }

    // ---- cookies ----

    fn mac(&self, name: &str, value: &str) -> Result<String, AuthError> {
        let files = self.files()?;
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&files.key).expect("any key length");
        m.update(name.as_bytes());
        m.update(b"=");
        m.update(value.as_bytes());
        Ok(hex::encode(&m.finalize().into_bytes()[..16]))
    }

    /// `<value>.<mac>`: the cookie value for `name`.
    pub fn sign(&self, name: &str, value: &str) -> Result<String, AuthError> {
        Ok(format!("{value}.{}", self.mac(name, value)?))
    }

    /// The value of a signed cookie, if its signature holds.
    pub fn verify(&self, name: &str, signed: &str) -> Option<String> {
        let (v, mac) = signed.rsplit_once('.')?;
        let want = self.mac(name, v).ok()?;
        same(&want, mac).then(|| v.to_string())
    }

    fn set_cookie(&self, name: &str, value: &str, max_age: Duration) -> Result<String, AuthError> {
        let (path, same_site) = match name {
            FLOW_COOKIE => ("/auth", "None"),
            LOGIN_COOKIE => ("/auth", "Strict"),
            _ => ("/", "Strict"),
        };
        Ok(format!(
            "{name}={}; Path={path}; HttpOnly; Secure; SameSite={same_site}; Max-Age={}",
            self.sign(name, value)?,
            max_age.num_seconds()
        ))
    }

    /// A cookie for a flow or a passkey challenge.
    pub fn pending_cookie(&self, name: &str, value: &str) -> Result<String, AuthError> {
        self.set_cookie(name, value, self.set().figures.pending())
    }

    /// Take a [`Self::pending_cookie`] away. Never the session's: the browser can have a newer
    /// one by the time it hears this.
    pub fn clear_cookie(&self, name: &str) -> String {
        format!("{name}=; Path=/auth; HttpOnly; Secure; SameSite=Strict; Max-Age=0")
    }

    /// Every verified value of cookie `name`. A browser sends several of one name if their
    /// paths differ, and a service on another port of the host name can have set one again.
    fn cookies(&self, header: Option<&str>, name: &str) -> impl Iterator<Item = String> {
        header
            .unwrap_or_default()
            .split(';')
            .filter_map(|c| c.trim().split_once('='))
            .filter(move |(k, _)| *k == name)
            .filter_map(move |(_, v)| self.verify(name, v))
    }

    // ---- sessions ----

    fn new_session(
        &self,
        user: String,
        via: String,
        passkey: String,
    ) -> Result<Session, AuthError> {
        let rev_gen = self.files()?.revocation_gen()?;
        let now = self.clock.now();
        let s = Session {
            id: random_hex(),
            user,
            via,
            passkey,
            began_at: now.timestamp(),
            expires_at: (now + self.set().figures.session()).timestamp(),
            rev_gen,
        };
        let key = session_key(&s.id);
        self.sessions
            .lock()
            .expect("sessions")
            .insert(key.clone(), s.clone());
        self.persist(Persist::Put(key, s.clone()));
        Ok(s)
    }

    /// Whether a session still lets its user in: neither over nor signed out, and both the
    /// user and the passkey are still known. An error: the files do not say.
    pub(super) fn holds(&self, key: &str, s: &Session) -> Result<bool, AuthError> {
        if s.expires_at <= self.clock.now().timestamp() || self.member(&s.user).is_none() {
            return Ok(false);
        }
        let files = self.files()?;
        Ok(!files.is_signed_out(key, s)? && files.store()?.has(&s.user, &s.passkey))
    }

    /// Queue a write to the hub; nothing while the hub is not connected yet.
    pub fn persist(&self, p: Persist) {
        if let Some(tx) = self.persist.lock().expect("persist").as_ref() {
            let _ = tx.send(p);
        }
    }

    /// Take the sessions kept on the hub (a restart), then send every change there.
    /// Sessions made before the hub answered are written now.
    pub fn attach(
        &self,
        stored: Vec<(String, Session)>,
        tx: tokio::sync::mpsc::UnboundedSender<Persist>,
    ) {
        let mut all = self.sessions.lock().expect("sessions");
        for (key, s) in stored {
            if self.holds(&key, &s).unwrap_or(true) {
                all.entry(key).or_insert(s);
            } else {
                let _ = tx.send(Persist::Del(key));
            }
        }
        for (key, s) in all.iter() {
            let _ = tx.send(Persist::Put(key.clone(), s.clone()));
        }
        *self.persist.lock().expect("persist") = Some(tx);
    }

    /// The session cookie for a new sign-in.
    pub fn session_cookie(&self, s: &Session) -> Result<String, AuthError> {
        self.set_cookie(SESSION_COOKIE, &s.id, self.set().figures.session())
    }

    /// The page key of a session: what the console's own page knows and no other port of its
    /// host name is sent. It is computed, not stored, since agents read the hub.
    pub fn page_key(&self, s: &Session) -> Result<String, AuthError> {
        self.mac(PAGE_KEY_MAC, &s.id)
    }

    /// Whether `page_key` is that of the session `id`.
    fn is_page_key(&self, id: &str, page_key: Option<&str>) -> bool {
        let own = self.mac(PAGE_KEY_MAC, id);
        page_key.is_some_and(|given| own.is_ok_and(|own| same(&own, given)))
    }

    /// The live session a `Cookie` header names, if `page_key` is its own; an identity no
    /// longer on the allow-list has none, nor has a passkey that was removed.
    pub fn session(&self, cookie_header: Option<&str>, page_key: Option<&str>) -> Option<Session> {
        let id = self
            .cookies(cookie_header, SESSION_COOKIE)
            .find(|id| self.is_page_key(id, page_key))?;
        self.live_session(id)
    }

    /// The session `id`, unless it is over.
    fn live_session(&self, id: String) -> Option<Session> {
        let key = session_key(&id);
        let mut all = self.sessions.lock().expect("sessions");
        let mut s = all.get(&key)?.clone();
        // Files that cannot be read now let nobody in, and end nothing.
        if !self.holds(&key, &s).ok()? {
            all.remove(&key);
            drop(all);
            self.persist(Persist::Del(key));
            return None;
        }
        s.id = id;
        Some(s)
    }

    /// End what the browser of the new sign-in `s` was signed in with, since its cookie is
    /// about to be replaced and no sign-out would reach it: each session of the same user
    /// that its cookies name, and another user's only with the page key.
    pub fn end_earlier(
        &self,
        s: &Session,
        cookie_header: Option<&str>,
        page_key: Option<&str>,
    ) -> Result<(), AuthError> {
        for id in self.cookies(cookie_header, SESSION_COOKIE) {
            let with_key = self.is_page_key(&id, page_key);
            if let Some(old) = self.live_session(id)
                && (old.user == s.user || with_key)
            {
                self.sign_out(&old)?;
            }
        }
        Ok(())
    }

    /// End a session. It stays ended after a restart that comes before the hub hears of it.
    pub fn sign_out(&self, s: &Session) -> Result<(), AuthError> {
        let key = session_key(&s.id);
        self.sessions.lock().expect("sessions").remove(&key);
        self.persist(Persist::Del(key.clone()));
        let now = self.clock.now().timestamp();
        self.files()?.sign_out(&key, s.expires_at, now)
    }

    fn sweep(&self) {
        for used in [&self.used_flows, &self.used_logins] {
            let mut used = used.lock().expect("used");
            used.retain(|_, end| self.clock.now() < *end);
        }
        self.enrolments
            .lock()
            .expect("enrolments")
            .retain(|_, e| self.pending(e.started));
        let mut gone = Vec::new();
        self.sessions.lock().expect("sessions").retain(|k, s| {
            let keep = self.holds(k, s).unwrap_or(true);
            if !keep {
                gone.push(k.clone());
            }
            keep
        });
        for k in gone {
            self.persist(Persist::Del(k));
        }
    }

    // ---- OAuth ----

    fn redirect_uri(&self, p: Provider) -> Result<String, AuthError> {
        let provider = match p {
            Provider::Github => "github",
            Provider::Apple => "apple",
            Provider::Google => "google",
        };
        Ok(format!("{}/auth/{provider}/callback", self.origin()?))
    }

    /// The flow of the browser with this flow cookie.
    fn flow(&self, p: Provider, binding: &str) -> Flow {
        let of = |what: &str| self.derived(&format!("{what} {p:?}"), binding);
        Flow {
            state: hex::encode(of("state")),
            nonce: hex::encode(of("nonce")),
            verifier: b64(&of("verifier")),
        }
    }

    /// Start an OAuth flow: the provider URL to send the browser to, and the value of the
    /// flow cookie that binds the browser.
    pub fn oauth_start(&self, p: Provider) -> Result<(String, String), AuthError> {
        self.ready()?;
        self.sweep();
        let set = self.set();
        let binding = format!("{}-{}", self.end(), random_hex());
        let Flow {
            state,
            nonce,
            verifier,
        } = self.flow(p, &binding);
        let redirect = self.redirect_uri(p)?;
        let url = match p {
            Provider::Github => {
                let g = set
                    .github
                    .as_ref()
                    .ok_or_else(|| bad("GitHub sign-in is not configured"))?;
                let mut u =
                    Url::parse(&g.authorize_url).map_err(|e| AuthError::Setup(e.to_string()))?;
                // `user:email`: the verified emails a user without a configured login
                // is found by.
                u.query_pairs_mut()
                    .append_pair("client_id", &g.client_id)
                    .append_pair("redirect_uri", &redirect)
                    .append_pair("scope", "user:email")
                    .append_pair("state", &state)
                    .append_pair("allow_signup", "false");
                u.to_string()
            }
            Provider::Apple => {
                let a = set
                    .apple
                    .as_ref()
                    .ok_or_else(|| bad("Sign in with Apple is not configured"))?;
                let mut u =
                    Url::parse(&a.authorize_url).map_err(|e| AuthError::Setup(e.to_string()))?;
                u.query_pairs_mut()
                    .append_pair("client_id", &a.client_id)
                    .append_pair("redirect_uri", &redirect)
                    .append_pair("response_type", "code")
                    .append_pair("scope", "email")
                    .append_pair("response_mode", "form_post")
                    .append_pair("state", &state)
                    .append_pair("nonce", &nonce);
                u.to_string()
            }
            Provider::Google => {
                let g = set
                    .google
                    .as_ref()
                    .ok_or_else(|| bad("Google sign-in is not configured"))?;
                let mut u =
                    Url::parse(&g.authorize_url).map_err(|e| AuthError::Setup(e.to_string()))?;
                use sha2::Digest as _;
                let challenge = b64(&Sha256::digest(verifier.as_bytes()));
                u.query_pairs_mut()
                    .append_pair("client_id", &g.client_id)
                    .append_pair("redirect_uri", &redirect)
                    .append_pair("response_type", "code")
                    .append_pair("scope", "openid email")
                    .append_pair("state", &state)
                    .append_pair("nonce", &nonce)
                    .append_pair("code_challenge", &challenge)
                    .append_pair("code_challenge_method", "S256")
                    .append_pair("prompt", "select_account");
                u.to_string()
            }
        };
        Ok((url, binding))
    }

    /// The flow that `state` came back for, by whichever flow cookie of the browser started it.
    fn take_flow(
        &self,
        p: Provider,
        state: &str,
        cookie_header: Option<&str>,
    ) -> Result<Flow, AuthError> {
        let (binding, flow) = self
            .cookies(cookie_header, FLOW_COOKIE)
            .map(|b| {
                let flow = self.flow(p, &b);
                (b, flow)
            })
            .find(|(_, flow)| same(&flow.state, state))
            .ok_or_else(|| {
                bad("this sign-in link is unknown, or of another browser; start again")
            })?;
        let end = binding.split_once('-').and_then(|(at, _)| at.parse().ok());
        let end = end
            .and_then(|at| self.ahead(at))
            .ok_or_else(|| bad("this sign-in expired; start again"))?;
        let mut used = self.used_flows.lock().expect("used");
        if used.contains_key(state) {
            return Err(bad("this sign-in link is used; start again"));
        }
        self.add(&mut used, state.to_owned(), end, |end| *end);
        Ok(flow)
    }

    /// GitHub's callback: the user behind `code`, by login or by a verified email.
    pub async fn github_callback(
        &self,
        code: &str,
        state: &str,
        cookie_header: Option<&str>,
    ) -> Result<(String, Identity), AuthError> {
        self.take_flow(Provider::Github, state, cookie_header)?;
        let set = self.set();
        let g = set
            .github
            .as_ref()
            .ok_or_else(|| bad("GitHub sign-in is not configured"))?;
        let secret = read_secret(&expand(&g.secret_file))?;
        let (login, token) = github_login(
            &self.http,
            g,
            &secret,
            code,
            &self.redirect_uri(Provider::Github)?,
            set.figures.provider(),
        )
        .await?;
        let emails = if set.github_needs_emails(&login) {
            github_emails(&self.http, g, &token, set.figures.provider()).await?
        } else {
            Vec::new()
        };
        self.allowed(Identity::Github(login), &emails)
    }

    /// Apple's callback (a form POST): the account email behind `code`.
    pub async fn apple_callback(
        &self,
        code: &str,
        state: &str,
        cookie_header: Option<&str>,
    ) -> Result<(String, Identity), AuthError> {
        let flow = self.take_flow(Provider::Apple, state, cookie_header)?;
        let set = self.set();
        let a = set
            .apple
            .as_ref()
            .ok_or_else(|| bad("Sign in with Apple is not configured"))?;
        let key = read_secret(&expand(&a.key_file))?;
        let valid = set.figures.apple_secret_seconds;
        let secret = apple_client_secret(a, &key, self.clock.now().timestamp(), valid)?;
        let t = token_reply(
            self.http
                .post(&a.token_url)
                .timeout(set.figures.provider())
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", a.client_id.as_str()),
                    ("client_secret", secret.as_str()),
                    ("code", code),
                    ("grant_type", "authorization_code"),
                    ("redirect_uri", &self.redirect_uri(Provider::Apple)?),
                ])
                .send()
                .await,
            "Apple",
        )
        .await?;
        let email = self
            .id_token_email(
                "Apple",
                &t,
                &a.jwks_url,
                &[&a.issuer],
                &a.client_id,
                &flow.nonce,
            )
            .await?;
        self.allowed(Identity::Apple(email), &[])
    }

    /// Google's callback: the account email behind `code` (OpenID Connect, PKCE).
    pub async fn google_callback(
        &self,
        code: &str,
        state: &str,
        cookie_header: Option<&str>,
    ) -> Result<(String, Identity), AuthError> {
        let flow = self.take_flow(Provider::Google, state, cookie_header)?;
        let set = self.set();
        let g = set
            .google
            .as_ref()
            .ok_or_else(|| bad("Google sign-in is not configured"))?;
        let secret = read_secret(&expand(&g.secret_file))?;
        let t = token_reply(
            self.http
                .post(&g.token_url)
                .timeout(set.figures.provider())
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", g.client_id.as_str()),
                    ("client_secret", secret.as_str()),
                    ("code", code),
                    ("code_verifier", flow.verifier.as_str()),
                    ("grant_type", "authorization_code"),
                    ("redirect_uri", &self.redirect_uri(Provider::Google)?),
                ])
                .send()
                .await,
            "Google",
        )
        .await?;
        let bare = g.issuer.trim_start_matches("https://");
        let email = self
            .id_token_email(
                "Google",
                &t,
                &g.jwks_url,
                &[&g.issuer, bare],
                &g.client_id,
                &flow.nonce,
            )
            .await?;
        self.allowed(Identity::Google(email), &[])
    }

    /// The verified email of a token reply's `id_token`: its signature against the
    /// provider's published keys, then issuer, audience, expiry, nonce, `email_verified`.
    async fn id_token_email(
        &self,
        who: &str,
        t: &TokenReply,
        jwks_url: &str,
        issuers: &[&str],
        audience: &str,
        nonce: &str,
    ) -> Result<String, AuthError> {
        let idt = t
            .id_token
            .clone()
            .ok_or_else(|| AuthError::Provider(format!("{who}: {}", t.failure())))?;
        let p = |m: String| AuthError::Provider(format!("{who}: {m}"));
        let (now, figures) = (self.clock.now(), self.set().figures);
        let kid = jwt::kid(&idt);
        let keys = self
            .jwks
            .keys(&self.http, jwks_url, kid.as_deref(), now, &figures)
            .await
            .map_err(p)?;
        let claims = jwt::verify(&idt, &keys).map_err(p)?;
        jwt::check(
            &claims,
            &jwt::Expect {
                issuers,
                audience,
                nonce,
                now: now.timestamp(),
                leeway: figures.clock_leeway_seconds.into(),
            },
        )
        .map_err(p)
    }

    /// The user an identity signs in as (`users`); none, or two, is refused.
    fn allowed(
        &self,
        id: Identity,
        github_emails: &[String],
    ) -> Result<(String, Identity), AuthError> {
        match self.set().resolve(&id, github_emails) {
            Ok(m) => Ok((m.email, id)),
            Err(Unresolved::NotListed) => {
                tracing::warn!(identity = %id, "refused a sign-in not on [console.sign_in] users");
                Err(AuthError::NotAllowed(id.to_string()))
            }
            Err(Unresolved::Ambiguous(users)) => {
                tracing::warn!(identity = %id, "refused a sign-in that matches {users:?}");
                Err(AuthError::Bad(format!(
                    "{id} matches more than one console user; link it in [console.sign_in] users"
                )))
            }
        }
    }

    // ---- passkeys ----

    /// After a provider vouched for `user`: an enrolment ticket. Who holds it registers a
    /// passkey, so it goes to the page and never into a cookie.
    pub fn enrol_ticket(&self, user: String, via: &Identity) -> String {
        self.ticket(user, via.to_string(), None, self.clock.now())
    }

    /// Whether `s` may add a passkey: it was itself begun by one just now. An older
    /// session may not, so that a stolen one does not become a way in for good.
    pub fn may_enrol(&self, s: &Session) -> bool {
        self.enrol_since(s).is_some()
    }

    fn enrol_since(&self, s: &Session) -> Option<Time> {
        let known = s.via == PASSKEY;
        known.then(|| self.pending_since(s.began_at)).flatten()
    }

    /// The ticket for one more passkey, after a sign-in by a known one. Its time runs from
    /// that sign-in, so asking late gives no longer.
    pub fn enrol_known(&self, s: &Session) -> Result<String, AuthError> {
        let began = self
            .enrol_since(s)
            .ok_or_else(|| bad("sign out and in again with a passkey first"))?;
        let asked = Some(session_key(&s.id));
        Ok(self.ticket(s.user.clone(), PASSKEY.into(), asked, began))
    }

    fn ticket(&self, user: String, via: String, session: Option<String>, began: Time) -> String {
        let t = random_hex();
        let e = Enrolment {
            user,
            via,
            session,
            reg: None,
            started: began,
        };
        let mut all = self.enrolments.lock().expect("enrolments");
        self.add(&mut all, t.clone(), e, |e| e.started);
        t
    }

    /// Whether a ticket is good: in time, and the session that asked for it is not over.
    fn good(&self, e: &Enrolment) -> bool {
        self.pending(e.started)
            && e.session.as_ref().is_none_or(|key| {
                let all = self.sessions.lock().expect("sessions");
                all.get(key)
                    .is_some_and(|s| self.holds(key, s).unwrap_or(false))
            })
    }

    /// Whom an enrolment is for, while its ticket is good.
    fn enrolling(&self, ticket: &str) -> Option<String> {
        let all = self.enrolments.lock().expect("enrolments");
        let e = all.get(ticket).filter(|e| self.good(e))?;
        Some(e.user.clone())
    }

    pub fn register_start(&self, ticket: &str) -> Result<CreationChallengeResponse, AuthError> {
        let user = self
            .enrolling(ticket)
            .ok_or_else(|| bad("this enrolment expired; sign in again"))?;
        self.ready()?;
        let (uuid, exclude) = {
            let st = self.files()?.store()?;
            match st.users.iter().find(|u| u.user == user) {
                Some(u) => (
                    u.uuid,
                    u.passkeys
                        .iter()
                        .map(|p| p.passkey.cred_id().clone())
                        .collect(),
                ),
                None => (Uuid::from_bytes(random_bytes16()), Vec::new()),
            }
        };
        let shown = self.handle_of(&user).unwrap_or_else(|| user.clone());
        let (ccr, reg) = self
            .webauthn()?
            .start_passkey_registration(uuid, &user, &shown, Some(exclude))
            .map_err(|e| bad(format!("starting the passkey: {e}")))?;
        let mut all = self.enrolments.lock().expect("enrolments");
        let e = all
            .get_mut(ticket)
            .ok_or_else(|| bad("this enrolment expired"))?;
        e.reg = Some((uuid, reg));
        Ok(ccr)
    }

    /// Store the new passkey and sign the user in.
    pub fn register_finish(
        &self,
        ticket: &str,
        cred: &RegisterPublicKeyCredential,
    ) -> Result<Session, AuthError> {
        let expired = || bad("this enrolment expired; sign in again");
        let (user, via, (uuid, reg)) = {
            let mut all = self.enrolments.lock().expect("enrolments");
            let e = all.get_mut(ticket).ok_or_else(expired)?;
            if !self.good(e) {
                all.remove(ticket);
                return Err(expired());
            }
            // Taken, so that two answers to one start do not both register.
            let reg = (e.reg.take()).ok_or_else(|| bad("the passkey was not started"))?;
            (e.user.clone(), e.via.clone(), reg)
        };
        // A failed ceremony keeps the ticket: the browser may start the passkey again.
        let pk = self
            .webauthn()?
            .finish_passkey_registration(cred, &reg)
            .map_err(|err| bad(format!("the passkey did not register: {err}")))?;
        self.enrolments.lock().expect("enrolments").remove(ticket);
        let id = passkey_id(pk.cred_id());
        self.files()?.change(|st| {
            let at = st.users.iter().position(|u| u.user == user);
            let at = at.unwrap_or_else(|| {
                st.users.push(StoredUser {
                    user: user.clone(),
                    uuid,
                    passkeys: Vec::new(),
                });
                st.users.len() - 1
            });
            st.users[at].passkeys.push(StoredPasskey {
                passkey: pk,
                added_at: utc_stamp(self.clock.now()),
                last_used: None,
            });
            Ok(())
        })?;
        tracing::info!(%user, %via, "registered a passkey");
        self.new_session(user, via, id)
    }

    /// The passkeys of the user of `s`.
    pub fn own_passkeys(&self, s: &Session) -> Result<Vec<Known>, AuthError> {
        let mut own = self.files()?.known()?;
        own.retain(|p| p.user == s.user);
        Ok(own)
    }

    /// Take a passkey off the user of `s`: a lost device. It may be the one that `s` began
    /// with, since a lost device can hold that one too; `s` then ends with it. But not the
    /// user's last one while no provider could let them in again.
    pub fn remove_own(&self, s: &Session, id: &str) -> Result<(), AuthError> {
        let provider = self.has_github() || self.has_apple() || self.has_google();
        if !provider && self.own_passkeys(s)?.iter().all(|p| p.id == id) {
            return Err(bad(
                "this is your only passkey, and no provider is set up to let you in again",
            ));
        }
        self.files()?.remove(id, |user| user == s.user)?;
        tracing::info!(user = %s.user, passkey = %id, "removed a passkey");
        Ok(())
    }

    /// The key of one started sign-in by a passkey. It seals one text, so a fixed nonce does.
    fn seal(&self, id: &str) -> LessSafeKey {
        let key = self.derived("login", id);
        LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).expect("32 bytes"))
    }

    /// What [`Self::login_start`] sealed, and its end, while that is to come.
    fn unseal(&self, login: &Login) -> Option<(PasskeyAuthentication, Time)> {
        let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&login.sealed);
        let mut text = sealed.ok()?;
        let nonce = Nonce::assume_unique_for_key([0; NONCE_LEN]);
        let key = self.seal(&login.id);
        let text = key.open_in_place(nonce, Aad::empty(), &mut text).ok()?;
        let (end, st) = serde_json::from_slice(text).ok()?;
        Some((st, self.ahead(end)?))
    }

    /// A passkey challenge over every allowed user's passkeys, and what the browser keeps
    /// of it.
    pub fn login_start(&self) -> Result<(RequestChallengeResponse, Login), AuthError> {
        self.challenge(random_hex(), |_| true)
    }

    /// A challenge for a new touch of a passkey by the user of `s`, and what the page sends
    /// back with its answer. It counts in that session alone, and once.
    pub fn touch_start(
        &self,
        s: &Session,
    ) -> Result<(RequestChallengeResponse, String), AuthError> {
        let nonce = random_hex();
        let (asks, login) = self.challenge(touch_id(s, &nonce), |user| user == s.user)?;
        Ok((asks, format!("{nonce}.{}", login.sealed)))
    }

    /// When the user of `s` touched the passkey that [`Self::touch_start`] asked for: now.
    pub fn touch_finish(
        &self,
        s: &Session,
        started: &str,
        cred: &PublicKeyCredential,
    ) -> Result<Time, AuthError> {
        let (nonce, sealed) = started
            .split_once('.')
            .ok_or_else(|| bad("this is no started touch"))?;
        let login = Login {
            id: touch_id(s, nonce),
            sealed: sealed.to_owned(),
        };
        let (user, _) = self.proved(&login, cred)?;
        if user != s.user {
            return Err(bad("this passkey is another user's"));
        }
        Ok(self.clock.now())
    }

    /// A challenge over the passkeys of the allowed users that `of` takes, sealed under `id`.
    fn challenge(
        &self,
        id: String,
        of: impl Fn(&str) -> bool,
    ) -> Result<(RequestChallengeResponse, Login), AuthError> {
        self.ready()?;
        self.sweep();
        let set = self.set();
        let keys: Vec<Passkey> = {
            let st = self.files()?.store()?;
            st.users
                .iter()
                .filter(|u| of(&u.user) && set.member(&u.user).is_some())
                .flat_map(|u| u.passkeys.iter().map(|p| p.passkey.clone()))
                .collect()
        };
        if keys.is_empty() {
            return Err(bad(
                "no passkey is registered yet: sign in with GitHub or Apple first",
            ));
        }
        let (rcr, st) = self
            .webauthn()?
            .start_passkey_authentication(&keys)
            .map_err(|e| bad(format!("starting the sign-in: {e}")))?;
        let mut text = serde_json::to_vec(&(self.end(), st))
            .map_err(|e| bad(format!("starting the sign-in: {e}")))?;
        let nonce = Nonce::assume_unique_for_key([0; NONCE_LEN]);
        self.seal(&id)
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut text)
            .map_err(|_| bad("starting the sign-in: it was not sealed"))?;
        let sealed = b64(&text);
        Ok((rcr, Login { id, sealed }))
    }

    /// The sign-in that began with `sealed`, by whichever login cookie of the browser opens
    /// it, while it is pending.
    pub fn started_login(&self, cookie_header: Option<&str>, sealed: String) -> Option<Login> {
        let id = String::new();
        let mut login = Login { id, sealed };
        for id in self.cookies(cookie_header, LOGIN_COOKIE) {
            login.id = id;
            if self.unseal(&login).is_some() {
                return Some(login);
            }
        }
        None
    }

    pub fn login_finish(
        &self,
        login: &Login,
        cred: &PublicKeyCredential,
    ) -> Result<Session, AuthError> {
        let (user, passkey) = self.proved(login, cred)?;
        self.new_session(user, PASSKEY.into(), passkey)
    }

    /// Whose passkey answered the challenge `login`, once, and its short name.
    fn proved(
        &self,
        login: &Login,
        cred: &PublicKeyCredential,
    ) -> Result<(String, String), AuthError> {
        let expired = || bad("this passkey was asked for too long ago, or twice; try again");
        let (st, end) = self.unseal(login).ok_or_else(expired)?;
        let res = self
            .webauthn()?
            .finish_passkey_authentication(cred, &st)
            .map_err(|e| bad(format!("the passkey was not accepted: {e}")))?;
        let mut used = self.used_logins.lock().expect("used");
        if used.insert(login.id.clone(), end).is_some() {
            return Err(expired());
        }
        drop(used);
        let user = self.files()?.change(|store| {
            // As the file has it now: one that was removed since the start is unknown.
            let is = |p: &StoredPasskey| p.passkey.cred_id() == res.cred_id();
            let mut each = (store.users.iter_mut())
                .flat_map(|u| u.passkeys.iter_mut().map(|p| (u.user.as_str(), p)));
            let (user, own) = (each.find(|(_, p)| is(p))).ok_or_else(|| bad("unknown passkey"))?;
            if self.member(user).is_none() {
                return Err(AuthError::NotAllowed(user.to_owned()));
            }
            own.passkey.update_credential(&res);
            own.last_used = Some(utc_stamp(self.clock.now()));
            Ok(user.to_owned())
        })?;
        Ok((user, passkey_id(res.cred_id())))
    }
}

/// Under what a started touch is sealed. No page can make it for another session.
fn touch_id(s: &Session, nonce: &str) -> String {
    format!("touch.{}.{nonce}", s.id)
}

fn random_bytes16() -> [u8; 16] {
    let h = random_hex();
    let mut b = [0u8; 16];
    b.copy_from_slice(&hex::decode(&h[..32]).expect("hex"));
    b
}

#[derive(Deserialize)]
struct TokenReply {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

impl TokenReply {
    fn failure(&self) -> String {
        format!(
            "{}{}",
            self.error.as_deref().unwrap_or("no token"),
            self.error_description
                .as_deref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        )
    }
}

async fn token_reply(
    resp: reqwest::Result<reqwest::Response>,
    who: &str,
) -> Result<TokenReply, AuthError> {
    let r = resp.map_err(|e| AuthError::Provider(format!("{who}: {}", e.without_url())))?;
    let status = r.status();
    let text = r
        .text()
        .await
        .map_err(|e| AuthError::Provider(format!("{who}: {}", e.without_url())))?;
    serde_json::from_str(&text)
        .map_err(|_| AuthError::Provider(format!("{who}: unexpected answer (HTTP {status})")))
}

/// Exchange a GitHub code for the signed-in login.
async fn github_login(
    http: &reqwest::Client,
    g: &GithubOAuth,
    secret: &str,
    code: &str,
    redirect: &str,
    within: std::time::Duration,
) -> Result<(String, String), AuthError> {
    let t = token_reply(
        http.post(&g.token_url)
            .timeout(within)
            .header("Accept", "application/json")
            .form(&[
                ("client_id", g.client_id.as_str()),
                ("client_secret", secret),
                ("code", code),
                ("redirect_uri", redirect),
            ])
            .send()
            .await,
        "GitHub",
    )
    .await?;
    let token = t
        .access_token
        .clone()
        .ok_or_else(|| AuthError::Provider(format!("GitHub: {}", t.failure())))?;
    #[derive(Deserialize)]
    struct User {
        login: String,
    }
    let u: User = http
        .get(format!("{}/user", g.api_url.trim_end_matches('/')))
        .timeout(within)
        .header("Accept", "application/vnd.github+json")
        .bearer_auth(&token)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| AuthError::Provider(format!("GitHub user: {}", e.without_url())))?
        .json()
        .await
        .map_err(|e| AuthError::Provider(format!("GitHub user: {}", e.without_url())))?;
    if u.login.is_empty() {
        return Err(AuthError::Provider("GitHub: no login".into()));
    }
    Ok((u.login, token))
}

/// The GitHub account's verified emails (`GET /user/emails`, scope `user:email`).
async fn github_emails(
    http: &reqwest::Client,
    g: &GithubOAuth,
    token: &str,
    within: std::time::Duration,
) -> Result<Vec<String>, AuthError> {
    #[derive(Deserialize)]
    struct Email {
        email: String,
        #[serde(default)]
        verified: bool,
    }
    let v: Vec<Email> = http
        .get(format!("{}/user/emails", g.api_url.trim_end_matches('/')))
        .timeout(within)
        .header("Accept", "application/vnd.github+json")
        .bearer_auth(token)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| AuthError::Provider(format!("GitHub emails: {}", e.without_url())))?
        .json()
        .await
        .map_err(|e| AuthError::Provider(format!("GitHub emails: {}", e.without_url())))?;
    Ok(v.into_iter()
        .filter(|e| e.verified)
        .map(|e| e.email)
        .collect())
}

/// The client secret Apple's token endpoint takes: an ES256 JWT signed with the
/// Services ID's key, valid for `valid` seconds from `now`.
pub fn apple_client_secret(
    a: &AppleOAuth,
    key_pem: &str,
    now: i64,
    valid: u32,
) -> Result<String, AuthError> {
    use p256::ecdsa::signature::Signer as _;
    use p256::pkcs8::DecodePrivateKey as _;
    let key = p256::ecdsa::SigningKey::from_pkcs8_pem(key_pem)
        .map_err(|e| AuthError::Setup(format!("{}: not a P-256 PKCS#8 key: {e}", a.key_file)))?;
    let header = serde_json::json!({ "alg": "ES256", "kid": a.key_id });
    let claims = serde_json::json!({
        "iss": a.team_id,
        "iat": now,
        "exp": now + i64::from(valid),
        "aud": a.issuer,
        "sub": a.client_id,
    });
    let signing_input = format!(
        "{}.{}",
        b64(header.to_string().as_bytes()),
        b64(claims.to_string().as_bytes())
    );
    let sig: p256::ecdsa::Signature = key.sign(signing_input.as_bytes());
    Ok(format!("{signing_input}.{}", b64(&sig.to_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signin::{below_open, passkeys, remove_passkey, settings::Person};
    use hgl_ai_kit::ScriptedClock;
    use std::path::Path;
    use webauthn_authenticator_rs::{WebauthnAuthenticator as _, softpasskey::SoftPasskey};

    fn settings(dir: &Path) -> Settings {
        Settings {
            url: Some("https://console.example.com".into()),
            sign_in: SignIn {
                dir: Some(dir.join("own")),
                users: vec![Person {
                    email: "owner@example.com".into(),
                    handle: Some("This Dude".into()),
                    github: None,
                    apple: None,
                    google: None,
                }],
                ..SignIn::default()
            },
            ..Settings::default()
        }
    }

    fn console(dir: &Path) -> (ScriptedClock, Auth) {
        with(settings(dir))
    }

    fn with(settings: Settings) -> (ScriptedClock, Auth) {
        let clock = ScriptedClock::at_epoch();
        let live = Arc::new(Live::fixed(settings));
        (clock.clone(), Auth::new(live, Arc::new(clock)).unwrap())
    }

    fn header(a: &Auth, s: &Session) -> String {
        let signed = a.sign(SESSION_COOKIE, &s.id).unwrap();
        format!("{SESSION_COOKIE}={signed}")
    }

    /// The session of a request with the cookie and the page key of `s`.
    fn session(a: &Auth, s: &Session) -> Option<Session> {
        a.session(Some(&header(a, s)), a.page_key(s).ok().as_deref())
    }

    const OWNER: &str = "owner@example.com";

    fn origin() -> Url {
        Url::parse("https://console.example.com").unwrap()
    }

    /// A passkey for the ticket, in a device of its own.
    fn enrol(a: &Auth, ticket: &str) -> (SoftPasskey, Session) {
        let mut device = SoftPasskey::new(true);
        let made = device.do_registration(origin(), a.register_start(ticket).unwrap());
        let s = a.register_finish(ticket, &made.unwrap()).unwrap();
        (device, s)
    }

    /// The owner on a new device, let in by GitHub.
    fn device(a: &Auth) -> (SoftPasskey, Session) {
        enrol(a, &a.enrol_ticket(OWNER.into(), &github()))
    }

    fn sign_in(a: &Auth, device: &mut SoftPasskey) -> Result<Session, AuthError> {
        let (ask, login) = a.login_start()?;
        a.login_finish(&login, &device.do_authentication(origin(), ask).unwrap())
    }

    fn github() -> Identity {
        Identity::Github("hhenson".into())
    }

    #[test]
    fn signed_cookies() {
        let d = tempfile::tempdir().unwrap();
        let (_, a) = console(d.path());
        let v = a.sign(SESSION_COOKIE, "abc").unwrap();
        assert_eq!(a.verify(SESSION_COOKIE, &v).as_deref(), Some("abc"));
        assert_eq!(a.verify(LOGIN_COOKIE, &v), None, "bound to its name");
        assert_eq!(a.verify(SESSION_COOKIE, &v.replace("abc", "abd")), None);
        let set = a
            .set_cookie(SESSION_COOKIE, "abc", Duration::seconds(60))
            .unwrap();
        assert!(
            set.contains("HttpOnly; Secure; SameSite=Strict; Max-Age=60"),
            "{set}"
        );
        let header = format!("x=1; {SESSION_COOKIE}={v}");
        assert_eq!(
            a.cookies(Some(&header), SESSION_COOKIE).collect::<Vec<_>>(),
            ["abc"]
        );
        assert!(
            a.pending_cookie(FLOW_COOKIE, "f")
                .unwrap()
                .contains("Path=/auth; HttpOnly; Secure; SameSite=None; Max-Age=600")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &str| {
                let m = std::fs::metadata(d.path().join(p)).unwrap();
                m.permissions().mode() & 0o777
            };
            assert_eq!((mode("own"), mode("own/cookie.key")), (0o700, 0o600));
        }
        // The key survives a restart: an old cookie still verifies.
        let (_, b) = console(d.path());
        assert_eq!(b.verify(SESSION_COOKIE, &v).as_deref(), Some("abc"));
    }

    #[test]
    fn sessions_follow_the_allow_list() {
        let d = tempfile::tempdir().unwrap();
        let (clock, a) = console(d.path());
        let (mut own, s) = device(&a);
        assert!(session(&a, &s).is_some());
        a.sign_out(&s).unwrap();
        assert!(session(&a, &s).is_none());

        // It ends after `session_days`.
        let s = sign_in(&a, &mut own).unwrap();
        clock.advance(Duration::days(30) - Duration::seconds(1));
        assert!(session(&a, &s).is_some());
        clock.advance(Duration::seconds(1));
        assert!(session(&a, &s).is_none(), "expired");

        let mut other = settings(d.path());
        other.sign_in.users[0].email = "other@example.com".into();
        let (_, b) = with(other);
        let s = b
            .new_session(OWNER.into(), PASSKEY.into(), s.passkey)
            .unwrap();
        assert!(session(&b, &s).is_none(), "removed from users");
    }

    #[test]
    fn a_restart_takes_back_the_sessions_that_still_hold() {
        let d = tempfile::tempdir().unwrap();
        let (_, a) = console(d.path());
        let (_, live) = device(&a);
        let (_, out) = device(&a);
        // The service ends before the hub hears of it.
        a.sign_out(&out).unwrap();
        let mut old = live.clone();
        old.expires_at = 0;
        let mut gone = live.clone();
        gone.user = "gone@example.com".into();
        // The hub is given neither the id, which the cookie holds, nor the page key.
        let doc = serde_json::to_value(&live).unwrap();
        assert!(!doc.to_string().contains(&live.id), "{doc}");
        let page_key = a.page_key(&live).unwrap();
        assert!(!doc.to_string().contains(&page_key), "{doc}");

        let (_, b) = console(d.path());
        assert!(session(&b, &live).is_none());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let key = session_key(&live.id);
        let stored = vec![
            (key.clone(), serde_json::from_value(doc).unwrap()),
            ("old".into(), old),
            ("gone".into(), gone),
            (session_key(&out.id), out.clone()),
        ];
        b.attach(stored, tx);
        assert_eq!(b.page_key(&live).unwrap(), page_key, "it goes on too");
        assert_eq!(session(&b, &live), Some(live));
        assert_eq!(session(&b, &out), None, "signed out");
        let mut sent = Vec::new();
        while let Ok(p) = rx.try_recv() {
            sent.push(match p {
                Persist::Put(k, _) => format!("put {k}"),
                Persist::Del(k) => format!("del {k}"),
            });
        }
        assert_eq!(
            sent,
            [
                "del old".into(),
                "del gone".into(),
                format!("del {}", session_key(&out.id)),
                format!("put {key}")
            ]
        );
    }

    #[tokio::test]
    async fn a_revoked_session_is_out_without_a_restart() {
        use crate::signin::sessions;
        use hgl_ai_kit::{Hub as _, hub::memory::MemoryHub};
        let d = tempfile::tempdir().unwrap();
        let (_, a) = console(d.path());
        let (mut own, lost) = device(&a);
        let kept = sign_in(&a, &mut own).unwrap();
        let ticket = a.enrol_known(&kept).unwrap();
        let hub = MemoryHub::scripted().0.connect("console");
        for s in [&lost, &kept] {
            let doc = serde_json::to_value(s).unwrap();
            hub.doc_create(&session_key(&s.id), doc).await.unwrap();
        }
        let live = Live::fixed(settings(d.path()));
        let revoke = async |s: &Session| {
            let ask = sessions::parse(&["revoke", &s.name()]).unwrap();
            ask.run(&hub, &live).await.unwrap()
        };
        let done = revoke(&lost).await;
        assert_eq!(done.value["signed_out"], true);
        assert!(!done.value.to_string().contains(&lost.id));
        assert_eq!(hub.doc_get(&session_key(&lost.id)).await.unwrap(), None);
        assert_eq!(session(&a, &lost), None);
        assert!(session(&a, &kept).is_some());

        // A sign-out by the service keeps the command's.
        let other = sign_in(&a, &mut own).unwrap();
        a.sign_out(&other).unwrap();
        let (_, b) = console(d.path());
        let files = b.files().unwrap();
        for s in [&lost, &other] {
            assert!(files.is_signed_out(&session_key(&s.id), s).unwrap());
        }
        // What the session had asked for ends with it.
        assert!(a.enrolling(&ticket).is_some());
        revoke(&kept).await;
        assert_eq!(a.enrolling(&ticket), None);
    }

    #[tokio::test]
    async fn bulk_revoke_rejects_pending_unpersisted_sessions_and_blocks_late_puts() {
        use crate::signin::{keep, sessions};
        use hgl_ai_kit::{Hub as _, hub::memory::MemoryHub};

        let d = tempfile::tempdir().unwrap();
        let other_email = "other@example.com";
        let mut cfg = settings(d.path());
        cfg.sign_in.users.push(Person {
            email: other_email.into(),
            handle: Some("Other".into()),
            github: None,
            apple: None,
            google: None,
        });
        let (clock, a) = with(cfg.clone());
        let memory = MemoryHub::new(Arc::new(clock.clone()));
        let hub = memory.connect("console");
        let live = Live::fixed(cfg.clone());

        // Both sign-ins exist in memory with pending Persist::Put writes not yet on the hub.
        let (mut owner_dev, owner_pending) = device(&a);
        let other_ticket = a.enrol_ticket(other_email.into(), &github());
        let (_, other_pending) = enrol(&a, &other_ticket);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        a.attach(Vec::new(), tx);
        assert!(hub.doc_keys(SESSIONS).await.unwrap().is_empty());
        assert!(session(&a, &owner_pending).is_some());
        assert!(session(&a, &other_pending).is_some());

        let owner_key = session_key(&owner_pending.id);
        let other_key = session_key(&other_pending.id);
        let mut owner_put = None;
        let mut other_put = None;
        while let Ok(p) = rx.try_recv() {
            match &p {
                Persist::Put(k, _) if k == &owner_key => owner_put = Some(p),
                Persist::Put(k, _) if k == &other_key => other_put = Some(p),
                _ => {}
            }
        }
        let owner_put = owner_put.expect("owner put");
        let other_put = other_put.expect("other put");

        // Hold Owner's in-flight put at `create:<key>` (after `holds` and empty `get`), run
        // `--user` revocation to completion, then release the gate. `keep::write` must
        // reconcile by deleting the newly created document immediately.
        let create_gate = memory.gate(&format!("create:{owner_key}"));
        let revoke_owner = async {
            create_gate.reached().await;
            let ask = sessions::parse(&["revoke", "--user", OWNER]).unwrap();
            let done = ask.run(&hub, &live).await.unwrap();
            create_gate.open();
            done
        };
        let (wrote, done) = tokio::join!(keep::write(&a, &hub, owner_put), revoke_owner);
        wrote.unwrap();
        assert_eq!(done.value["revoked"], 0);
        assert_eq!(done.value["signed_out"], true);
        assert!(done.text.contains("revoked 0 stored sessions\n"));
        assert!(done.text.contains("sign-out cutoff recorded in dir"));
        assert_eq!(session(&a, &owner_pending), None);
        assert_eq!(hub.doc_get(&owner_key).await.unwrap(), None);
        let list = sessions::parse(&[]).unwrap();
        let listed = list.run(&hub, &live).await.unwrap();
        assert!(listed.value.as_array().unwrap().is_empty());

        // Other's queued put is unaffected and still reaches the hub.
        assert!(session(&a, &other_pending).is_some());
        keep::write(&a, &hub, other_put).await.unwrap();
        assert!(hub.doc_get(&other_key).await.unwrap().is_some());

        // A fresh passkey login in the SAME UTC second (no clock advance) is immediately
        // accepted and survives a console restart.
        let fresh = sign_in(&a, &mut owner_dev).unwrap();
        assert_eq!(fresh.began_at, owner_pending.began_at);
        assert!(session(&a, &fresh).is_some());
        let (_, restarted) = with(cfg);
        let fresh_key = session_key(&fresh.id);
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        restarted.attach(vec![(fresh_key.clone(), fresh.clone())], tx2);
        assert!(session(&restarted, &fresh).is_some());

        // `--all` in the SAME UTC second revokes both the hub-stored session and Owner's
        // pending put, and a subsequent login in the same second still works.
        let all = sessions::parse(&["revoke", "--all"]).unwrap();
        let done = all.run(&hub, &live).await.unwrap();
        assert_eq!(done.value["revoked"], 1);
        assert_eq!(done.value["signed_out"], true);
        assert!(done.text.contains("revoked 1 stored session\n"));
        assert_eq!(session(&a, &fresh), None);
        assert_eq!(session(&a, &other_pending), None);
        while let Ok(p) = rx.try_recv() {
            keep::write(&a, &hub, p).await.unwrap();
        }
        assert_eq!(hub.doc_get(&fresh_key).await.unwrap(), None);
        assert_eq!(hub.doc_get(&other_key).await.unwrap(), None);

        let after_all = sign_in(&a, &mut owner_dev).unwrap();
        assert_eq!(after_all.began_at, owner_pending.began_at);
        assert!(session(&a, &after_all).is_some());
    }

    #[tokio::test]
    async fn post_write_compensation_preserves_a_changed_owner_after_conflict() {
        use crate::signin::{keep, sessions};
        use hgl_ai_kit::{Hub as _, hub::memory::MemoryHub};

        let d = tempfile::tempdir().unwrap();
        let alice = "alice@example.com";
        let bob = "bob@example.com";
        let mut cfg = settings(d.path());
        cfg.sign_in.users = vec![
            Person {
                email: alice.into(),
                handle: Some("Alice".into()),
                github: None,
                apple: None,
                google: None,
            },
            Person {
                email: bob.into(),
                handle: Some("Bob".into()),
                github: None,
                apple: None,
                google: None,
            },
        ];
        let (clock, a) = with(cfg.clone());
        let memory = MemoryHub::new(Arc::new(clock.clone()));
        let hub = memory.connect("console");
        let peer = memory.connect("console");
        let live = Live::fixed(cfg);

        let bob_ticket = a.enrol_ticket(bob.into(), &github());
        let (_, bob_session) = enrol(&a, &bob_ticket);
        let key = session_key(&bob_session.id);

        // Seed an earlier version of the document so `keep::write` takes `doc_update` and hits
        // `wrote:<key>` after committing Bob's revision.
        let mut seed = bob_session.clone();
        seed.via = "passkey".into();
        let seed_val = serde_json::to_value(&seed).unwrap();
        hub.doc_create(&key, seed_val).await.unwrap();

        let mut alice_doc = bob_session.clone();
        alice_doc.user = alice.into();
        let alice_val = serde_json::to_value(&alice_doc).unwrap();

        let wrote_gate = memory.gate(&format!("wrote:{key}"));
        let race = async {
            wrote_gate.reached().await;
            let current = peer.doc_get(&key).await.unwrap().unwrap();
            peer.doc_update(&key, alice_val, current.revision)
                .await
                .unwrap();
            let ask = sessions::parse(&["revoke", "--user", bob]).unwrap();
            let done = ask.run(&hub, &live).await.unwrap();
            wrote_gate.open();
            done
        };
        let put = Persist::Put(key.clone(), bob_session.clone());
        let (wrote, done) = tokio::join!(keep::write(&a, &hub, put), race);
        wrote.unwrap();
        assert_eq!(done.value["revoked"], 0);
        assert_eq!(session(&a, &bob_session), None);
        let kept = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(kept.value["user"], alice);
    }

    #[test]
    fn sign_outs_that_cannot_be_read_let_nobody_in_and_are_named() {
        let d = tempfile::tempdir().unwrap();
        let (_, a) = console(d.path());
        let (mut own, s) = device(&a);
        let other = sign_in(&a, &mut own).unwrap();
        a.sign_out(&other).unwrap();
        let file = d.path().join("own/signed-out.json");
        let refused = || {
            assert_eq!(session(&a, &s), None);
            let check = a.check();
            assert!(check.detail.contains("signed-out.json"), "{check:?}");
            // No way in gives a session that would open nothing.
            let ticket = a.enrol_ticket(OWNER.into(), &github());
            for e in [
                a.oauth_start(Provider::Github).err(),
                a.login_start().err(),
                a.register_start(&ticket).err(),
            ] {
                let e = e.expect("refused").to_string();
                assert!(e.contains("signed-out.json"), "{e}");
            }
        };
        let text = std::fs::read(&file).unwrap();
        for broken in ["", "{"] {
            std::fs::write(&file, broken).unwrap();
            refused();
        }
        std::fs::write(&file, &text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let chmod = |mode| {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&file, mode).unwrap();
            };
            chmod(0o644);
            refused();
            chmod(0o600);
        }
        // That alone ends no session, and brings none back.
        assert!(a.ready().is_ok());
        assert!(session(&a, &s).is_some());
        assert_eq!(session(&a, &other), None);
        assert!(sign_in(&a, &mut own).is_ok());
    }

    #[test]
    fn an_expired_enrolment_registers_nothing() {
        let d = tempfile::tempdir().unwrap();
        let (clock, a) = console(d.path());
        let t = a.enrol_ticket("owner@example.com".into(), &github());
        clock.advance(Duration::minutes(10));
        let cred: RegisterPublicKeyCredential = serde_json::from_value(serde_json::json!({
            "id": "AA", "rawId": "AA", "type": "public-key", "extensions": {},
            "response": { "attestationObject": "AA", "clientDataJSON": "AA" }
        }))
        .unwrap();
        let e = a.register_finish(&t, &cred).unwrap_err().to_string();
        assert!(e.contains("expired"), "{e}");
        assert!(a.enrolments.lock().unwrap().get(&t).is_none(), "spent");

        // A failed ceremony keeps a live ticket for another try.
        let t = a.enrol_ticket("owner@example.com".into(), &github());
        a.register_start(&t).unwrap();
        assert!(a.register_finish(&t, &cred).is_err());
        assert!(a.enrolments.lock().unwrap().get(&t).is_some(), "kept");
    }

    #[test]
    fn only_a_fresh_sign_in_by_a_passkey_adds_another() {
        let d = tempfile::tempdir().unwrap();
        let (clock, a) = console(d.path());
        let (mut own, s) = device(&a);
        assert!(a.enrol_known(&s).is_err(), "not by a passkey");
        let s = sign_in(&a, &mut own).unwrap();
        // Asked for late, it ends when the sign-in is no longer fresh all the same.
        clock.advance(Duration::minutes(9));
        let t = a.enrol_known(&s).unwrap();
        assert_eq!(a.enrolling(&t), Some(OWNER.into()));
        clock.advance(Duration::minutes(1));
        assert_eq!(a.enrolling(&t), None);
        assert!(a.enrol_known(&s).is_err(), "no longer fresh");

        // The ticket ends with the session that asked for it.
        let s = sign_in(&a, &mut own).unwrap();
        let t = a.enrol_known(&s).unwrap();
        a.register_start(&t).unwrap();
        a.sign_out(&s).unwrap();
        assert_eq!(a.enrolling(&t), None);
        assert!(a.register_start(&t).is_err());
    }

    #[test]
    fn one_start_registers_one_passkey() {
        let d = tempfile::tempdir().unwrap();
        let (_, a) = console(d.path());
        let t = a.enrol_ticket(OWNER.into(), &github());
        let ask = a.register_start(&t).unwrap();
        let made = |ask| SoftPasskey::new(true).do_registration(origin(), ask);
        let (one, two) = (made(ask.clone()).unwrap(), made(ask).unwrap());
        // As the first answer has it while it is checked.
        let reg = a.enrolments.lock().unwrap().get_mut(&t).unwrap().reg.take();
        assert!(a.register_finish(&t, &two).is_err());
        a.enrolments.lock().unwrap().get_mut(&t).unwrap().reg = reg;
        a.register_finish(&t, &one).unwrap();
        assert!(a.register_finish(&t, &two).is_err());
        assert_eq!(passkeys(&d.path().join("own")).unwrap().len(), 1);
    }

    #[test]
    fn a_lost_device_is_out_without_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let own = d.path().join("own");
        let (_, a) = console(d.path());
        let (mut lost, by_github) = device(&a);
        let (mut kept, here) = device(&a);
        let again = sign_in(&a, &mut lost).unwrap();
        let ticket = a.enrol_known(&again).unwrap();
        // It has begun one more sign-in when its passkey is removed, beside the service.
        let (ask, login) = a.login_start().unwrap();
        let answer = lost.do_authentication(origin(), ask).unwrap();
        let ids = |of: &[crate::signin::Known]| of.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(&passkeys(&own).unwrap()),
            [again.passkey.clone(), here.passkey.clone()]
        );
        assert_eq!(remove_passkey(&own, &again.passkey).unwrap().user, OWNER);
        assert!(remove_passkey(&own, &again.passkey).is_err(), "gone");

        assert!(a.login_finish(&login, &answer).is_err());
        for s in [&by_github, &again] {
            assert_eq!(session(&a, s), None);
        }
        assert_eq!(a.enrolling(&ticket), None);
        assert!(session(&a, &here).is_some());
        // The next write of the service does not bring it back.
        sign_in(&a, &mut kept).unwrap();
        assert_eq!(
            ids(&passkeys(&own).unwrap()),
            std::slice::from_ref(&here.passkey)
        );

        // A file that cannot be read lets nobody in, and ends no session.
        let file = own.join("passkeys.json");
        let text = std::fs::read(&file).unwrap();
        std::fs::write(&file, "{").unwrap();
        assert_eq!(session(&a, &here), None);
        assert!(
            a.check().detail.contains("passkeys.json"),
            "{:?}",
            a.check()
        );
        assert!(sign_in(&a, &mut kept).is_err());
        std::fs::write(&file, text).unwrap();
        assert!(session(&a, &here).is_some());
    }

    #[test]
    fn the_last_passkey_stays_while_no_provider_lets_its_user_in() {
        let d = tempfile::tempdir().unwrap();
        let (_, a) = console(d.path());
        let (_, first) = device(&a);
        let refused = a.remove_own(&first, &first.passkey).unwrap_err();
        assert!(refused.to_string().contains("only passkey"), "{refused}");
        assert!(session(&a, &first).is_some());

        // Once there is another, the one in use can go, and the session with it.
        let (_, second) = device(&a);
        a.remove_own(&first, &first.passkey).unwrap();
        assert_eq!(session(&a, &first), None);
        assert!(session(&a, &second).is_some());
    }

    #[test]
    fn no_number_of_started_sign_ins_ends_another() {
        let d = tempfile::tempdir().unwrap();
        let mut few = settings(d.path());
        few.sign_in.figures.pending_most = 2;
        few.sign_in.github = Some(GithubOAuth {
            client_id: "id".into(),
            secret_file: "none".into(),
            authorize_url: "https://github.example/authorize".into(),
            token_url: "https://github.example/token".into(),
            api_url: "https://github.example".into(),
        });
        let (clock, a) = with(few);
        let (mut own, _) = device(&a);
        let flow = || {
            let (url, binding) = a.oauth_start(Provider::Github).unwrap();
            let url = Url::parse(&url).unwrap();
            let state = url.query_pairs().find(|(k, _)| k == "state").unwrap().1;
            (state.into_owned(), binding)
        };
        let cookie = |binding: &str| {
            let signed = a.sign(FLOW_COOKIE, binding).unwrap();
            format!("{FLOW_COOKIE}={signed}")
        };
        let take = |(state, binding): &(String, String)| {
            let taken = a.take_flow(Provider::Github, state, Some(&cookie(binding)));
            taken.map(drop).map_err(|e| e.to_string())
        };
        let (first, late) = (flow(), flow());
        let (ask, login) = a.login_start().unwrap();
        let (_, late_login) = a.login_start().unwrap();
        let answer = own.do_authentication(origin(), ask).unwrap();
        for _ in 0..5 {
            clock.advance(Duration::seconds(1));
            a.login_start().unwrap();
            // Those that come back do not end it either.
            take(&flow()).unwrap();
        }
        take(&first).unwrap();
        a.login_finish(&login, &answer).unwrap();

        // Each serves once, for its own browser and provider, and in time.
        assert!(take(&first).unwrap_err().contains("used"));
        assert!(a.login_finish(&login, &answer).is_err());
        assert!(take(&(late.0.clone(), first.1.clone())).is_err());
        let other = a.take_flow(Provider::Google, &late.0, Some(&cookie(&late.1)));
        assert!(other.is_err());
        assert!(a.unseal(&late_login).is_some());
        let mixed = Login {
            id: login.id.clone(),
            sealed: late_login.sealed.clone(),
        };
        assert!(a.unseal(&mixed).is_none());
        clock.advance(Duration::minutes(10));
        assert!(take(&late).unwrap_err().contains("expired"));
        assert!(a.unseal(&late_login).is_none());
    }

    #[test]
    fn a_longer_time_brings_back_no_used_sign_in() {
        let (_open, d) = below_open();
        let file = d.join("host.toml");
        let write = |minutes: u32| {
            let text = format!(
                "[console]\nport = 0\nurl = 'https://console.example.com'\n[console.sign_in]\n\
                 dir = '{}'\nusers = [{{ email = '{OWNER}' }}]\npending_minutes = {minutes}\n",
                d.join("own").display()
            );
            std::fs::write(&file, text).unwrap();
        };
        write(10);
        #[cfg(unix)]
        for (path, mode) in [(d.as_path(), 0o700), (file.as_path(), 0o600)] {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let clock = ScriptedClock::at_epoch();
        let live = Arc::new(Live::below(&d, file.clone()));
        let a = Auth::new(live, Arc::new(clock.clone())).unwrap();
        let (mut own, _) = device(&a);
        let (ask, login) = a.login_start().unwrap();
        let answer = own.do_authentication(origin(), ask).unwrap();
        a.login_finish(&login, &answer).unwrap();
        clock.advance(Duration::minutes(11));
        a.sweep();
        assert!(a.used_logins.lock().unwrap().is_empty());
        write(60);
        a.live.refresh();
        assert_eq!(a.set().figures.pending_minutes, 60);
        assert!(a.login_finish(&login, &answer).is_err());
    }

    #[test]
    fn the_oldest_enrolment_makes_room() {
        let d = tempfile::tempdir().unwrap();
        let mut few = settings(d.path());
        few.sign_in.figures.pending_most = 2;
        let (clock, a) = with(few);
        let mut started = Vec::new();
        for _ in 0..3 {
            started.push(a.enrol_ticket(OWNER.into(), &github()));
            clock.advance(Duration::seconds(1));
        }
        let good: Vec<bool> = started.iter().map(|t| a.enrolling(t).is_some()).collect();
        assert_eq!(good, [false, true, true]);
    }

    #[cfg(unix)]
    #[test]
    fn a_host_file_that_others_can_write_turns_the_sign_in_off() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_open, d) = below_open();
        let file = d.join("host.toml");
        let text = format!(
            "[console]\nport = 0\nurl = 'https://console.example.com'\n[console.sign_in]\n\
             dir = '{}'\nusers = [{{ email = '{OWNER}' }}]\n",
            d.join("own").display()
        );
        std::fs::write(&file, &text).unwrap();
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let chmod = |mode| set(&file, mode);
        set(&d, 0o755);
        chmod(0o644);
        let live = Arc::new(Live::below(&d, file.clone()));
        let a = Auth::new(live, Arc::new(ScriptedClock::at_epoch())).unwrap();
        let (_, s) = device(&a);
        // As the browser has them since the sign-in.
        let (cookie, key) = (header(&a, &s), a.page_key(&s).unwrap());
        let held = |a: &Auth| a.session(Some(&cookie), Some(&key));
        assert!(held(&a).is_some());
        chmod(0o664);
        assert_eq!(held(&a), None);
        assert!(a.oauth_start(Provider::Github).is_err());
        assert!(a.check().detail.contains("host.toml"), "{:?}", a.check());
        // That alone ends no session.
        chmod(0o644);
        assert!(held(&a).is_some());
        // What others wrote is not taken while they can, and is named.
        chmod(0o664);
        std::fs::write(&file, text.replace(OWNER, "eve@example.com")).unwrap();
        a.live.refresh();
        assert!(a.member("eve@example.com").is_none());
        assert!(a.live.check().detail.contains("sign_in is not read"));
        // Once the file is closed it is taken, so each check says to put another in its place.
        for check in [a.live.check(), a.check()] {
            let check = format!("{check:?}");
            assert!(check.contains("as a new file"), "{check}");
        }
        chmod(0o644);
        a.live.refresh();
        assert!(a.member("eve@example.com").is_some());
        assert_eq!(held(&a), None);
        std::fs::write(&file, &text).unwrap();
        a.live.refresh();
        assert!(a.member("eve@example.com").is_none() && a.member(OWNER).is_some());
        // One that is not there is not one that others can write.
        std::fs::remove_file(&file).unwrap();
        for check in [a.live.check(), a.check()] {
            let check = format!("{check:?}");
            assert!(!check.contains("as a new file"), "{check}");
        }
        assert!(a.check().detail.contains("host.toml"), "{:?}", a.check());
    }

    #[test]
    fn it_is_off_until_it_is_set_up_and_says_what_is_missing() {
        let d = tempfile::tempdir().unwrap();
        type Change = fn(&mut Settings);
        let cases: [(&str, Change); 4] = [
            ("dir", |s| s.sign_in.dir = None),
            ("HTTPS origin", |s| s.url = None),
            ("HTTPS origin", |s| {
                s.url = Some("http://console.example.com".into());
            }),
            ("no path", |s| {
                s.url = Some("https://console.example.com/v3".into());
            }),
        ];
        for (why, change) in cases {
            let mut s = settings(d.path());
            change(&mut s);
            let (_, a) = with(s);
            let e = a.oauth_start(Provider::Github).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
            assert!(a.check().detail.contains(why), "{:?}", a.check());
        }
        // Without users no file is made.
        let mut s = settings(&d.path().join("none"));
        s.sign_in.users.clear();
        let (_, a) = with(s);
        assert!(a.ready().is_err() && !d.path().join("none").exists());
        assert!(a.check().detail.starts_with("off"));

        let (_, a) = console(d.path());
        assert_eq!(a.check().detail, "0 passkeys, 0 sessions");
        // Others could add a passkey of their own there.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let own = d.path().join("own");
            std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o770)).unwrap();
            let (_, a) = console(d.path());
            assert!(a.ready().unwrap_err().to_string().contains("0700"));
        }
    }
}
