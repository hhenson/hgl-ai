#![cfg(feature = "integration")]
//! Real `hgl-ai-release` executable and live JetStream hub.

use std::{
    fs,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use hgl_ai_release::{
    List,
    figures::Live,
    forge::{Fleet, Settings},
    sources::{Forge, Pin},
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;
#[path = "support/web.rs"]
mod web;
use web::{TOKEN, Web};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn layout() -> Layout {
    let hubs = CONTRACTS
        .iter()
        .filter(|(name, _)| name.ends_with("/hub.toml"));
    let hubs: Vec<_> = hubs
        .map(|(name, text)| (name.clone(), text.clone()))
        .collect();
    Layout::from_files(&hubs).unwrap()
}

/// The unit's program: in the pack's `bin/` where this test runs from its `tests/`.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-release")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-release").into()
    }
}

/// The service answers with its own credential, and `status` reads with the caller's.
#[tokio::test]
async fn live_service_and_commands() {
    let live = LaidOut::start(&layout(), &["release", "operator"]).await;
    let dir = OwnedDir::new("release").unwrap();
    let keep = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, live.credential(name).render()).unwrap();
        path
    };
    let (service, operator) = (keep("release"), keep("operator"));
    let host_file = |name: &str, text: String| {
        let path = dir.path().join(name);
        fs::write(&path, text).unwrap();
        path
    };
    let url = live.url();
    let served = host_file(
        "served.toml",
        format!("[release.hub]\nurl = {url:?}\ncredential = {service:?}\n"),
    );
    // The caller's file has no table of the unit.
    let called = host_file(
        "called.toml",
        format!("[hub]\nurl = {url:?}\ncredential = {operator:?}\n"),
    );
    let run = |args: &[&str], host_file: &PathBuf| {
        let mut command = Command::new(program());
        command.env("HGL_AI_HOST_FILE", host_file).args(args);
        command.output().unwrap()
    };

    // The plan needs no settings, so no hub.
    let missing = dir.path().join("missing.toml");
    let plan = run(&["--json", "release", "plan", "hgl_std"], &missing);
    assert!(plan.status.success(), "{plan:?}");
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["cut"], "main");
    assert_eq!(run(&["release"], &missing).status.code(), Some(2));
    assert_eq!(run(&["release", "status"], &missing).status.code(), Some(1));

    let _daemon = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &served)
            .arg("serve")
            .spawn()
            .unwrap(),
    );
    // The hub keeps the request until the service has started and answers it.
    let hub = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let until = hub.clock().now() + Duration::minutes(2);
    let asked = Draft::new("req.release.health", json!({}));
    let Answer::Reply(reply) = hub.request(asked, until).await.unwrap() else {
        panic!("no answer")
    };
    let health = Reply::of(&reply.body).unwrap().1.value.unwrap();
    let checks = health["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "list" && c["level"] == "ok"),
        "{health}"
    );

    // It prepares what the host file names, from the next read of it, and without a GitHub
    // client nothing.
    let prepare = || {
        let asked = run(&["release", "prepare", "hgraph", "--wait", "2m"], &called);
        assert_eq!(asked.status.code(), Some(1), "{asked:?}");
        String::from_utf8(asked.stderr).unwrap()
    };
    let refused = prepare();
    assert!(refused.contains("does not release hgraph yet"), "{refused}");
    let text = fs::read_to_string(&served).unwrap();
    let serves = "[release.prepare]\nserves = [\"hgraph\"]\n";
    fs::write(&served, format!("{text}{serves}")).unwrap();
    let refused = prepare();
    assert!(refused.contains("hgl-ai#4349"), "{refused}");

    let path = "release/doc.release.run.v1.examples/ok/stopped.json";
    let stopped: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
    let unit = live.connect("release", Arc::new(UtcClock)).await.unwrap();
    unit.doc_create("doc.release.run.hgraph", stopped)
        .await
        .unwrap();
    let status = run(&["release", "status"], &called);
    assert!(status.status.success(), "{status:?}");
    let text = String::from_utf8(status.stdout).unwrap();
    assert!(text.contains("    hgl-ai release again hgraph\n"), "{text}");
}

/// The unit's copy of a repository, by real Git from a server that wants the token.
#[tokio::test]
async fn the_forge_is_read_by_git_and_by_its_api() {
    let dir = OwnedDir::new("release-forge").unwrap();
    let web = Web::start(dir.path());
    let repo = web.repository("some", "hgraph");
    let first = repo.commit(&[("VERSION", "1\n")], "First\n\nMore words");
    repo.git(&["tag", "-a", "-m", "a tag", "0.9.41"]);
    let pinned = "0123456789abcdef0123456789abcdef01234567";
    let url = "https://github.example/some/hgl_spec.git";
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{pinned},ext/spec"),
    ]);
    let modules = format!("[submodule \"s.p\"]\n\tpath = ext/spec\n\turl = {url}\n");
    let second = repo.commit(&[(".gitmodules", &modules)], "Pin (#7)");
    web.publish(&repo);

    let token = dir.path().join("token");
    fs::write(&token, format!("{TOKEN}\n")).unwrap();
    let copies = dir.path().join("copies");
    let list = Arc::new(List::own().unwrap());
    let fleet = |token: &PathBuf| {
        let settings = Settings {
            api_base: format!("{}/api/v1", web.address()),
            owner: "some".into(),
            main: "main".into(),
            token_file: token.to_str().unwrap().into(),
        };
        let figures = Arc::new(Live::new(None));
        Fleet::new(settings, copies.clone(), figures, list.clone()).unwrap()
    };
    let forge = fleet(&token);
    let seen = forge.look("hgraph").await.unwrap();
    assert_eq!(
        (&seen.main, &seen.tags[..]),
        (&second, &["0.9.41".into()][..])
    );
    let line = forge.line("hgraph", &seen.main).await.unwrap();
    let words: Vec<_> = line.iter().map(|l| (&*l.commit, &*l.subject)).collect();
    assert_eq!(words, [(&*first, "First"), (&*second, "Pin (#7)")]);
    let files = [
        (&*first, "VERSION"),
        (&*first, ".gitmodules"),
        (&*second, "VERSION"),
    ];
    let texts = forge.texts("hgraph", &files).await.unwrap();
    assert_eq!(texts, [Some("1\n".into()), None, Some("1\n".into())]);
    let pin = Pin {
        path: "ext/spec".into(),
        commit: pinned.into(),
        url: Some(url.into()),
    };
    assert_eq!(forge.pins("hgraph", &second).await.unwrap(), [pin]);
    assert!(forge.pins("hgraph", &first).await.unwrap().is_empty());
    assert_eq!(forge.title("hgraph", 7).await.unwrap(), "Pin the spec");
    assert!(forge.title("hgraph", 8).await.is_err());

    // What the forge has next; a tag that is gone is gone here too. A stopped fetch left
    // the copy locked.
    let third = repo.commit(&[("VERSION", "2\n")], "Third");
    repo.git(&["tag", "-d", "0.9.41"]);
    web.publish(&repo);
    let copy = copies.join("hgraph.git");
    fs::write(copy.join("refs/forge/main.lock"), "").unwrap();
    let seen = forge.look("hgraph").await.unwrap();
    assert_eq!((&seen.main, seen.tags.len()), (&third, 0));

    // Without the token the forge does not answer: the copy stays, and no error or file
    // has the token or the address.
    let other = dir.path().join("other");
    fs::write(&other, "not-it").unwrap();
    let error = format!("{:#}", fleet(&other).look("hgraph").await.unwrap_err());
    assert!(
        !error.contains("127.0.0.1") && !error.contains("not-it"),
        "{error}"
    );
    assert_eq!(forge.line("hgraph", &third).await.unwrap().len(), 3);
    let config = fs::read_to_string(copy.join("config")).unwrap();
    assert!(
        !config.contains(TOKEN) && !config.contains("127.0.0.1"),
        "{config}"
    );
}
