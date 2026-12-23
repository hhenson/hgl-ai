//! Sign-in (OWN-6) end to end: mock GitHub and Apple, a software passkey, the console's
//! router on loopback. No hub and no real OAuth call. v2's `crates/console/tests/signin.rs`.

#[path = "support/signin.rs"]
mod common;

use base64::Engine as _;
use common::*;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;

async fn setup() -> (Providers, Harness, String) {
    let (pem, public) = apple_key();
    let p = Providers::start(public).await;
    let h = Harness::new(&p, &pem);
    let base = h.serve().await;
    (p, h, base)
}

#[tokio::test]
async fn github_then_passkey_then_sign_out_and_in() {
    let (_p, h, base) = setup().await;
    let mut b = Browser::new(&base);

    // Not signed in: the page is read all the same, and says how to sign in.
    assert_eq!(b.get("/").await.status(), 200);
    let r = b.get("/api/session").await;
    assert_eq!(r.status(), 401);
    let info: serde_json::Value = r.json().await.unwrap();
    assert_eq!(info["sign_in"], true);
    let page = b.get("/signin").await.text().await.unwrap();
    assert!(page.contains("Continue with GitHub") && page.contains("Sign in with Apple"));

    // GitHub vouches; the flow cookie binds the browser; then a passkey.
    let r = b.get("/auth/github").await;
    let loc = r.headers()["location"].to_str().unwrap().to_string();
    assert!(
        loc.contains("client_id=Iv1.example") && loc.contains("allow_signup=false"),
        "{loc}"
    );
    let flow = r.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(
        flow.starts_with("hgl_v3_flow=")
            && flow.contains("Path=/auth; HttpOnly; Secure; SameSite=None"),
        "{flow}"
    );
    let state = webauthn_rs::prelude::Url::parse(&loc)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .to_string();
    let r = b
        .get(&format!(
            "/auth/github/callback?code=good-hhenson&state={state}"
        ))
        .await;
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains(
        "Signed in as <strong>This Dude (owner@example.com)</strong> through github:hhenson"
    ));
    let mut key = SoftPasskey::new(true);
    let r = register(&mut b, &mut key).await;
    assert_eq!(r.status(), 200);
    let set: Vec<String> = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(
        set.iter()
            .any(|c| c.starts_with("hgl_v3_session=")
                && c.contains("HttpOnly; Secure; SameSite=Strict")),
        "{set:?}"
    );
    let page = b.get("/").await;
    assert_eq!(page.status(), 200);
    let csp = page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"));
    assert!(page.text().await.unwrap().contains("session.js"));
    let info: serde_json::Value = b.get("/api/session").await.json().await.unwrap();
    assert_eq!(info["user"], "This Dude");
    assert_eq!(info["may_enrol"], false, "it came by a provider");

    // The passkeys file is private and holds no session.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let f = h.dir.path().join("own/passkeys.json");
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Sign-out needs the session's CSRF token and the console's origin.
    let token = b.csrf().await;
    let r = b
        .post_form("/auth/signout", &[("csrf", "wrong")], Some(ORIGIN))
        .await;
    assert_eq!(r.status(), 403);
    let r = b
        .post_form(
            "/auth/signout",
            &[("csrf", &token)],
            Some("https://evil.example.com"),
        )
        .await;
    assert_eq!(r.status(), 403);
    let r = b
        .post_form("/auth/signout", &[("csrf", &token)], Some(ORIGIN))
        .await;
    assert_eq!(r.status(), 303);
    assert_eq!(b.get("/api/session").await.status(), 401, "signed out");

    // The passkey alone signs in again, in a fresh browser too.
    let mut fresh = Browser::new(&base);
    let r = sign_in(&mut fresh, &mut key).await;
    assert_eq!(r.status(), 200);
    assert_eq!(fresh.get("/api/session").await.status(), 200);

    // A passkey challenge from another site's page is refused.
    let r = Browser::new(&base)
        .http
        .post(format!("{base}/auth/passkey/login/start"))
        .header("origin", "https://evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // A passkey the console never registered is refused.
    let mut stranger = SoftPasskey::new(true);
    let mut c = Browser::new(&base);
    let r = c
        .post_json("/auth/passkey/login/start", &serde_json::json!({}))
        .await;
    let rcr: webauthn_rs::prelude::RequestChallengeResponse = r.json().await.unwrap();
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    assert!(
        stranger.do_authentication(origin_url(), rcr).is_err(),
        "it holds none of the allowed credentials"
    );
}

#[tokio::test]
async fn a_known_passkey_lets_a_new_device_in() {
    let (_p, _h, base) = setup().await;
    let (_, mut phone) = signed_in(&base).await;

    // The new device signs in with the phone's passkey and adds one of its own.
    let mut b = Browser::new(&base);
    assert_eq!(sign_in(&mut b, &mut phone).await.status(), 200);
    let info: serde_json::Value = b.get("/api/session").await.json().await.unwrap();
    assert_eq!(info["may_enrol"], true);
    let first = b.jar.clone();
    let csrf = b.csrf().await;
    let enrol = "/auth/passkey/enrol";
    for (token, origin) in [("wrong", ORIGIN), (&csrf, "https://console.example.com")] {
        let r = b.post_form(enrol, &[("csrf", token)], Some(origin)).await;
        assert_eq!(r.status(), 403);
    }
    let r = b.post_form(enrol, &[("csrf", &csrf)], Some(ORIGIN)).await;
    let to: serde_json::Value = r.json().await.unwrap();
    let page = b.get(to["redirect"].as_str().unwrap()).await;
    let page = page.text().await.unwrap();
    assert!(page.contains("This Dude (owner@example.com)</strong> through passkey"));
    let mut own = SoftPasskey::new(true);
    assert_eq!(register(&mut b, &mut own).await.status(), 200);

    // The session that asked is over, and the new passkey signs in alone.
    let mut old = Browser::new(&base);
    old.jar = first;
    assert_eq!(old.get("/api/session").await.status(), 401);
    let mut b = Browser::new(&base);
    assert_eq!(sign_in(&mut b, &mut own).await.status(), 200);

    // Nobody else gets as far as the page for it.
    let mut b = Browser::new(&base);
    assert_eq!(b.get("/auth/device").await.headers()["location"], "/signin");
    let r = b.post_form(enrol, &[("csrf", &csrf)], Some(ORIGIN)).await;
    assert_eq!(r.status(), 401);
}

/// The passkey that the page marks as the one in use.
async fn in_use(b: &mut Browser) -> String {
    let page = b.get("/auth/passkeys").await.text().await.unwrap();
    let (_, id) = page.split_once("data-in-use data-remove=\"").unwrap();
    id.split('"').next().unwrap().to_owned()
}

fn said(csrf: &str, id: &str) -> serde_json::Value {
    serde_json::json!({ "csrf": csrf, "id": id })
}

/// A synced passkey, or the phone's that signed in another device: no kept device has a
/// passkey that the lost one has not.
#[tokio::test]
async fn a_lost_device_with_the_passkey_in_use_is_taken_off_too() {
    let (_p, _h, base) = setup().await;
    let (mut kept, mut key) = signed_in(&base).await;
    let mut lost = Browser::new(&base);
    assert_eq!(sign_in(&mut lost, &mut key).await.status(), 200);
    let id = in_use(&mut kept).await;
    assert_eq!(in_use(&mut lost).await, id);

    let good = said(&kept.csrf().await, &id);
    let r = kept.post_json("/auth/passkey/remove", &good).await;
    assert_eq!(r.status(), 200);
    for b in [&mut lost, &mut kept] {
        assert_eq!(b.get("/api/session").await.status(), 401);
    }
    // The provider lets the user in again, for a new passkey; the lost device stays out.
    assert_eq!(github(&mut kept, "good-hhenson").await.status(), 200);
    let r = register(&mut kept, &mut SoftPasskey::new(true)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(kept.get("/api/session").await.status(), 200);
    assert_eq!(lost.get("/api/session").await.status(), 401);
}

#[tokio::test]
async fn a_lost_device_is_taken_off_on_the_page() {
    let (_p, _h, base) = setup().await;
    let (mut lost, mut lost_key) = signed_in(&base).await;
    let (mut b, _) = signed_in(&base).await;
    let mut other = Browser::new(&base);
    assert_eq!(github(&mut other, "good-second").await.status(), 200);
    let r = register(&mut other, &mut SoftPasskey::new(true)).await;
    assert_eq!(r.status(), 200);

    // The own two, of which one is marked as in use.
    let page = b.get("/auth/passkeys").await.text().await.unwrap();
    assert_eq!(page.matches("<li>").count(), 2, "{page}");
    assert_eq!(page.matches("data-remove").count(), 2);
    assert_eq!(page.matches("data-in-use").count(), 1);
    let id = in_use(&mut lost).await;

    let remove = "/auth/passkey/remove";
    let csrf = b.csrf().await;
    // Neither without the token, nor from another site, nor another user's.
    assert_eq!(b.post_json(remove, &said("", &id)).await.status(), 403);
    let good = said(&csrf, &id);
    let r = b.post_json_from(remove, &good, "https://evil.example.com");
    assert_eq!(r.await.status(), 403);
    let theirs = other.csrf().await;
    let r = other.post_json(remove, &said(&theirs, &id)).await;
    assert_eq!(r.status(), 400);
    assert_eq!(lost.get("/api/session").await.status(), 200);

    assert_eq!(b.post_json(remove, &good).await.status(), 200);
    assert_eq!(lost.get("/api/session").await.status(), 401);
    assert_eq!(
        lost.get("/auth/passkeys").await.headers()["location"],
        "/signin"
    );
    let mut again = Browser::new(&base);
    let start = serde_json::json!({});
    let r = again.post_json("/auth/passkey/login/start", &start).await;
    let ask: webauthn_rs::prelude::RequestChallengeResponse = r.json().await.unwrap();
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    assert!(lost_key.do_authentication(origin_url(), ask).is_err());
    assert_eq!(b.get("/api/session").await.status(), 200);
}

/// v2 serves the same host name on another port. A passkey is bound to the name alone, so
/// one from there signs in here once v2's `passkeys.json` is in place.
#[tokio::test]
async fn a_passkey_of_the_same_host_on_another_port_signs_in() {
    let (_p, h, base) = setup().await;
    let (_, mut key) = signed_in(&base).await;
    h.origin("https://console.example.com");
    let moved = h.serve().await;
    // As the browser at the new address, whose requests come from there.
    let mut b = Browser::new(&moved);
    let (start, finish) = ("/auth/passkey/login/start", "/auth/passkey/login/finish");
    let origin = "https://console.example.com";
    let r = b
        .post_json_from(start, &serde_json::json!({}), origin)
        .await;
    let rcr: webauthn_rs::prelude::RequestChallengeResponse = r.json().await.unwrap();
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    let at = webauthn_rs::prelude::Url::parse(origin).unwrap();
    let cred = key.do_authentication(at, rcr).unwrap();
    let r = b
        .post_json_from(finish, &serde_json::to_value(&cred).unwrap(), origin)
        .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
}

/// Anyone reads the page, so it does not say which file is wrong.
#[tokio::test]
async fn a_sign_in_that_is_not_set_up_says_so_without_a_path() {
    let (_p, h, _) = setup().await;
    let own = h.dir.path().join("own");
    std::fs::create_dir(&own).unwrap();
    std::fs::set_permissions(&own, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut b = Browser::new(&h.serve().await);
    let info: serde_json::Value = b.get("/api/session").await.json().await.unwrap();
    assert_eq!(info["sign_in"], false);
    let start = "/auth/passkey/login/start";
    for r in [
        b.get("/signin").await,
        b.get("/auth/github").await,
        b.post_json(start, &serde_json::json!({})).await,
    ] {
        assert!(r.status().is_client_error() || r.status().is_server_error());
        let text = r.text().await.unwrap();
        assert!(
            text.contains("not set up") && !text.contains("own"),
            "{text}"
        );
    }
}

/// What the private network says of a request signs nobody in (hgl-ai#3857).
#[tokio::test]
async fn the_networks_headers_let_nobody_in() {
    let (_p, _h, base) = setup().await;
    let (mut known, _) = signed_in(&base).await;
    let csrf = known.csrf().await;
    let claims = |r: reqwest::RequestBuilder| {
        r.header("tailscale-user-login", "owner@example.com")
            .header("x-forwarded-user", "owner@example.com")
            .header("x-webauth-user", "owner@example.com")
            .header("origin", ORIGIN)
    };
    let http = Browser::new(&base).http;
    let r = claims(http.get(format!("{base}/api/session"))).send().await;
    assert_eq!(r.unwrap().status(), 401);
    for path in ["/auth/passkey/enrol", "/auth/signout"] {
        let r = claims(http.post(format!("{base}{path}")))
            .form(&[("csrf", &csrf)])
            .send()
            .await;
        assert_eq!(r.unwrap().status(), 401, "{path}");
    }
    let r = claims(http.post(format!("{base}/auth/passkey/register/start")))
        .send()
        .await;
    assert_eq!(r.unwrap().status(), 400);
}

#[tokio::test]
async fn refusals() {
    let (_p, _h, base) = setup().await;

    // Not on the allow-list.
    let mut b = Browser::new(&base);
    let r = github(&mut b, "good-mallory").await;
    assert_eq!(r.status(), 403);
    assert!(
        r.text()
            .await
            .unwrap()
            .contains("github:mallory may not sign in")
    );
    let r = b
        .post_json("/auth/passkey/register/start", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 400, "no enrolment without the provider's word");

    // The provider refuses the code.
    let mut b = Browser::new(&base);
    assert_eq!(github(&mut b, "bad").await.status(), 502);

    // A callback without the flow cookie (another browser), or replayed.
    let mut b = Browser::new(&base);
    let r = b.get("/auth/github").await;
    let loc = r.headers()["location"].to_str().unwrap().to_string();
    let state = webauthn_rs::prelude::Url::parse(&loc)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .to_string();
    let mut other = Browser::new(&base);
    let r = other
        .get(&format!(
            "/auth/github/callback?code=good-hhenson&state={state}"
        ))
        .await;
    assert_eq!(r.status(), 400);
    let r = b
        .get(&format!(
            "/auth/github/callback?code=good-hhenson&state={state}"
        ))
        .await;
    assert_eq!(r.status(), 400, "the flow was spent by the first attempt");
    let r = b
        .get("/auth/github/callback?code=good-hhenson&state=forged")
        .await;
    assert_eq!(r.status(), 400);

    // No passkey yet: sign-in says how to start.
    let mut b = Browser::new(&base);
    let r = b
        .post_json("/auth/passkey/login/start", &serde_json::json!({}))
        .await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("GitHub or Apple first"));

    let r = b
        .post_form("/auth/signout", &[("csrf", "x")], Some(ORIGIN))
        .await;
    assert_eq!(r.status(), 401);
    assert_eq!(b.get("/api/session").await.status(), 401);
}

#[tokio::test]
async fn sign_in_with_apple() {
    let (p, _h, base) = setup().await;
    let mut b = Browser::new(&base);
    let r = b.get("/auth/apple").await;
    assert_eq!(r.status(), 303);
    let loc = webauthn_rs::prelude::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let q: std::collections::BTreeMap<String, String> = loc.query_pairs().into_owned().collect();
    assert_eq!(q["response_mode"], "form_post");
    assert_eq!(q["scope"], "email");
    assert_eq!(q["client_id"], APPLE_CLIENT);
    // Apple posts back across sites: only the SameSite=None flow cookie comes with it.
    let code = format!("good:relay@privaterelay.example.com:{}", q["nonce"]);
    let r = b
        .post_form(
            "/auth/apple/callback",
            &[("code", &code), ("state", &q["state"])],
            Some("https://appleid.apple.com"),
        )
        .await;
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains(
        "This Dude (owner@example.com)</strong> through apple:relay@privaterelay.example.com"
    ));
    let mut key = SoftPasskey::new(true);
    assert_eq!(register(&mut b, &mut key).await.status(), 200);
    assert_eq!(b.get("/api/session").await.status(), 200);

    // The client secret was an ES256 JWT signed with the Services ID's key.
    let secret = p.apple_secrets.lock().unwrap()[0].clone();
    let parts: Vec<&str> = secret.split('.').collect();
    let dec = |s: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .unwrap()
    };
    let header: serde_json::Value = serde_json::from_slice(&dec(parts[0])).unwrap();
    let claims: serde_json::Value = serde_json::from_slice(&dec(parts[1])).unwrap();
    assert_eq!(
        (header["alg"].as_str(), header["kid"].as_str()),
        (Some("ES256"), Some("KEY1234567"))
    );
    assert_eq!(claims["iss"], "TEAM123456");
    assert_eq!(claims["sub"], APPLE_CLIENT);
    assert_eq!(claims["aud"], "https://appleid.apple.com");
    use p256::ecdsa::signature::Verifier as _;
    let sig = p256::ecdsa::Signature::from_slice(&dec(parts[2])).unwrap();
    p.apple_key
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
        .unwrap();

    // A token signed with a key Apple never published is refused.
    let mut b = Browser::new(&base);
    let r = b.get("/auth/apple").await;
    let loc = webauthn_rs::prelude::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let qs: std::collections::BTreeMap<String, String> = loc.query_pairs().into_owned().collect();
    let code = format!("good:relay@privaterelay.example.com:{}:badsig", qs["nonce"]);
    let r = b
        .post_form(
            "/auth/apple/callback",
            &[("code", &code), ("state", &qs["state"])],
            None,
        )
        .await;
    assert_eq!(r.status(), 502);
    assert!(r.text().await.unwrap().contains("signature"));

    // A wrong nonce (a replayed id_token) is refused.
    let mut b = Browser::new(&base);
    let r = b.get("/auth/apple").await;
    let loc = webauthn_rs::prelude::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let state = loc
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .to_string();
    let r = b
        .post_form(
            "/auth/apple/callback",
            &[("code", "good:owner@example.com:other"), ("state", &state)],
            None,
        )
        .await;
    assert_eq!(r.status(), 502);
}

fn query(loc: &str) -> std::collections::BTreeMap<String, String> {
    webauthn_rs::prelude::Url::parse(loc)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// Start Google's flow; the provider will answer `code` built from what it was sent.
async fn google(b: &mut Browser, email: &str, flag: &str) -> reqwest::Response {
    let r = b.get("/auth/google").await;
    assert_eq!(r.status(), 303);
    let q = query(r.headers()["location"].to_str().unwrap());
    assert_eq!(q["scope"], "openid email");
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["client_id"], GOOGLE_CLIENT);
    let code = format!("good:{email}:{}:{}:{flag}", q["nonce"], q["code_challenge"]);
    let code: String = webauthn_rs::prelude::Url::parse("http://x/")
        .unwrap()
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &q["state"])
        .finish()
        .query()
        .unwrap()
        .to_string();
    b.get(&format!("/auth/google/callback?{code}")).await
}

#[tokio::test]
async fn sign_in_with_google() {
    let (p, _h, base) = setup().await;
    let mut b = Browser::new(&base);
    let r = google(&mut b, "owner@example.com", "").await;
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("google:owner@example.com"));
    let mut key = SoftPasskey::new(true);
    assert_eq!(register(&mut b, &mut key).await.status(), 200);
    let info: serde_json::Value = b.get("/api/session").await.json().await.unwrap();
    assert_eq!(info["user"], "This Dude");

    // Refused: a token signed by a key Google never published, one for another client,
    // an unverified email, and an email not on the list.
    for (email, flag, status, why) in [
        ("owner@example.com", "badsig", 502, "signature"),
        ("owner@example.com", "aud", 502, "another client"),
        ("owner@example.com", "unverified", 502, "verified email"),
        ("mallory@example.com", "", 403, "may not sign in"),
    ] {
        let mut b = Browser::new(&base);
        let r = google(&mut b, email, flag).await;
        assert_eq!(r.status(), status, "{flag} {email}");
        assert!(r.text().await.unwrap().contains(why), "{why}");
        let r = b
            .post_json("/auth/passkey/register/start", &serde_json::json!({}))
            .await;
        assert_eq!(r.status(), 400, "no enrolment after a refusal");
    }
    // The same email through Apple is another identity: allowed only because the
    // list names `apple:` too; Google's keys were fetched once and cached.
    assert_eq!(p.jwks_fetches.lock().unwrap().get("google"), Some(&1));

    // A PKCE verifier that does not match the challenge (a stolen code) is refused.
    let mut b = Browser::new(&base);
    let r = b.get("/auth/google").await;
    let q = query(r.headers()["location"].to_str().unwrap());
    let r = b
        .get(&format!(
            "/auth/google/callback?code=good:owner@example.com:{}:wrongchallenge&state={}",
            q["nonce"], q["state"]
        ))
        .await;
    assert_eq!(r.status(), 502);
}

#[tokio::test]
async fn every_provider_reaches_the_same_user_by_email() {
    let (_p, _h, base) = setup().await;
    // GitHub by its login, Apple through the relay link, Google by the email: one user.
    let mut gh = Browser::new(&base);
    assert_eq!(github(&mut gh, "good-hhenson").await.status(), 200);
    let mut key = SoftPasskey::new(true);
    assert_eq!(register(&mut gh, &mut key).await.status(), 200);
    let mut go = Browser::new(&base);
    assert_eq!(google(&mut go, "owner@example.com", "").await.status(), 200);
    let mut key2 = SoftPasskey::new(true);
    assert_eq!(register(&mut go, &mut key2).await.status(), 200);
    for b in [&mut gh, &mut go] {
        let info: serde_json::Value = b.get("/api/session").await.json().await.unwrap();
        assert_eq!(info["user"], "This Dude");
    }
    // Apple's own address is not this user's Apple link (the relay is).
    let mut ap = Browser::new(&base);
    let r = ap.get("/auth/apple").await;
    let q = query(r.headers()["location"].to_str().unwrap());
    let code = format!("good:owner@example.com:{}", q["nonce"]);
    let r = ap
        .post_form(
            "/auth/apple/callback",
            &[("code", &code), ("state", &q["state"])],
            None,
        )
        .await;
    assert_eq!(r.status(), 403);

    // GitHub by a verified email when the user has no login configured.
    let mut b = Browser::new(&base);
    let r = github(&mut b, "good-second").await;
    assert_eq!(r.status(), 200);
    assert!(
        r.text()
            .await
            .unwrap()
            .contains("Two (second@example.com)</strong> through github:second")
    );
    // An unverified email is not enough.
    let mut b = Browser::new(&base);
    assert_eq!(github(&mut b, "good-unverified").await.status(), 403);
    // Verified emails of two users: refused, not guessed.
    let mut b = Browser::new(&base);
    let r = github(&mut b, "good-both").await;
    assert_eq!(r.status(), 400);
    assert!(
        r.text()
            .await
            .unwrap()
            .contains("more than one console user")
    );
}
