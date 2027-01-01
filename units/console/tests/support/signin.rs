//! The console on loopback (plain HTTP, as behind a TLS proxy), a cookie jar, mock OAuth
//! providers and a software passkey. No real network. v2's `crates/console/tests/common`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use base64::Engine as _;
use hgl_ai_console::{
    feed::Feed,
    settings::Live,
    signin::{Auth, PAGE_KEY_HEADER},
    web::{self, App},
};
use hgl_ai_kit::{Hub, UtcClock, hub::memory::MemoryHub};
use webauthn_authenticator_rs::WebauthnAuthenticator as _;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse, Url};

pub const ORIGIN: &str = "https://console.example.com:8444";
pub const APPLE_CLIENT: &str = "com.example.console";
pub const GOOGLE_CLIENT: &str = "0123-example.apps.googleusercontent.com";

pub fn write_secret(p: &Path, text: &str) {
    std::fs::write(p, text).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
}

fn b64(d: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(d)
}

/// Mock GitHub, Apple and Google: token, user and signing-key endpoints.
pub struct Providers {
    pub addr: SocketAddr,
    /// The Apple client secrets the token endpoint received.
    pub apple_secrets: Arc<Mutex<Vec<String>>>,
    pub apple_key: p256::ecdsa::VerifyingKey,
    /// How often each provider's keys were fetched.
    pub jwks_fetches: Arc<Mutex<BTreeMap<String, u32>>>,
    /// The address and the headers of each request that a provider got.
    pub asked: Arc<Mutex<Vec<String>>>,
}

#[derive(Clone)]
struct Mock {
    apple_secrets: Arc<Mutex<Vec<String>>>,
    /// The provider's signing key (ES256) and a key nobody published.
    signer: Arc<p256::ecdsa::SigningKey>,
    stranger: Arc<p256::ecdsa::SigningKey>,
    jwks_fetches: Arc<Mutex<BTreeMap<String, u32>>>,
}

fn ec_key() -> p256::ecdsa::SigningKey {
    loop {
        let mut b = [0u8; 32];
        use std::io::Read as _;
        std::fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut b)
            .unwrap();
        if let Ok(k) = p256::ecdsa::SigningKey::from_slice(&b) {
            return k;
        }
    }
}

/// An ES256 JWT signed with `key` under `kid`.
fn es256(key: &p256::ecdsa::SigningKey, kid: &str, claims: &serde_json::Value) -> String {
    use p256::ecdsa::signature::Signer as _;
    let head = b64(serde_json::json!({ "alg": "ES256", "kid": kid })
        .to_string()
        .as_bytes());
    let si = format!("{head}.{}", b64(claims.to_string().as_bytes()));
    let sig: p256::ecdsa::Signature = key.sign(si.as_bytes());
    format!("{si}.{}", b64(&sig.to_bytes()))
}

fn jwks_of(key: &p256::ecdsa::SigningKey) -> serde_json::Value {
    let point = key.verifying_key().to_sec1_point(false);
    let p = point.as_bytes();
    serde_json::json!({ "keys": [{
        "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": "mock-ec",
        "x": b64(&p[1..33]), "y": b64(&p[33..65]),
    }]})
}

async fn jwks(
    State(m): State<Mock>,
    axum::extract::Path(who): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    *m.jwks_fetches.lock().unwrap().entry(who).or_default() += 1;
    (
        [("cache-control", "public, max-age=300")],
        axum::Json(jwks_of(&m.signer)),
    )
}

/// Google's token endpoint. The test puts what it wants in the code:
/// `good:<email>:<nonce>:<code_challenge>[:badsig|aud|unverified]`.
async fn google_token(
    State(m): State<Mock>,
    Form(f): Form<BTreeMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    use sha2::Digest as _;
    let g = |k: &str| f.get(k).cloned().unwrap_or_default();
    let code = g("code");
    let parts: Vec<&str> = code.split(':').collect();
    let pkce_ok =
        parts.len() >= 4 && b64(&sha2::Sha256::digest(g("code_verifier").as_bytes())) == parts[3];
    if parts[0] != "good"
        || !pkce_ok
        || g("client_secret") != "google-secret"
        || g("client_id") != GOOGLE_CLIENT
        || g("grant_type") != "authorization_code"
        || g("redirect_uri") != "https://console.example.com:8444/auth/google/callback"
    {
        return axum::Json(serde_json::json!({ "error": "invalid_grant" }));
    }
    let flag = parts.get(4).copied().unwrap_or("");
    let claims = serde_json::json!({
        "iss": "https://accounts.google.com",
        "aud": if flag == "aud" { "someone-else.apps.googleusercontent.com" } else { GOOGLE_CLIENT },
        "sub": "1234567890",
        "iat": chrono::Utc::now().timestamp(),
        "exp": chrono::Utc::now().timestamp() + 600,
        "nonce": parts[2],
        "email": parts[1],
        "email_verified": flag != "unverified",
    });
    let key = if flag == "badsig" {
        &m.stranger
    } else {
        &m.signer
    };
    axum::Json(
        serde_json::json!({ "id_token": es256(key, "mock-ec", &claims), "access_token": "a" }),
    )
}

async fn gh_token(Form(f): Form<BTreeMap<String, String>>) -> axum::Json<serde_json::Value> {
    let ok = f.get("client_secret").map(String::as_str) == Some("gh-secret")
        && f.get("client_id").map(String::as_str) == Some("Iv1.example")
        && f.get("redirect_uri").map(String::as_str)
            == Some("https://console.example.com:8444/auth/github/callback");
    let code = f.get("code").cloned().unwrap_or_default();
    axum::Json(if ok && code.starts_with("good-") {
        serde_json::json!({ "access_token": format!("tok-{}", &code[5..]) })
    } else {
        serde_json::json!({ "error": "bad_verification_code" })
    })
}

/// The verified emails of the mock accounts.
async fn gh_emails(h: HeaderMap) -> Result<axum::Json<serde_json::Value>, axum::http::StatusCode> {
    let auth = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let login = auth
        .strip_prefix("Bearer tok-")
        .ok_or(axum::http::StatusCode::UNAUTHORIZED)?;
    let e = |email: &str, verified: bool| serde_json::json!({ "email": email, "verified": verified, "primary": false });
    Ok(axum::Json(serde_json::Value::Array(match login {
        "second" => vec![e("Second@example.com", true), e("other@example.com", true)],
        "both" => vec![e("c@example.com", true), e("d@example.com", true)],
        "unverified" => vec![e("second@example.com", false)],
        _ => vec![],
    })))
}

async fn gh_user(h: HeaderMap) -> Result<axum::Json<serde_json::Value>, axum::http::StatusCode> {
    let auth = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match auth.strip_prefix("Bearer tok-") {
        Some(login) => Ok(axum::Json(serde_json::json!({ "login": login }))),
        None => Err(axum::http::StatusCode::UNAUTHORIZED),
    }
}

async fn apple_token(
    State(m): State<Mock>,
    Form(f): Form<BTreeMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    m.apple_secrets
        .lock()
        .unwrap()
        .push(f.get("client_secret").cloned().unwrap_or_default());
    // The test puts the email and nonce in the code: `good:<email>:<nonce>[:badsig]`.
    let code = f.get("code").cloned().unwrap_or_default();
    let parts: Vec<&str> = code.split(':').collect();
    if parts.len() < 3 || parts[0] != "good" {
        return axum::Json(serde_json::json!({ "error": "invalid_grant" }));
    }
    let claims = serde_json::json!({
        "iss": "https://appleid.apple.com",
        "aud": APPLE_CLIENT,
        "exp": chrono::Utc::now().timestamp() + 600,
        "nonce": parts[2],
        "email": parts[1],
        "email_verified": "true",
    });
    let key = if parts.get(3) == Some(&"badsig") {
        &m.stranger
    } else {
        &m.signer
    };
    axum::Json(
        serde_json::json!({ "id_token": es256(key, "mock-ec", &claims), "access_token": "a" }),
    )
}

impl Providers {
    pub async fn start(apple_key: p256::ecdsa::VerifyingKey) -> Providers {
        let m = Mock {
            apple_secrets: Arc::default(),
            signer: Arc::new(ec_key()),
            stranger: Arc::new(ec_key()),
            jwks_fetches: Arc::default(),
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let kept = asked.clone();
        let app = Router::new()
            .route("/login/oauth/access_token", post(gh_token))
            .route("/user", get(gh_user))
            .route("/user/emails", get(gh_emails))
            .route("/auth/token", post(apple_token))
            .route("/google/token", post(google_token))
            .route("/keys/{who}", get(jwks))
            .layer(axum::middleware::map_request(
                move |r: axum::extract::Request| {
                    let line = format!("{} {:?}", r.uri(), r.headers());
                    kept.lock().unwrap().push(line);
                    std::future::ready(r)
                },
            ))
            .with_state(m.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await });
        Providers {
            addr,
            apple_secrets: m.apple_secrets,
            apple_key,
            jwks_fetches: m.jwks_fetches,
            asked,
        }
    }
}

/// A fresh P-256 key as PKCS#8 PEM (Apple's `.p8` form), and its public half.
pub fn apple_key() -> (String, p256::ecdsa::VerifyingKey) {
    use p256::pkcs8::EncodePrivateKey as _;
    loop {
        let mut b = [0u8; 32];
        use std::io::Read as _;
        std::fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut b)
            .unwrap();
        if let Ok(k) = p256::ecdsa::SigningKey::from_slice(&b) {
            let pem = k.to_pkcs8_pem(p256::pkcs8::LineEnding::LF).unwrap();
            return (pem.to_string(), *k.verifying_key());
        }
    }
}

pub struct Harness {
    pub dir: tempfile::TempDir,
    /// The host file.
    pub file: std::path::PathBuf,
}

impl Harness {
    pub fn new(providers: &Providers, apple_pem: &str) -> Harness {
        Self::on(providers, apple_pem, "")
    }

    /// `more` is put into `[console]` of the host file.
    pub fn on(providers: &Providers, apple_pem: &str, more: &str) -> Harness {
        Self::within(tempfile::tempdir().unwrap(), providers, apple_pem, more)
    }

    /// [`Self::on`], with its files in `dir`.
    pub fn within(
        dir: tempfile::TempDir,
        providers: &Providers,
        apple_pem: &str,
        more: &str,
    ) -> Harness {
        let at = |name: &str| dir.path().join(name).display().to_string();
        write_secret(&dir.path().join("github.secret"), "gh-secret\n");
        write_secret(&dir.path().join("apple.p8"), apple_pem);
        write_secret(&dir.path().join("google.secret"), "google-secret\n");
        let base = format!("http://{}", providers.addr);
        let text = format!(
            r#"
[console]
port = 0
url = "{ORIGIN}"
{more}
[console.sign_in]
dir = "{own}"
users = [
  # GitHub by login, Apple through a private relay address, Google by email.
  {{ email = "Owner@example.com", handle = "This Dude", github = "hhenson", apple = "relay@privaterelay.example.com" }},
  # GitHub by a verified email: no login configured.
  {{ email = "second@example.com", handle = "Two" }},
  # Two users one GitHub account has verified emails for.
  {{ email = "c@example.com", handle = "Cee" }},
  {{ email = "d@example.com", handle = "Dee" }},
]

[console.sign_in.github]
client_id = "Iv1.example"
secret_file = "{github}"
authorize_url = "{base}/login/oauth/authorize"
token_url = "{base}/login/oauth/access_token"
api_url = "{base}"

[console.sign_in.apple]
client_id = "{APPLE_CLIENT}"
team_id = "TEAM123456"
key_id = "KEY1234567"
key_file = "{apple}"
issuer = "https://appleid.apple.com"
authorize_url = "{base}/auth/authorize"
token_url = "{base}/auth/token"
jwks_url = "{base}/keys/apple"

[console.sign_in.google]
client_id = "{GOOGLE_CLIENT}"
secret_file = "{google}"
issuer = "https://accounts.google.com"
authorize_url = "{base}/google/auth"
token_url = "{base}/google/token"
jwks_url = "{base}/keys/google"
"#,
            own = at("own"),
            github = at("github.secret"),
            apple = at("apple.p8"),
            google = at("google.secret"),
        );
        let file = dir.path().join("host.toml");
        // Nobody else may write there, whatever the umask is.
        write_secret(&file, &text);
        #[cfg(unix)]
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        Harness { dir, file }
    }

    /// Put another origin into the host file.
    pub fn origin(&self, origin: &str) {
        let text = std::fs::read_to_string(&self.file).unwrap();
        std::fs::write(&self.file, text.replace(ORIGIN, origin)).unwrap();
    }

    /// Serve the console on loopback; returns its base URL.
    pub async fn serve(&self) -> String {
        let top = self.dir.path().canonicalize().unwrap();
        let live = Arc::new(Live::below(&top, self.file.clone()));
        assert!(
            !live.check().detail.contains("; in force"),
            "{:?}",
            live.check()
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = l.local_addr().unwrap();
        let app = Arc::new(App {
            address,
            feed: Arc::new(Feed::default()),
            hub: Arc::new(MemoryHub::scripted().0.connect("console")) as Arc<dyn Hub>,
            auth: Arc::new(Auth::new(live.clone(), Arc::new(UtcClock)).unwrap()),
            live,
            past: Default::default(),
            turns: Default::default(),
        });
        tokio::spawn(async move { axum::serve(l, web::router(app)).await });
        format!("http://{address}")
    }
}

/// A browser: cookies by hand (the console's are `Secure`, the test talks plain HTTP), and
/// what the page's scripts keep.
#[derive(Clone)]
pub struct Browser {
    pub base: String,
    pub http: reqwest::Client,
    pub jar: BTreeMap<String, String>,
    /// The page key, which goes with each request.
    pub key: Option<String>,
    /// The ticket to register a passkey with.
    pub ticket: String,
    /// Cookies of other services of the host name, sent before the console's.
    pub others: Vec<u8>,
}

impl Browser {
    pub fn new(base: &str) -> Browser {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Browser {
            base: base.to_string(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            jar: BTreeMap::new(),
            key: None,
            ticket: String::new(),
            others: Vec::new(),
        }
    }

    /// What another port of the host name has of this browser: the cookies alone.
    pub fn cookies_alone(&self) -> Browser {
        let jar = self.jar.clone();
        Browser {
            jar,
            ..Browser::new(&self.base)
        }
    }

    /// `request` with the cookies and the page key, and the answer once it is kept.
    async fn ask(&mut self, request: reqwest::RequestBuilder) -> reqwest::Response {
        let mut cookies = self.others.clone();
        cookies.extend(self.cookie_header().bytes());
        let mut request = request.header("cookie", cookies);
        if let Some(key) = &self.key {
            request = request.header(PAGE_KEY_HEADER, key);
        }
        self.keep(request.send().await.unwrap()).await
    }

    fn cookie_header(&self) -> String {
        self.jar
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Keep the cookies, and of the body what the scripts keep: the page key, and the ticket
    /// of an answer or of a page.
    pub async fn keep(&mut self, r: reqwest::Response) -> reqwest::Response {
        for v in r.headers().get_all("set-cookie") {
            let v = v.to_str().unwrap();
            assert!(v.contains("HttpOnly; Secure;"), "{v}");
            let first = v.split(';').next().unwrap();
            let (k, val) = first.split_once('=').unwrap();
            if v.contains("Max-Age=0") {
                self.jar.remove(k);
            } else {
                self.jar.insert(k.to_string(), val.to_string());
            }
        }
        let mut again = axum::http::Response::builder().status(r.status());
        *again.headers_mut().unwrap() = r.headers().clone();
        let body = r.bytes().await.unwrap();
        let text = String::from_utf8_lossy(&body);
        let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if let Some(key) = json["page_key"].as_str() {
            self.key = Some(key.to_owned());
        }
        let in_page = (text.split_once("data-ticket=\"")).and_then(|(_, t)| t.split('"').next());
        if let Some(ticket) = json["ticket"]
            .as_str()
            .or(in_page)
            .filter(|t| !t.is_empty())
        {
            self.ticket = ticket.to_owned();
        }
        again.body(body).unwrap().into()
    }

    pub async fn get(&mut self, path: &str) -> reqwest::Response {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{path}", self.base)
        };
        self.ask(self.http.get(url)).await
    }

    /// A POST from the console's own page (its `Origin`).
    pub async fn post_json(&mut self, path: &str, body: &serde_json::Value) -> reqwest::Response {
        self.post_json_from(path, body, ORIGIN).await
    }

    pub async fn post_json_from(
        &mut self,
        path: &str,
        body: &serde_json::Value,
        origin: &str,
    ) -> reqwest::Response {
        let to = format!("{}{path}", self.base);
        self.ask(self.http.post(to).header("origin", origin).json(body))
            .await
    }

    pub async fn post_form(
        &mut self,
        path: &str,
        form: &[(&str, &str)],
        origin: Option<&str>,
    ) -> reqwest::Response {
        let mut req = self.http.post(format!("{}{path}", self.base)).form(form);
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        self.ask(req).await
    }
}

pub fn origin_url() -> Url {
    Url::parse(ORIGIN).unwrap()
}

/// The `state` that a provider was sent.
pub fn state(loc: &str) -> String {
    let loc = Url::parse(loc).unwrap();
    let state = loc.query_pairs().find(|(k, _)| k == "state");
    state.unwrap().1.to_string()
}

/// Register a passkey with the ticket that the browser was given last.
pub async fn register(b: &mut Browser, key: &mut SoftPasskey) -> reqwest::Response {
    let ticket = serde_json::json!({ "ticket": b.ticket });
    let r = b.post_json("/auth/passkey/register/start", &ticket).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let ccr: CreationChallengeResponse = r.json().await.unwrap();
    let cred = key.do_registration(origin_url(), ccr).unwrap();
    let made = serde_json::json!({ "ticket": b.ticket, "credential": cred });
    b.post_json("/auth/passkey/register/finish", &made).await
}

/// Sign in with a registered passkey.
pub async fn sign_in(b: &mut Browser, key: &mut SoftPasskey) -> reqwest::Response {
    let r = b
        .post_json("/auth/passkey/login/start", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 200);
    let (ask, started) = challenge(r).await;
    let cred = key.do_authentication(origin_url(), ask).unwrap();
    let answer = serde_json::json!({ "started": started, "credential": cred });
    b.post_json("/auth/passkey/login/finish", &answer).await
}

/// The challenge of a started sign-in, and what goes back with its answer.
pub async fn challenge(r: reqwest::Response) -> (RequestChallengeResponse, String) {
    let said: serde_json::Value = r.json().await.unwrap();
    let started = said["started"].as_str().unwrap().to_owned();
    (serde_json::from_value(said).unwrap(), started)
}

/// GitHub's round trip: start, then the provider sends the browser back with `code`.
pub async fn github(b: &mut Browser, code: &str) -> reqwest::Response {
    let r = b.get("/auth/github").await;
    assert_eq!(r.status(), 303);
    let loc = r.headers()["location"].to_str().unwrap().to_string();
    let state = Url::parse(&loc)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .to_string();
    b.get(&format!("/auth/github/callback?code={code}&state={state}"))
        .await
}

/// A signed-in browser (GitHub, then a passkey).
pub async fn signed_in(base: &str) -> (Browser, SoftPasskey) {
    let mut b = Browser::new(base);
    let mut key = SoftPasskey::new(true);
    let r = github(&mut b, "good-hhenson").await;
    assert_eq!(r.status(), 200);
    let r = register(&mut b, &mut key).await;
    assert_eq!(r.status(), 200);
    (b, key)
}
