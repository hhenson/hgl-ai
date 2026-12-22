//! The telemetry page: served from the binary, self-only; the API that hands a signed-in
//! page its hub credential; and the hub's WebSocket listener, which takes the console's
//! pages only. The listener part runs in the integration tier (hgl-ai#939, hgl-ai#305):
//! it compiles only under `--features integration-tests`, where a missing `nats-server`
//! fails the test.

mod common;
#[cfg(feature = "integration-tests")]
#[path = "common/vitest.rs"]
mod vitest;

use std::sync::Arc;

use common::*;
use hgl_ai_console::App;
use serde_json::Value;
#[cfg(feature = "integration-tests")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; \
                   connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; \
                   form-action 'self'; object-src 'none'";

fn header<'a>(r: &'a reqwest::Response, k: &str) -> &'a str {
    r.headers()
        .get(k)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// A console whose `[console] viewer_credential` is `viewer` (if given).
async fn console(viewer: Option<&std::path::Path>) -> (Providers, Harness, String) {
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    h.cfg.owner.timezone = serde_json::from_str("\"Asia/Dubai\"").unwrap();
    h.cfg.console.as_mut().unwrap().websocket_path = "/telemetry/stream".into();
    h.cfg.console.as_mut().unwrap().viewer_credential = viewer.map(|p| p.display().to_string());
    let app = Arc::new(App::new(h.cfg.clone()).unwrap());
    let base = serve(app).await;
    (providers, h, base)
}

/// The attribute values `attr="..."` in `html`.
fn attrs<'a>(html: &'a str, attr: &str) -> Vec<&'a str> {
    let pat = format!("{attr}=\"");
    html.match_indices(&pat)
        .map(|(i, _)| {
            let rest = &html[i + pat.len()..];
            &rest[..rest.find('"').unwrap()]
        })
        .collect()
}

#[tokio::test]
async fn the_page_and_its_files_are_the_consoles_own() {
    let dir = tempfile::tempdir().unwrap();
    let cred = dir.path().join("viewer.cred");
    let mut reg = hgl_ai_install::users::Registry::default();
    let text = reg
        .issue("viewer", hgl_ai_install::users::Role::Viewer, false)
        .unwrap();
    write_secret(&cred, &text);
    let (_p, h, base) = console(Some(&cred)).await;

    // Signed out: the page sends the browser to sign in; the API says 401.
    let mut anon = Browser::new(&base);
    let r = anon.get("/telemetry").await;
    assert_eq!(r.status(), 303);
    assert_eq!(header(&r, "location"), "/signin");
    for p in [
        "/api/session",
        "/api/viewer",
        "/api/reports",
        "/api/decisions",
        "/api/runbook",
        "/api/runbook/1",
        "/api/questions",
        "/api/conversations",
        "/api/threads/c-00000001",
        "/api/telemetry/builders",
    ] {
        let r = anon.get(p).await;
        assert_eq!(r.status(), 401, "{p}");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"], "not signed in");
    }

    let (mut b, _key) = signed_in(&base).await;
    let page = b.get("/telemetry").await;
    assert_eq!(page.status(), 200);
    assert_eq!(header(&page, "content-security-policy"), CSP);
    assert_eq!(header(&page, "content-type"), "text/html; charset=utf-8");
    assert_eq!(header(&page, "cache-control"), "no-store");
    let html = page.text().await.unwrap();
    for route in [
        "/",
        "/status",
        "/questions",
        "/conversations?q=design",
        "/t/c-00000001",
        "/decisions",
        "/runbook",
    ] {
        assert_eq!(anon.get(route).await.status(), 303);
        assert_eq!(b.get(route).await.text().await.unwrap(), html, "{route}");
    }
    for file in [
        "/app/passkey.js",
        "/app/signin.css",
        "/app/assets/theme-v1.js",
    ] {
        assert_eq!(anon.get(file).await.status(), 200);
    }
    // Only files of its own: no inline script or style, no other origin.
    assert!(
        !html.contains("<style") && !html.contains(" style="),
        "{html}"
    );
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "{html}"
    );
    for s in html.split("<script").skip(1) {
        assert!(s.trim_start().contains("src=\"/app/"), "inline script: {s}");
    }
    let mut files: Vec<String> = attrs(&html, "src")
        .into_iter()
        .chain(attrs(&html, "href"))
        .map(String::from)
        .collect();
    // The module, its stylesheet, and the pre-paint theme script.
    assert_eq!(files.len(), 3, "{files:?}");
    assert!(
        files.iter().any(|f| f == "/app/assets/theme-v1.js"),
        "{files:?}"
    );
    let mut css_urls = Vec::new();
    while let Some(f) = files.pop() {
        assert!(f.starts_with("/app/assets/"), "{f}");
        let r = b.get(&f).await;
        assert_eq!(r.status(), 200, "{f}");
        let want = match f.rsplit('.').next().unwrap() {
            "js" => "text/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "svg" => "image/svg+xml",
            "woff2" => "font/woff2",
            e => panic!("{f}: {e}"),
        };
        assert_eq!(header(&r, "content-type"), want, "{f}");
        assert_eq!(header(&r, "content-security-policy"), CSP);
        assert_eq!(header(&r, "x-content-type-options"), "nosniff");
        assert_eq!(
            header(&r, "cache-control"),
            "public, max-age=31536000, immutable"
        );
        if f.ends_with(".css") {
            let css = r.text().await.unwrap();
            assert!(!css.contains("data:"), "{f}: a data: URL the CSP refuses");
            for u in css.split("url(").skip(1) {
                let u = u[..u.find(')').unwrap()].trim_matches(['\'', '"']);
                assert!(!u.contains(':') && !u.starts_with('/'), "{u}");
                css_urls.push(format!("/app/assets/{u}"));
            }
        }
    }
    // What the stylesheet refers to is served beside it (the grid's icon font).
    assert!(
        css_urls.iter().any(|u| u.ends_with(".woff2")),
        "{css_urls:?}"
    );
    for u in &css_urls {
        assert_eq!(b.get(u).await.status(), 200, "{u}");
    }
    for bad in [
        "/app/index.html",
        "/app/assets/nothing.js",
        "/app/..%2Fsrc%2Flib.rs",
    ] {
        assert_eq!(b.get(bad).await.status(), 404, "{bad}");
    }

    // Who is signed in, for the header and the sign-out form.
    let r = b.get("/api/session").await;
    assert_eq!(header(&r, "cache-control"), "no-store");
    let s: Value = r.json().await.unwrap();
    assert_eq!(s["user"], "This Dude", "the handle, never the email");
    assert!(!s.to_string().contains('@'), "{s}");
    assert_eq!(s["csrf"].as_str().unwrap().len(), 64, "{s}");
    assert!(s["open_questions"].is_null(), "no hub, no count");
    assert_eq!(s["stale_after_secs"], 3 * 86_400, "[limits] stale_after");
    assert_eq!(s["hosts_ttl_secs"], 120);
    assert_eq!(s["timezone"], "Asia/Dubai");
    assert_eq!(
        s["github_repos"],
        serde_json::json!(h.cfg.github.repos),
        "[github] repos"
    );
    assert_eq!(
        s["forge_links"].as_object().unwrap().len(),
        h.cfg.github.repos.len(),
        "one public link entry per configured repository"
    );
    assert_eq!(s["forge_links"]["hgl-compiler"]["owner"], "hhenson");
    assert_eq!(s["forge_links"]["hgl-compiler"]["web_base"], "");

    // The viewer credential, for this signed-in page only, never cached.
    let r = b.get("/api/viewer").await;
    assert_eq!(r.status(), 200);
    assert_eq!(header(&r, "cache-control"), "no-store");
    let v: Value = r.json().await.unwrap();
    let hgl_ai_bus::Credential::Nkey { seed, .. } =
        hgl_ai_bus::parse_credential(&text).unwrap().unwrap()
    else {
        unreachable!()
    };
    assert_eq!(v["user"], "viewer");
    assert_eq!(v["seed"], seed.as_str());
    assert_eq!(v["path"], "/telemetry/stream");

    // Without one configured, the page is told why.
    let (_p2, _h2, base2) = console(None).await;
    let (mut b2, _k2) = signed_in(&base2).await;
    let r = b2.get("/api/viewer").await;
    assert_eq!(r.status(), 503);
    let v: Value = r.json().await.unwrap();
    assert!(
        v["error"].as_str().unwrap().contains("viewer_credential"),
        "{v}"
    );
}

/// A WebSocket handshake to the hub's listener from a page of `origin`: the status line.
#[cfg(feature = "integration-tests")]
async fn handshake(port: u16, origin: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let req = format!(
        "GET /nats HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nOrigin: {origin}\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = s.read(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    text.lines().next().unwrap_or("").to_string()
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn the_hub_takes_the_consoles_pages_and_the_viewer_credential_works() {
    let Some(hub) = start_hub_with(Some(ORIGIN)) else {
        return;
    };
    let ws = hub.ws_port.unwrap();
    assert!(
        handshake(ws, ORIGIN).await.contains(" 101 "),
        "the console's own page"
    );
    let other = handshake(ws, "https://elsewhere.example.com").await;
    assert!(other.contains(" 403 "), "another site's page: {other}");

    // The credential the API hands out is the hub's viewer.
    let (_p, _h, base) = console(Some(&hub.cred_files["viewer"])).await;
    let (mut b, _key) = signed_in(&base).await;
    let v: Value = b.get("/api/viewer").await.json().await.unwrap();
    let cred = hgl_ai_bus::Credential::Nkey {
        seat: None,
        seed: v["seed"].as_str().unwrap().to_string(),
        user: None,
        // The viewer's role gives the bus its inbox prefix, its only subscriptions.
        role: Some("viewer".into()),
    };
    let admin = hgl_ai_bus::Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    admin.state_put("mode", "normal").await.unwrap();
    let viewer = hgl_ai_bus::Bus::connect_with(&hub.url, Some(cred))
        .await
        .unwrap();
    assert_eq!(
        viewer.state_get("mode").await.unwrap().unwrap().value,
        "normal"
    );
    assert!(
        viewer.state_put("mode", "drain").await.is_err(),
        "read-only"
    );
}

/// Publish sleep, then wake the reservation before the next aggregate scan.
/// Both the HTTP response and the pinned viewer use this same disposable hub.
#[cfg(feature = "integration-tests")]
async fn overlapping_bridge(admin: &hgl_ai_bus::Bus, host: &str) -> u64 {
    use hgl_ai_bus::power::{Presence, ServiceRecord};
    use hgl_ai_proto::{HostRecord, Power};
    let bridge = |stamp: &str| -> HostRecord {
        serde_json::from_value(serde_json::json!({
            "host": host, "bridge": {"id":"a", "pid":1, "upgrading":false},
            "seats": [], "memcap_gb": 8, "work_root_free_gb": 100, "updated_at": stamp
        }))
        .unwrap()
    };
    let mut presence = Presence {
        member: ServiceRecord::Bridge(Box::new(bridge("20261207T095003Z"))),
        claims: vec![],
        grace_secs: 2700,
        power: Power::Sleeping {
            since: 100,
            grace_until: 2800,
        },
        released: false,
        jobs: vec![],
        recovery: None,
    };
    let rev = admin
        .power_save("power.mobile", &presence, 0)
        .await
        .unwrap();
    let entry = admin.power_entries().await.unwrap().pop().unwrap();
    let mut aggregate = serde_json::json!([entry.advertised(entry.written)]);
    aggregate[0]["bridge"]["power_observation"] =
        serde_json::json!(entry.observation(entry.written));
    admin
        .state_put("power", &aggregate.to_string())
        .await
        .unwrap();
    admin.host_put(&bridge("20261207T095002Z")).await.unwrap();
    presence.member = ServiceRecord::Bridge(Box::new(bridge("20261207T095001Z")));
    presence.power = Power::Awake;
    admin
        .power_save("power.mobile", &presence, rev)
        .await
        .unwrap()
}

#[cfg(feature = "integration-tests")]
fn replay_bridge_snapshot(hub: &Hub, snapshot: &Value) {
    let web = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("web")
        .canonicalize()
        .unwrap();
    let vitest = web.join("node_modules/.bin/vitest");
    if !vitest.is_file() {
        eprintln!("skipped pinned viewer: run npm ci in the web checkout");
        return;
    }
    let hgl_ai_bus::Credential::Nkey { seed, .. } = &hub.creds["viewer"] else {
        unreachable!()
    };
    let (_scratch, dir, config) = vitest::prepare_vitest_scratch(&web);
    let out = std::process::Command::new(vitest)
        .args(["run", "--config"])
        .arg(config)
        .arg(web.join("src/bridge.live.test.ts"))
        .current_dir(dir)
        .env(
            "HGL_AI_LIVE_WS",
            format!("ws://127.0.0.1:{}", hub.ws_port.unwrap()),
        )
        .env("HGL_AI_LIVE_SEED", seed)
        .env("HGL_AI_LIVE_SNAPSHOT", snapshot.to_string())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn telemetry_builders_reads_bus_builders_and_build_records() {
    use axum::{Json, Router, extract::Path, http::HeaderMap, routing::get};
    use hgl_ai_bus::power::{PowerEvent, Presence, ServiceRecord};
    use hgl_ai_config::forge::{Forge, ForgeProfile, ForgeProvider};
    use hgl_ai_proto::build::{
        BUILD_VERSION, BuildJob, BuildStatus, BuilderRecord, Platform, StepStatus, StepSummary,
        Summary, Tests, reply_seat, run_key,
    };
    use hgl_ai_proto::{Kind, Note, Seat};
    use std::collections::BTreeMap;

    let Some(hub) = start_hub_with(Some(ORIGIN)) else {
        return;
    };
    let admin = hgl_ai_bus::Bus::connect_with(&hub.url, Some(hub.creds["hub-admin"].clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();

    let console_bus = hgl_ai_bus::Bus::connect_with(&hub.url, Some(hub.creds["console"].clone()))
        .await
        .unwrap();
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let mut h = Harness::new(&providers, &pem);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let forge = Router::new().route(
            "/api/v1/repos/example/hgl-ai/pulls/{number}",
            get(|Path(number): Path<u64>, headers: HeaderMap| async move {
                assert!(headers.get("authorization").is_none());
                assert!(headers.get("cookie").is_none());
                Json(serde_json::json!({
                    "number": number,
                    "title": "Builder telemetry",
                    "base": {"repo": {"private": number != 1389}}
                }))
            }),
        );
        axum::serve(listener, forge).await.unwrap();
    });
    h.cfg.github.repos = vec!["hgl-ai".into()];
    h.cfg.forge = Some(Forge {
        default_profile: Some("fixture".into()),
        profiles: BTreeMap::from([(
            "fixture".into(),
            ForgeProfile {
                provider: ForgeProvider::Forgejo,
                owner: "example".into(),
                api_base,
                web_base: "https://forge.example".into(),
                clone_url: "https://forge.example/{owner}/{repo}.git".into(),
            },
        )]),
        ..Forge::default()
    });
    let app = Arc::new(App::new(h.cfg.clone()).unwrap());
    app.set_hub(Arc::new(console_bus));
    let base = serve(app).await;
    let (mut b, _key) = signed_in(&base).await;

    let builder =
        |label: &str, platform: Platform, busy: u32, slots: u32, reachable: bool| BuilderRecord {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            pid: None,
            projected_bases: true,
            measurement_jobs: true,
            recipe_schema: None,
            power: Default::default(),
            label: label.into(),
            inbox: Seat::new(format!("builder-{label}")).unwrap(),
            platform,
            arch: "x86_64".into(),
            image_digest: None,
            executor: "local".into(),
            proxy: None,
            reachable,
            reason: (!reachable).then(|| "ssh down".into()),
            state: "active".into(),
            slots,
            busy,
            queue: None,
            change_slots: vec![],
            free_gb: Some(500),
            toolchains: BTreeMap::new(),
            missing_toolchains: Default::default(),
            sdks: None,
            hgraph_sdk_tags: None,
            provisions: Default::default(),
            updated_at: "20261207T180000Z".into(),
            restarts: None,
            outgoing: None,
            waiting: None,
            takeover_pending: false,
            step_mode: None,
            remote_boot: None,
            restart_window: None,
        };
    admin
        .builder_put(&builder("linux192", Platform::Linux, 1, 7, true))
        .await
        .unwrap();
    admin
        .builder_put(&builder("mac192", Platform::Macos, 0, 4, true))
        .await
        .unwrap();
    admin
        .builder_put(&builder("win1", Platform::Windows, 0, 2, false))
        .await
        .unwrap();
    admin.state_put("builder.mac192", "drain").await.unwrap();
    admin
        .build_put(
            "recipe.hgl-ai",
            b"repo = \"hgl-ai\"\n[[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n[[step]]\nname = \"test\"\nrun = \"cargo test\"\n",
        )
        .await
        .unwrap();

    // New running build with issue and total_steps.
    let s_new = Summary {
        reused: None,
        builder_job: true,
        slot: None,
        worktree: false,
        reoffered_from: None,
        queued_ms: None,
        queue_position: None,
        attempt: None,
        previous_attempts: Vec::new(),
        source_head: None,
        checkout_sha: None,
        tree: None,
        v: BUILD_VERSION,
        id: "20261207-180001-aaaaaa".into(),
        repo: "hgl-ai".into(),
        head: Some("1111111111111111111111111111111111111111".into()),
        base: None,
        base_sha: None,
        base_tree: None,
        dirty: false,
        host: "linux192".into(),
        platform: Platform::Linux,
        executor: "local".into(),
        proxy: None,
        requester: Some("w20".into()),
        issue: Some(23),
        status: BuildStatus::Running,
        reason: None,
        not_run_cause: None,
        recipe_rev: None,
        started_at: "20261207T180001Z".into(),
        ended_at: None,
        wall_ms: 0,
        log_dir: String::new(),
        steps: vec![
            StepSummary::new("fmt", StepStatus::Pass),
            StepSummary::new("test", StepStatus::Running),
        ],
        total_steps: Some(59),
        errors: vec![],
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: BTreeMap::new(),
        admission: None,
    };
    admin
        .build_put(&run_key(&s_new.id), &serde_json::to_vec(&s_new).unwrap())
        .await
        .unwrap();

    // Legacy running build without issue/total_steps + queued build on mac192.
    let legacy_running = serde_json::json!({
        "v": 1,
        "id": "20261207-180002-bbbbbb",
        "repo": "hgl-ai",
        "head": "2222222222222222222222222222222222222222",
        "host": "linux192",
        "platform": "linux",
        "executor": "local",
        "requester": "controller",
        "status": "running",
        "started_at": "20261207T180002Z",
        "log_dir": "",
        "steps": [{"name": "test", "status": "running"}]
    });
    let wake = overlapping_bridge(&admin, &s_new.host).await;
    let foreground_revision = admin
        .build_put(
            "run.20261207-180002-bbbbbb",
            &serde_json::to_vec(&legacy_running).unwrap(),
        )
        .await
        .unwrap();
    let queued = serde_json::json!({
        "v": 1,
        "id": "20261207-180003-cccccc",
        "repo": "hgl-ai",
        "head": "3333333333333333333333333333333333333333",
        "host": "mac192",
        "platform": "macos",
        "executor": "local",
        "requester": "w20",
        "status": "queued",
        "started_at": "20261207T180003Z",
        "log_dir": "",
        "steps": []
    });
    admin
        .build_put(
            "run.20261207-180003-cccccc",
            &serde_json::to_vec(&queued).unwrap(),
        )
        .await
        .unwrap();
    let inbox = Seat::new("builder-mac192").unwrap();
    let _consumer = admin.inbox(&inbox).await.unwrap();
    let requester = Seat::new("w20").unwrap();
    admin
        .send(&Note::new(
            requester.clone(),
            Seat::broadcast(),
            Kind::Note,
            "broadcast",
        ))
        .await
        .unwrap();
    for (id, head) in [
        (
            "20261207-180003-cccccc",
            "3333333333333333333333333333333333333333",
        ),
        (
            "20261207-180004-dddddd",
            "4444444444444444444444444444444444444444",
        ),
        (
            "20261207-180005-eeeeee",
            "5555555555555555555555555555555555555555",
        ),
        (
            "20261207-180006-ffffff",
            "6666666666666666666666666666666666666666",
        ),
    ] {
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            v: BUILD_VERSION,
            id: id.into(),
            repo: "hgl-ai".into(),
            head: head.into(),
            base: None,
            issue: 23,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(id).unwrap(),
            notify: None,
            requester: requester.to_string(),
            train_base: vec![],
        };
        let mut note = Note::new(
            requester.clone(),
            inbox.clone(),
            Kind::Build,
            serde_json::to_string(&job).unwrap(),
        );
        note.repo = Some(job.repo.clone());
        note.head = Some(job.head.clone());
        note.issue = job.issue;
        let sent = admin.send(&note).await.unwrap();
        // Neither a trimmed run nor a delivery retired by a handoff may
        // reappear as pending while the old inbox has yet to pull it.
        if id.ends_with("eeeeee") {
            let key = run_key(id);
            admin
                .build_put(&key, &serde_json::to_vec(&queued).unwrap())
                .await
                .unwrap();
            admin.build_del(&key).await.unwrap();
        } else if id.ends_with("ffffff") {
            let moved = hgl_ai_proto::build::BuildMove {
                through: sent.seq,
                job,
                from: Some("mac192".into()),
                to: Some("spare".into()),
            };
            admin
                .state_put(
                    &hgl_ai_proto::build::move_key(id),
                    &serde_json::to_string(&moved).unwrap(),
                )
                .await
                .unwrap();
        }
    }
    // A long build can outlive more than 200 other runs.
    for number in 0..201 {
        let mut ended = s_new.clone();
        ended.id = format!("20261207-181000-{number:06x}");
        ended.status = BuildStatus::Pass;
        admin
            .build_put(&run_key(&ended.id), &serde_json::to_vec(&ended).unwrap())
            .await
            .unwrap();
    }
    admin
        .state_put("prs", "# taskpr\thgl-ai\t23\t1389\nhgl-ai\t1390\t2222222222222222222222222222222222222222\topen\t-\t0\t-\t20261207T180002Z\n")
        .await
        .unwrap();

    let resp = b.get("/api/telemetry/builders").await;
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    let builders = v["builders"].as_array().unwrap();
    assert_eq!(builders.len(), 3);
    assert_eq!(builders[0]["label"], "linux192");
    assert_eq!(builders[0]["power_observation"]["source"], "hosts");
    assert!(
        builders[0]["power_observation"]["revision"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(builders[0]["state"], "active");
    assert_eq!(builders[0]["busy"], 1);
    assert_eq!(builders[0]["slots"], 7);
    assert_eq!(builders[0]["running"].as_array().unwrap().len(), 2);
    assert_eq!(builders[0]["running"][0]["pr"], 1389);
    assert_eq!(builders[0]["running"][0]["title"], "Builder telemetry");
    assert_eq!(builders[0]["running"][0]["current_step"], "test");
    assert_eq!(builders[0]["running"][0]["step_index"], 2);
    assert_eq!(builders[0]["running"][0]["total_steps"], 59);
    // Legacy build derives total_steps from stored recipe.hgl-ai.
    assert_eq!(builders[0]["running"][1]["current_step"], "test");
    assert_eq!(builders[0]["running"][1]["pr"], 1390);
    assert!(builders[0]["running"][1]["title"].is_null());
    assert_eq!(builders[0]["running"][1]["step_index"], 1);
    assert_eq!(builders[0]["running"][1]["total_steps"], 2);

    assert_eq!(builders[1]["label"], "mac192");
    assert_eq!(builders[1]["state"], "draining");
    assert_eq!(builders[1]["queue_depth"], 2);
    assert_eq!(builders[1]["running"].as_array().unwrap().len(), 0);
    assert_eq!(v["queued"][1]["id"], "20261207-180004-dddddd");
    assert_eq!(v["queued"][1]["requester"], "w20");

    assert_eq!(builders[2]["label"], "win1");
    assert_eq!(builders[2]["state"], "unreachable");
    assert_eq!(builders[0]["running"][1]["builder_job"], false);
    assert_eq!(builders[0]["running"][1]["status"], "running");
    assert_eq!(builders[0]["running"][1]["revision"], foreground_revision);
    replay_bridge_snapshot(&hub, &v);
    let bridge = &v["bridge_power"][hgl_ai_proto::bridge_key(&s_new.host, "a")];
    assert_eq!(bridge["power_observation"]["source"], "hosts");
    assert_eq!(bridge["alternate"]["power_observation"]["source"], "power");
    assert_eq!(bridge["alternate"]["power_observation"]["revision"], wake);

    // An older reservation can coexist with a direct heartbeat for the same lane.
    // Each advertisement must carry the observation that supplied its power.
    let direct = builders[0]["power_observation"].clone();
    let lease = admin
        .lock_acquire("builder.linux192", "fixture")
        .await
        .unwrap();
    let mut older = builder("linux192", Platform::Linux, 1, 7, true);
    older.updated_at = "20261207T175959Z".into();
    let presence = Presence {
        member: ServiceRecord::Builder(Box::new(older)),
        claims: vec![lease.claim()],
        grace_secs: 2700,
        power: Default::default(),
        released: false,
        jobs: vec![],
        recovery: None,
    };
    for event in [PowerEvent::Heartbeat, PowerEvent::Sleep] {
        admin
            .power_event("fixture", presence.clone(), event)
            .await
            .unwrap();
    }
    let reservation = admin
        .power_entries()
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.key == "power.fixture")
        .unwrap();
    let mut reconciled = s_new;
    reconciled.status = BuildStatus::Stopped;
    reconciled.reason = Some("owner restarted".into());
    admin
        .build_put(
            &run_key(&reconciled.id),
            &serde_json::to_vec(&reconciled).unwrap(),
        )
        .await
        .unwrap();
    let resp = b.get("/api/telemetry/builders").await;
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    let running = v["builders"][0]["running"].as_array().unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0]["id"], legacy_running["id"]);
    let rows = v["builders"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["label"], "linux192");
    assert_eq!(rows[0]["power"], "awake");
    assert_eq!(rows[0]["power_observation"], direct);
    assert_eq!(rows[1]["label"], "linux192");
    assert_eq!(rows[1]["power"], "sleeping");
    assert_eq!(
        rows[1]["power_observation"],
        serde_json::json!(reservation.observation(reservation.written))
    );
    assert_eq!(running[0]["status"], "running");
    assert_eq!(rows[1]["running"], serde_json::json!([]));

    // A tied heartbeat stamp favors the reservation. Only its row carries
    // the job, with the same run revision underneath the pause.
    let mut tied = builder("linux192", Platform::Linux, 1, 7, true);
    tied.updated_at = "20261207T175959Z".into();
    admin.builder_put(&tied).await.unwrap();
    let resp = b.get("/api/telemetry/builders").await;
    assert_eq!(resp.status(), 200);
    let tied: Value = resp.json().await.unwrap();
    let rows = tied["builders"].as_array().unwrap();
    assert_eq!(rows[0]["power_observation"]["source"], "hosts");
    assert_eq!(rows[0]["running"], serde_json::json!([]));
    assert_eq!(
        rows[1]["power_observation"],
        v["builders"][1]["power_observation"]
    );
    assert_eq!(rows[1]["running"][0]["status"], "paused");
    assert_eq!(rows[1]["running"][0]["revision"], running[0]["revision"]);
}
