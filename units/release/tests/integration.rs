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
    git::{Copy, Remote},
    sources::{Forge, Pin},
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;
#[path = "support/github.rs"]
mod github;
#[path = "support/key.rs"]
mod key;
#[path = "support/pages.rs"]
mod pages;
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

    // It prepares what the host file names, from the next read of it, and without the
    // address of GitHub nothing.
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
    assert!(refused.contains("[release.public]"), "{refused}");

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

/// v2's `real_git_push_creates_only_a_missing_tag` and
/// `real_git_moves_a_branch_only_from_the_expected_commit`. A plain push would take a branch
/// that was set back in the meantime.
#[tokio::test]
async fn v2_a_push_moves_a_ref_only_from_where_it_was_seen() {
    let dir = OwnedDir::new("release-push").unwrap();
    let web = Web::start(dir.path());
    let repo = web.repository("some", "lib");
    let commit = |name: &str| repo.commit(&[("FILE", name)], name);
    let (base, seen, next) = (commit("base"), commit("seen"), commit("next"));
    repo.git(&["checkout", "--quiet", "--detach", &seen]);
    let beyond = commit("beyond");
    repo.git(&["branch", "beyond"]);
    web.publish(&repo);

    let origin = dir.path().join("served/some/lib.git");
    let git = |args: &[&str]| web::git(&origin, args);
    let remote = Remote {
        url: origin.to_str().unwrap().into(),
        authorization: None,
        main: "main".into(),
    };
    let wait = std::time::Duration::from_secs(60);
    let copy = Copy::at(dir.path().join("copy.git"), wait);
    copy.fetch(&remote).await.unwrap();
    let name = "refs/heads/b";
    let push = |to: &str, from: &str| {
        let (copy, remote, to, from) = (&copy, &remote, to.to_owned(), from.to_owned());
        async move { copy.push(remote, name, &to, Some(&from)).await }
    };
    git(&["update-ref", name, &seen]);
    push(&next, &seen).await.unwrap();
    assert_eq!(git(&["rev-parse", name]), next);
    // It went on elsewhere, or was set back.
    for held in [&beyond, &base] {
        git(&["update-ref", name, held]);
        assert!(push(&next, &seen).await.is_err(), "{held}");
        assert_eq!(git(&["rev-parse", name]), *held);
    }
    // From where it is, but not forward.
    git(&["update-ref", name, &next]);
    let error = push(&seen, &next).await.unwrap_err().to_string();
    assert!(error.contains("does not follow"), "{error}");
    assert_eq!(git(&["rev-parse", name]), next);

    let tag = "refs/tags/1.0";
    copy.push(&remote, tag, &next, None).await.unwrap();
    assert!(copy.push(&remote, tag, &seen, None).await.is_err());
    assert_eq!(git(&["rev-parse", tag]), next);
}

/// The whole proof by the real program, over HTTP and real Git, on a GitHub on the loopback
/// address: the App's key signs, each token is used by the API and by Git, and none stays.
#[test]
fn the_proof_runs_over_http_and_git() {
    let dir = OwnedDir::new("release-proof").unwrap();
    let hub = pages::Pages::start(dir.path(), "a-scratch");
    let key = key::File::new(0o600);
    let host = dir.path().join("host.toml");
    let copies = dir.path().join("copies");
    let text = format!(
        "[release]\ncopies = {copies:?}\n\
         [release.github]\napp_id = 7\nkey_file = {:?}\n\
         [release.public]\nowner = \"some\"\napi_base = \"{}\"\nweb_base = \"{}\"\n",
        key.path(),
        hub.api(),
        hub.web(),
    );
    fs::write(&host, text).unwrap();
    let trace = dir.path().join("trace");
    let proof = || {
        let mut command = Command::new(program());
        command
            .env("HGL_AI_HOST_FILE", &host)
            .env("GIT_TRACE_CURL", &trace)
            .env("GIT_TRACE_REDACT", "0")
            .args(["release", "github-proof", "a-scratch"]);
        command.output().unwrap()
    };
    let before = hub.git(&["rev-parse", "main"]);
    let done = proof();
    let shown = String::from_utf8(done.stdout).unwrap();
    assert!(
        done.status.success(),
        "{shown}{:?}",
        String::from_utf8(done.stderr)
    );
    assert_eq!(shown.lines().count(), 14, "{shown}");
    assert!(
        shown.lines().all(|line| line.starts_with("proved")),
        "{shown}"
    );
    hub.git(&["merge-base", "--is-ancestor", &before, "main"]);
    let workflow = hub.git(&["show", "main:.github/workflows/hgl-ai-proof.yml"]);
    assert!(workflow.contains("workflow_dispatch"), "{workflow}");
    let left = hub.git(&["for-each-ref", "--format=%(refname)"]);
    assert_eq!(left, "refs/heads/main");

    // A push that GitHub refuses says why, and moves nothing.
    hub.close();
    let main = hub.git(&["rev-parse", "main"]);
    let refused = proof();
    assert_eq!(refused.status.code(), Some(1));
    let shown = String::from_utf8(refused.stdout).unwrap();
    assert!(
        shown.contains("sync: ") && shown.contains("hook declined"),
        "{shown}"
    );
    assert_eq!(hub.git(&["rev-parse", "main"]), main);

    // No token is in a file, also where a trace was asked for.
    assert!(!trace.exists());
    let marks = pages::marks_of_a_token();
    let mut open = vec![copies];
    let mut read = 0;
    while let Some(at) = open.pop() {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path);
                continue;
            }
            let held = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            assert!(marks.iter().all(|m| !held.contains(m)), "{path:?}");
            read += 1;
        }
    }
    assert!(read > 0);
}
