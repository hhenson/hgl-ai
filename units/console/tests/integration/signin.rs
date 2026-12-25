//! A sign-in on the real program and hub, with the rights that the contracts give it.

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::Arc,
};

use hgl_ai_console::settings::Live;
use hgl_ai_kit::{
    Hub, UtcClock,
    testing::{hub_process::OwnedDir, layout::LaidOut},
};

use super::{Daemon, layout, program};

#[path = "../support/signin.rs"]
pub mod common;
use common::*;

/// A [`Harness`] for the real program, which judges each directory from the root on. A
/// builder's temporary directory lies below its work directory of mode 775, and the program
/// rightly takes no users from there. So this takes the first place that the program accepts,
/// and names what was refused.
pub fn guarded(providers: &Providers, apple_pem: &str, more: &str) -> Harness {
    let mut refused = Vec::new();
    for place in [std::env::temp_dir(), "/tmp".into(), "/var/tmp".into()] {
        let dir = match tempfile::tempdir_in(&place) {
            Ok(dir) => dir,
            Err(e) => {
                refused.push(format!("{}: {e}", place.display()));
                continue;
            }
        };
        let h = Harness::within(dir, providers, apple_pem, more);
        let detail = Live::at(h.file.clone()).check().detail;
        let Some((why, _)) = detail.split_once("; in force") else {
            return h;
        };
        eprintln!("no host file in {}: {why}", place.display());
        refused.push(format!("{}: {why}", place.display()));
    }
    panic!("no place for the host file: {refused:#?}");
}

pub fn start(h: &Harness) -> (Daemon, String) {
    let mut daemon = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &h.file)
            .args(["serve"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut said = String::new();
    let mut stdout = BufReader::new(daemon.0.stdout.take().unwrap());
    stdout.read_line(&mut said).unwrap();
    let base = said
        .trim_end()
        .strip_prefix("the page is at ")
        .expect(&said);
    (daemon, base.trim_end_matches('/').to_owned())
}

#[tokio::test]
async fn a_restart_keeps_the_sign_in_and_a_sign_out_ends_it() {
    let live = LaidOut::start(&layout(), &["console"]).await;
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("console.nk");
    fs::write(&key, live.credential("console").render()).unwrap();
    let hub = format!("hub = {{ url = {:?}, credential = {key:?} }}", live.url());
    let h = guarded(&providers, &pem, &hub);

    let (daemon, base) = start(&h);
    let (mut b, mut passkey) = signed_in(&base).await;
    // The session is a document of the console's own, without what the cookie holds and
    // without the page key: agents read the hub.
    let own = live.connect("console", Arc::new(UtcClock)).await.unwrap();
    let sessions = "doc.console.session.";
    let mut watch = own.doc_watch_all(sessions).await.unwrap();
    let doc = futures::StreamExt::next(&mut watch).await.unwrap().unwrap();
    assert_eq!(doc.value["user"], "owner@example.com");
    let (id, _) = b.jar["hgl_v3_session"].split_once('.').unwrap();
    let page_key = b.key.as_deref().unwrap();
    for secret in [id, page_key] {
        assert!(!doc.name.contains(secret) && !doc.value.to_string().contains(secret));
    }

    drop(daemon);
    let (_daemon, base) = start(&h);
    b.base = base.clone();
    // The cookie and the page key go on together, and neither alone.
    assert_eq!(b.get("/api/session").await.status(), 200);
    let alone = b.cookies_alone().get("/api/session").await;
    assert_eq!(alone.status(), 401);
    // The passkey is known too.
    let mut fresh = Browser::new(&base);
    assert_eq!(sign_in(&mut fresh, &mut passkey).await.status(), 200);

    // A lost device's passkey is taken off beside the service, and its sign-in ends.
    let (mut lost, _) = signed_in(&base).await;
    let passkeys = |args: &[&str]| {
        let run = Command::new(program())
            .env("HGL_AI_HOST_FILE", &h.file)
            .args(["--json", "passkeys"])
            .args(args)
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        serde_json::from_slice::<serde_json::Value>(&run.stdout).unwrap()
    };
    let all = passkeys(&[]);
    assert_eq!(all.as_array().unwrap().len(), 2, "{all}");
    assert_eq!(lost.get("/api/session").await.status(), 200);
    passkeys(&["remove", all[1]["id"].as_str().unwrap()]);
    assert_eq!(lost.get("/api/session").await.status(), 401);
    assert_eq!(b.get("/api/session").await.status(), 200);

    let r = b.post_form("/auth/signout", &[], Some(ORIGIN)).await;
    assert_eq!(r.status(), 303);
    while let Some(next) = futures::StreamExt::next(&mut watch).await {
        let next = next.unwrap();
        if next.name == doc.name && next.is_deleted() {
            return;
        }
    }
    panic!("the watch ended");
}

/// What the page's other parts get of the sign-in, and what the scripts keep of it, in node,
/// on the files as they are embedded.
#[test]
fn the_sign_in_as_the_page_has_it() {
    let dir = OwnedDir::new("console-session").unwrap();
    for (name, text) in [
        ("key.js", include_str!("../../web/key.js")),
        ("passkey.js", include_str!("../../web/passkey.js")),
        ("passkey.test.mjs", include_str!("../passkey.test.mjs")),
        ("proof.js", include_str!("../../web/proof.js")),
        ("session.js", include_str!("../../web/session.js")),
        ("session.test.mjs", include_str!("../session.test.mjs")),
        ("package.json", r#"{ "type": "module" }"#),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }
    let run = Command::new("node")
        .args(["--test", "session.test.mjs", "passkey.test.mjs"])
        .current_dir(dir.path())
        .output()
        .expect("node");
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
}
