//! Sign-in (OWN-6) end to end: mock GitHub and Apple, a software passkey, the console's
//! router on loopback. No hub and no real OAuth call. v2's `crates/console/tests/signin.rs`.

#[path = "../tests/support/signin.rs"]
mod common;

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use common::*;
use hgl_ai_console::signin::PAGE_KEY_HEADER;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;

/// What this test program logs.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(text);
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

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
    // With the scripts that it and the first page load.
    assert!(page.contains("type=\"module\" src=\"/passkey.js\""));
    for script in ["/passkey.js", "/session.js", "/key.js"] {
        let r = b.get(script).await;
        assert_eq!(r.status(), 200, "{script}");
        let kind = r.headers()["content-type"].to_str().unwrap();
        assert!(kind.starts_with("text/javascript"), "{script}: {kind}");
    }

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
    let id = info["id"].as_str().unwrap();
    assert!(id.starts_with("console:") && !id.contains('@'), "{id}");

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

    // Sign-out needs the console's origin.
    for origin in [None, Some("https://evil.example.com")] {
        let r = b.post_form("/auth/signout", &[], origin).await;
        assert_eq!(r.status(), 403);
    }
    let r = b.post_form("/auth/signout", &[], Some(ORIGIN)).await;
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
    let mut old = b.clone();
    let enrol = "/auth/passkey/enrol";
    let other = Some("https://console.example.com");
    assert_eq!(b.post_form(enrol, &[], other).await.status(), 403);
    let r = b.post_form(enrol, &[], Some(ORIGIN)).await;
    assert!(r.headers().get("set-cookie").is_none(), "no ticket in one");
    let to: serde_json::Value = r.json().await.unwrap();
    let page = b.get(to["redirect"].as_str().unwrap()).await;
    let page = page.text().await.unwrap();
    assert!(page.contains("passkey-register") && !page.contains(&b.ticket));
    let mut own = SoftPasskey::new(true);
    assert_eq!(register(&mut b, &mut own).await.status(), 200);

    // The session that asked is over, and the new passkey signs in alone.
    assert_eq!(old.get("/api/session").await.status(), 401);
    let mut b = Browser::new(&base);
    assert_eq!(sign_in(&mut b, &mut own).await.status(), 200);

    // Nobody else gets a ticket for it.
    let r = Browser::new(&base)
        .post_form(enrol, &[], Some(ORIGIN))
        .await;
    assert_eq!(r.status(), 401);
}

/// The passkeys of the user, and whether each is the one in use.
async fn listed(b: &mut Browser) -> Vec<(String, bool)> {
    let own: serde_json::Value = b.get("/api/passkeys").await.json().await.unwrap();
    let row = |p: &serde_json::Value| {
        let id = p["id"].as_str().unwrap().to_owned();
        (id, p["in_use"].as_bool().unwrap())
    };
    own["passkeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(row)
        .collect()
}

/// A synced passkey, or the phone's that signed in another device: no kept device has a
/// passkey that the lost one has not.
#[tokio::test]
async fn a_lost_device_with_the_passkey_in_use_is_taken_off_too() {
    let (_p, _h, base) = setup().await;
    let (mut kept, mut key) = signed_in(&base).await;
    let mut lost = Browser::new(&base);
    assert_eq!(sign_in(&mut lost, &mut key).await.status(), 200);
    let own = listed(&mut kept).await;
    assert_eq!(listed(&mut lost).await, own);
    let [(id, true)] = &own[..] else {
        panic!("{own:?}")
    };

    let good = serde_json::json!({ "id": id });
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

    // The own two, and which one is in use.
    let own = listed(&mut b).await;
    let [(id, false), (in_use, true)] = &own[..] else {
        panic!("{own:?}")
    };
    let theirs = listed(&mut other).await;
    assert!(matches!(&theirs[..], [(theirs, true)] if theirs != id && theirs != in_use));

    let remove = "/auth/passkey/remove";
    let said = |id: &str| serde_json::json!({ "id": id });
    // Neither from another site, nor another user's.
    let good = said(id);
    let r = b.post_json_from(remove, &good, "https://evil.example.com");
    assert_eq!(r.await.status(), 403);
    assert_eq!(other.post_json(remove, &good).await.status(), 400);
    assert_eq!(lost.get("/api/session").await.status(), 200);

    assert_eq!(b.post_json(remove, &good).await.status(), 200);
    for path in ["/api/session", "/api/passkeys"] {
        assert_eq!(lost.get(path).await.status(), 401, "{path}");
    }
    let mut again = Browser::new(&base);
    let start = serde_json::json!({});
    let r = again.post_json("/auth/passkey/login/start", &start).await;
    let ask: webauthn_rs::prelude::RequestChallengeResponse = r.json().await.unwrap();
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    assert!(lost_key.do_authentication(origin_url(), ask).is_err());
    assert_eq!(b.get("/api/session").await.status(), 200);
}

/// A browser sends the cookies to every port of the console's host name (hgl-ai#4030). What
/// has them there is a program, which can write any `Origin`.
#[tokio::test]
async fn the_cookies_alone_open_nothing() {
    let (_p, _h, base) = setup().await;
    let (first, mut device) = signed_in(&base).await;
    let mut b = Browser::new(&base);
    assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);
    let key = b.key.clone().unwrap();
    let own = b.get("/api/passkeys").await.text().await.unwrap();
    let own: serde_json::Value = serde_json::from_str(&own).unwrap();
    let id = own["passkeys"][0]["id"].as_str().unwrap().to_owned();

    // Without the key, with another session's, and with what the cookie itself has.
    let of_cookie = b.jar["hgl_v3_session"].split_once('.').unwrap();
    let of_cookie = [of_cookie.0, of_cookie.1].map(|part| Some(part.to_owned()));
    let mut thief = b.cookies_alone();
    let keys = [None, Some(String::new()), first.key.clone()];
    for wrong in keys.into_iter().chain(of_cookie) {
        thief.key = wrong.clone();
        for path in ["/api/session", "/api/passkeys"] {
            let r = thief.get(path).await;
            assert_eq!(r.status(), 401, "{path} {wrong:?}");
            let text = r.text().await.unwrap();
            assert!(!text.contains(&key) && !text.contains(&id), "{text}");
        }
        let answer = serde_json::json!({ "choice": "option", "option": "a" });
        for (path, body) in [
            ("/api/threads/q-0123abcd/answer", answer),
            ("/auth/passkey/enrol", serde_json::json!({})),
            ("/auth/passkey/remove", serde_json::json!({ "id": id })),
            ("/auth/signout", serde_json::json!({})),
        ] {
            for origin in [ORIGIN, "https://console.example.com:9443"] {
                let r = thief.post_json_from(path, &body, origin).await;
                assert_eq!(r.status(), 401, "{path} {origin} {wrong:?}");
                assert!(r.headers().get("set-cookie").is_none());
                assert!(!r.text().await.unwrap().contains(&key), "{path}");
            }
        }
    }
    // Nor does a page give it, to the console's own browser either.
    for path in [
        "/",
        "/signin",
        "/auth/device",
        "/auth/passkeys",
        "/api/session",
    ] {
        let r = b.get(path).await;
        assert_eq!(r.status(), 200, "{path}");
        let text = r.text().await.unwrap();
        assert!(!text.contains(&key) && !text.contains(&id), "{path}");
    }

    // A browser that lost the key is shown the sign-in, and signs in again.
    let mut again = b.cookies_alone();
    let page = again.get("/signin").await;
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("passkey-signin"));
    assert_eq!(sign_in(&mut again, &mut device).await.status(), 200);
    assert_eq!(again.get("/api/session").await.status(), 200);
}

/// The browser can hear the answer to a sign-out after it has signed in again (hgl-ai#5000).
#[tokio::test]
async fn a_late_sign_out_ends_its_own_session_alone() {
    let (_p, _h, base) = setup().await;
    let (mut b, mut device) = signed_in(&base).await;
    // The console hears the sign-out before the new sign-in, then after it.
    for (out_first, status) in [(true, 303), (false, 401)] {
        let mut old = b.clone();
        assert_eq!(old.get("/api/session").await.status(), 200);
        // Its answer is applied to `b` below, once that has signed in again.
        let mut leaving = b.clone();
        let late = if out_first {
            let late = leaving.post_form("/auth/signout", &[], Some(ORIGIN)).await;
            assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);
            late
        } else {
            assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);
            leaving.post_form("/auth/signout", &[], Some(ORIGIN)).await
        };
        assert_eq!(late.status(), status);
        let newer = b.jar["hgl_v3_session"].clone();
        b.keep(late).await;
        assert_eq!(b.jar.get("hgl_v3_session"), Some(&newer));
        assert_eq!(b.get("/api/session").await.status(), 200);
        // With the cookie and the page key of the earlier session.
        assert_eq!(old.get("/api/session").await.status(), 401);
    }
}

/// A service on another port of the name can set an earlier session cookie again, with a
/// longer path, so that the browser sends it first (hgl-ai#4067).
#[tokio::test]
async fn an_earlier_cookie_set_again_hides_no_sign_in() {
    let (_p, _h, base) = setup().await;
    let (mut b, mut device) = signed_in(&base).await;
    let earlier = b.jar["hgl_v3_session"].clone();
    let r = b.post_form("/auth/signout", &[], Some(ORIGIN)).await;
    assert_eq!(r.status(), 303);
    assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);

    let own = b.jar.remove("hgl_v3_session").unwrap();
    for (first, second) in [(&earlier, &own), (&own, &earlier)] {
        let both = format!("hgl_v3_session={first}; hgl_v3_session={second}");
        for (key, status) in [(b.key.as_deref(), 200), (None, 401), (Some("no"), 401)] {
            let mut ask = b.http.get(format!("{base}/api/session"));
            if let Some(key) = key {
                ask = ask.header(PAGE_KEY_HEADER, key);
            }
            let r = ask.header("cookie", &both).send().await.unwrap();
            assert_eq!(r.status(), status, "{key:?}");
        }
    }
}

/// It can do the same with the cookies of a sign-in that was begun and left (hgl-ai#4100).
#[tokio::test]
async fn the_cookies_of_an_earlier_start_stop_no_sign_in() {
    let (_p, _h, base) = setup().await;
    let (_, mut device) = signed_in(&base).await;
    let mut b = Browser::new(&base);
    b.get("/auth/github").await;
    let start = "/auth/passkey/login/start";
    b.post_json(start, &serde_json::json!({})).await;
    let (flow, login) = (&b.jar["hgl_v3_flow"], &b.jar["hgl_v3_login"]);
    let earlier = format!("hgl_v3_flow={flow}; hgl_v3_login={login}; ");
    // Sent before the console's own, as with a longer path.
    b.others = earlier.into_bytes();

    assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);
    assert_eq!(github(&mut b, "good-hhenson").await.status(), 200);
    let r = google(&mut b, "owner@example.com", "").await;
    assert_eq!(r.status(), 200);
    let r = b.get("/auth/apple").await;
    let q = query(r.headers()["location"].to_str().unwrap());
    let code = format!("good:relay@privaterelay.example.com:{}", q["nonce"]);
    let form = [("code", code.as_str()), ("state", q["state"].as_str())];
    let r = b.post_form("/auth/apple/callback", &form, None).await;
    assert_eq!(r.status(), 200);

    // Alone they finish none that began later.
    let r = b.post_json(start, &serde_json::json!({})).await;
    let (ask, started) = challenge(r).await;
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    let answer = device.do_authentication(origin_url(), ask).unwrap();
    let answer = serde_json::json!({ "started": started, "credential": answer });
    b.jar.remove("hgl_v3_login");
    let r = b.post_json("/auth/passkey/login/finish", &answer).await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("expired"));
}

/// The page may have v2's host name, so v2's cookies reach it (hgl-ai#3931). They get into no
/// answer, no request to a provider, no file and no log, whatever its level.
#[tokio::test]
async fn the_cookies_of_other_services_go_nowhere() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // For every thread: a test beside this one, with no subscriber, could turn a line off here.
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let (p, h, base) = setup().await;
    let mut b = Browser::new(&base);
    // One is not ASCII, which must not hide the console's own.
    b.others = b"hgl_session=STRANGE; hgl_flow=STRANGE; caf\xe9=STRANGE\xe9; ".to_vec();
    let mut device = SoftPasskey::new(true);
    let mut answers = vec![
        github(&mut b, "good-hhenson").await,
        register(&mut b, &mut device).await,
    ];
    for path in [
        "/",
        "/signin",
        "/healthz",
        "/no-such-page",
        "/api/session",
        "/api/passkeys",
        "/api/timeline/hgl-ai.1",
        "/api/turns/hgl-ai.1",
        "/auth/passkeys",
        "/auth/device",
        "/auth/github/callback?error=access_denied",
        "/auth/google/callback?code=a&state=b",
    ] {
        answers.push(b.get(path).await);
    }
    let nothing = serde_json::json!({});
    for path in [
        "/api/threads/t/answer",
        "/auth/passkey/enrol",
        "/auth/passkey/remove",
    ] {
        answers.push(b.post_json(path, &nothing).await);
    }
    let not_us = b.http.get(&base).header("host", "other.example");
    answers.push(
        not_us
            .header("cookie", b.others.clone())
            .send()
            .await
            .unwrap(),
    );
    assert_eq!(answers.last().unwrap().status(), 421);
    let form = [("code", "a"), ("state", "b")];
    answers.push(b.post_form("/auth/apple/callback", &form, None).await);
    answers.push(b.post_form("/auth/signout", &[], Some(ORIGIN)).await);
    assert_eq!(answers.last().unwrap().status(), 303);
    answers.push(sign_in(&mut b, &mut device).await);
    assert_eq!(b.get("/api/session").await.status(), 200);

    for r in answers {
        let (at, headers) = (r.url().clone(), format!("{:?}", r.headers()));
        let body = r.text().await.unwrap();
        assert!(!(headers + &body).contains("STRANGE"), "{at}");
    }
    let asked = p.asked.lock().unwrap().join("\n");
    assert!(asked.contains("/user") && !asked.contains("STRANGE"));
    let mut dirs = vec![h.dir.path().to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
                assert!(!text.contains("STRANGE"), "{}", path.display());
            }
        }
    }
    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(
        log.contains("registered a passkey") && log.contains("TRACE"),
        "{log}"
    );
    let told = log.lines().find(|line| line.contains("STRANGE"));
    assert!(told.is_none(), "{told:?}");
}

/// The new cookie takes the place of the old one, so no sign-out would reach that session
/// (hgl-ai#4067).
#[tokio::test]
async fn a_new_sign_in_ends_the_one_that_the_browser_had() {
    let (_p, _h, base) = setup().await;
    let (mut elsewhere, mut device) = signed_in(&base).await;
    let mut b = Browser::new(&base);
    assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);

    // By a passkey, with the page key and after its loss; then by a provider.
    for lost_key in [false, true] {
        let mut old = b.clone();
        assert_eq!(old.get("/api/session").await.status(), 200);
        if lost_key {
            b.key = None;
        }
        assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);
        assert_eq!(old.get("/api/session").await.status(), 401);
    }
    let mut old = b.clone();
    b.key = None;
    assert_eq!(github(&mut b, "good-hhenson").await.status(), 200);
    let r = register(&mut b, &mut SoftPasskey::new(true)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(old.get("/api/session").await.status(), 401);

    // Another user's ends only by its page key: the cookie alone is no session.
    for (with_key, status) in [(false, 200), (true, 401)] {
        let mut old = b.clone();
        let mut other = if with_key {
            b.clone()
        } else {
            b.cookies_alone()
        };
        assert_eq!(github(&mut other, "good-second").await.status(), 200);
        let r = register(&mut other, &mut SoftPasskey::new(true)).await;
        assert_eq!(r.status(), 200);
        assert_eq!(old.get("/api/session").await.status(), status);
    }
    // The same user's on another device stays.
    assert_eq!(elsewhere.get("/api/session").await.status(), 200);
}

/// Whoever has the ticket registers a passkey, so no cookie holds it or stands for it.
#[tokio::test]
async fn an_enrolments_cookies_alone_register_nothing() {
    let (_p, _h, base) = setup().await;
    let (mut b, mut device) = signed_in(&base).await;
    assert_eq!(sign_in(&mut b, &mut device).await.status(), 200);
    let r = b.post_form("/auth/passkey/enrol", &[], Some(ORIGIN)).await;
    assert_eq!(r.status(), 200);
    let mut new = Browser::new(&base);
    assert_eq!(github(&mut new, "good-hhenson").await.status(), 200);
    for b in [&mut b, &mut new] {
        assert!(!b.ticket.is_empty());
        assert!(b.jar.values().all(|v| !v.contains(&b.ticket)));
        let start = "/auth/passkey/register/start";
        let cookies = b
            .jar
            .values()
            .map(|v| v.split('.').next().unwrap().to_owned());
        for ticket in cookies.chain([String::new()]).collect::<Vec<_>>() {
            let ticket = serde_json::json!({ "ticket": ticket });
            let r = b.cookies_alone().post_json(start, &ticket).await;
            assert_eq!(r.status(), 400);
        }
        let r = register(b, &mut SoftPasskey::new(true)).await;
        assert_eq!(r.status(), 200);
    }
}

/// Another port of the name can ask the console for a challenge and hold it out to the
/// owner's browser, since a passkey is bound to the name alone. The browser puts the address
/// of the page into the answer, and there the port counts.
#[tokio::test]
async fn a_passkeys_answer_made_on_another_port_is_refused() {
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    let (_p, _h, base) = setup().await;
    let (_, mut device) = signed_in(&base).await;
    let there = || webauthn_rs::prelude::Url::parse("https://console.example.com:9443").unwrap();

    let mut b = Browser::new(&base);
    let start = "/auth/passkey/login/start";
    let r = b.post_json(start, &serde_json::json!({})).await;
    let (ask, started) = challenge(r).await;
    let answer = device.do_authentication(there(), ask).unwrap();
    let answer = serde_json::json!({ "started": started, "credential": answer });
    let r = b.post_json("/auth/passkey/login/finish", &answer).await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("not accepted"));

    // Nor does it register one.
    assert_eq!(github(&mut b, "good-hhenson").await.status(), 200);
    let ticket = serde_json::json!({ "ticket": b.ticket });
    let r = b.post_json("/auth/passkey/register/start", &ticket).await;
    let ask: webauthn_rs::prelude::CreationChallengeResponse = r.json().await.unwrap();
    let made = SoftPasskey::new(true)
        .do_registration(there(), ask)
        .unwrap();
    let made = serde_json::json!({ "ticket": b.ticket, "credential": made });
    let r = b.post_json("/auth/passkey/register/finish", &made).await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("did not register"));
    assert_eq!(b.key, None);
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
    let (rcr, started) = challenge(r).await;
    use webauthn_authenticator_rs::WebauthnAuthenticator as _;
    let at = webauthn_rs::prelude::Url::parse(origin).unwrap();
    let cred = key.do_authentication(at, rcr).unwrap();
    let answer = serde_json::json!({ "started": started, "credential": cred });
    let r = b.post_json_from(finish, &answer, origin).await;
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
    let (known, _) = signed_in(&base).await;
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
            .header(PAGE_KEY_HEADER, known.key.as_ref().unwrap())
            .send()
            .await;
        assert_eq!(r.unwrap().status(), 401, "{path}");
    }
    let r = claims(http.post(format!("{base}/auth/passkey/register/start")))
        .json(&serde_json::json!({}))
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
    // Which does not end it for the browser that started it. That one uses it once.
    for status in [200, 400] {
        let r = b
            .get(&format!(
                "/auth/github/callback?code=good-hhenson&state={state}"
            ))
            .await;
        assert_eq!(r.status(), status);
    }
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

    let r = b.post_form("/auth/signout", &[], Some(ORIGIN)).await;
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
    let mut ids = Vec::new();
    for b in [&mut gh, &mut go] {
        let info: serde_json::Value = b.get("/api/session").await.json().await.unwrap();
        assert_eq!(info["user"], "This Dude");
        ids.push(info["id"].clone());
    }
    assert_eq!(ids[0], ids[1]);
    let mut other = Browser::new(&base);
    let r = google(&mut other, "second@example.com", "").await;
    assert_eq!(r.status(), 200);
    let mut key3 = SoftPasskey::new(true);
    assert_eq!(register(&mut other, &mut key3).await.status(), 200);
    let info: serde_json::Value = other.get("/api/session").await.json().await.unwrap();
    assert_ne!(info["id"], ids[0]);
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
