//! A sign-in on the unit's program and the real hub, with the rights that the contracts give it.

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::Arc,
};

use hgl_ai_console::program::Console;
use hgl_ai_kit::{
    Hub, UtcClock, command,
    testing::{hub_process::OwnedDir, layout::LaidOut},
};

use super::{Daemon, layout, program};

#[path = "../../tests/support/signin.rs"]
pub mod common;
use common::*;

/// What [`the_program`] says before the program's own output.
const SAYS: &str = "-- the program says --";
const ARGS: &str = "CONSOLE_TEST_ARGS";

/// The program for the tests below, in a process of its own: all of it but `main`, which
/// judges each directory above the host file. A builder's temporary directory lies below one
/// of mode 775, and nowhere else may a step write, so this judges the test's own alone.
#[test]
#[ignore = "started by the tests below"]
fn the_program() {
    let Ok(args) = std::env::var(ARGS) else {
        return;
    };
    let file = std::path::PathBuf::from(std::env::var_os("HGL_AI_HOST_FILE").unwrap());
    let top = file.parent().unwrap().canonicalize().unwrap();
    hgl_ai_kit::log::init("warn");
    println!("\n{SAYS}");
    let args: Vec<String> = args.split(' ').map(str::to_owned).collect();
    let code = command::run(
        &Console::below(&top),
        &args,
        &mut std::io::empty(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    // Before the test runner says more.
    std::process::exit(code);
}

fn console(h: &Harness, args: &str) -> Command {
    let mut run = Command::new(std::env::current_exe().unwrap());
    run.args(["--ignored", "--exact", "--nocapture", "signin::the_program"])
        .env("HGL_AI_HOST_FILE", &h.file)
        .env(ARGS, args)
        // As a program's main thread has it. A test's thread has 2 MiB.
        .env("RUST_MIN_STACK", "8388608");
    run
}

pub fn start(h: &Harness) -> (Daemon, String) {
    let mut daemon = Daemon(console(h, "serve").stdout(Stdio::piped()).spawn().unwrap());
    let stdout = BufReader::new(daemon.0.stdout.take().unwrap());
    let mut lines = stdout.lines().map(Result::unwrap);
    assert!(lines.any(|line| line == SAYS), "it did not start");
    let said = lines.next().expect("the page's address");
    let base = said.strip_prefix("the page is at ").expect(&said);
    (daemon, base.trim_end_matches('/').to_owned())
}

/// The program that is shipped has no such way: it takes no users from below a directory that
/// others can write, where the tests' own takes them.
#[cfg(unix)]
#[tokio::test]
async fn the_shipped_program_judges_the_directories_above_the_host_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let open = tempfile::tempdir().unwrap();
    fs::set_permissions(open.path(), fs::Permissions::from_mode(0o775)).unwrap();
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let own = tempfile::tempdir_in(&open).unwrap();
    let h = Harness::within(own, &providers, &pem, "");
    let refused = |mut run: Command| {
        let run = run.output().unwrap();
        assert!(!run.status.success(), "{run:?}");
        String::from_utf8(run.stderr).unwrap()
    };
    let mut shipped = Command::new(program());
    shipped.env("HGL_AI_HOST_FILE", &h.file).arg("passkeys");
    let said = refused(shipped);
    // It names the first such directory from the root on: this one, or one above it.
    let top = open.path().canonicalize().unwrap();
    let dir = top.ancestors().find(|dir| {
        let named = format!("console: {}: ", dir.display());
        said.lines().any(|line| line.starts_with(&named))
    });
    let dir = dir.unwrap_or_else(|| panic!("it names no directory: {said}"));
    assert!(said.contains("change who may sign in"), "{said}");
    eprintln!("the shipped program refuses {}", dir.display());

    let said = refused(console(&h, "passkeys"));
    assert!(said.contains("no passkey was registered there"), "{said}");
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
    let h = Harness::on(&providers, &pem, &hub);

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
    let second = futures::StreamExt::next(&mut watch).await.unwrap().unwrap();
    assert_ne!(second.name, doc.name);

    // A lost device's passkey is taken off beside the service, and its sign-in ends.
    let (mut lost, _) = signed_in(&base).await;
    let ran = |args: &str| {
        let run = console(&h, args).output().unwrap();
        assert!(run.status.success(), "{run:?}");
        let text = String::from_utf8(run.stdout).unwrap();
        let (_, said) = text.split_once(SAYS).unwrap();
        serde_json::from_str::<serde_json::Value>(said).unwrap()
    };
    let all = ran("--json passkeys");
    assert_eq!(all.as_array().unwrap().len(), 2, "{all}");
    assert_eq!(lost.get("/api/session").await.status(), 200);
    ran(&format!(
        "--json passkeys remove {}",
        all[1]["id"].as_str().unwrap()
    ));
    assert_eq!(lost.get("/api/session").await.status(), 401);
    assert_eq!(b.get("/api/session").await.status(), 200);

    // One sign-in alone is revoked beside the service, with the rights that it has.
    let id = second.name.strip_prefix(sessions).unwrap();
    let listed = ran("--json sessions");
    assert!(
        listed.as_array().unwrap().iter().any(|s| s["id"] == id),
        "{listed}"
    );
    assert_eq!(fresh.get("/api/session").await.status(), 200);
    let gone = ran(&format!("--json sessions revoke {id}"));
    assert_eq!(gone["signed_out"], true, "{gone}");
    assert_eq!(fresh.get("/api/session").await.status(), 401);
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
        (
            "passkey.test.mjs",
            include_str!("../../tests/passkey.test.mjs"),
        ),
        ("proof.js", include_str!("../../web/proof.js")),
        ("session.js", include_str!("../../web/session.js")),
        (
            "session.test.mjs",
            include_str!("../../tests/session.test.mjs"),
        ),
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
