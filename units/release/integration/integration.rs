#![cfg(feature = "integration")]
//! Real `hgl-ai-release` executable and live JetStream hub.

use std::{
    fs,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

use chrono::Duration;
use futures::StreamExt as _;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, UtcClock,
    hub::{
        memory::MemoryHub,
        relay::{NOTE_TOKEN_ENV, RELAY_ENV},
    },
    key_token,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use hgl_ai_release::{
    List,
    figures::Live,
    forge::{Fleet, Settings},
    git::{Copies, Remote, Shelf},
    github::{
        Client,
        http::{Get, Got, Http, Transport as _},
    },
    sources::{Forge, Pin, Wrong},
    sync::Syncer,
};
use serde_json::{Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;
#[path = "../tests/support/github.rs"]
mod github;
#[path = "../tests/support/key.rs"]
mod key;
#[path = "../tests/support/pages.rs"]
mod pages;
#[path = "../tests/support/web.rs"]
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
fn program() -> Command {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let program: PathBuf = if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-release")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-release").into()
    };
    let mut command = Command::new(program);
    // A turn has them, and the program is to go to this test's hub.
    command.env_remove(RELAY_ENV).env_remove(NOTE_TOKEN_ENV);
    command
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
    let list = host_file("list.toml", include_str!("../release.toml").into());
    let rules = "[github.gate]\n[landing]\noverriders = []\n\
                 revoked = [{ identity = \"bridge.host-a\", through_seq = 7 }]\n";
    let landing = host_file("landing.toml", rules.into());
    let served = host_file(
        "served.toml",
        format!(
            "[release]\nlist = {list:?}\nlanding = {landing:?}\n\
             [release.hub]\nurl = {url:?}\ncredential = {service:?}\n"
        ),
    );
    // The caller's file has no table of the unit.
    let called = host_file(
        "called.toml",
        format!("[hub]\nurl = {url:?}\ncredential = {operator:?}\n"),
    );
    let run = |args: &[&str], host_file: &PathBuf| {
        let mut command = program();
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
        program()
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
    let revoked = checks.iter().find(|c| c["name"] == "landing").unwrap();
    assert_eq!(revoked["detail"], "bridge.host-a through 7", "{health}");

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

    // Nor does it sync what the host file does not name.
    let sync = |repo: &str| run(&["release", "sync", repo, "--wait", "2m"], &called);
    let asked = sync("hgl_spec");
    let refused = String::from_utf8(asked.stderr).unwrap();
    assert!(refused.contains("does not sync hgl_spec"), "{refused}");
    let text = fs::read_to_string(&served).unwrap();
    let serves = "[release.sync]\nserves = [\"hgl_spec\"]\n\
                  retry_every = \"1s\"\nretry_for = \"1s\"\n";
    fs::write(&served, format!("{text}{serves}")).unwrap();
    let asked = sync("hgl_spec");
    assert!(asked.status.success(), "{asked:?}");
    // There is no forge here, so it stops, and by its own rights the service says so.
    let unit = live.connect("release", Arc::new(UtcClock)).await.unwrap();
    let record = format!("doc.release.stops.sync.{}", key_token("hgl_spec").unwrap());
    let mut record = unit.doc_watch(&record).await.unwrap();
    let row = loop {
        let doc = record.next().await.unwrap().unwrap();
        let row = doc.value["stops"][0].clone();
        if row["told"] == true {
            break row;
        }
    };
    let id = row["id"].as_str().unwrap();
    let event = unit.fetch(id).await.unwrap().unwrap();
    assert_eq!(
        (event.env.kind.as_str(), &event.body),
        ("evt.release.stopped", &row["body"])
    );
    assert_eq!(
        (&event.body["cause"], &event.body["of"]),
        (&json!("limit"), &json!("read-forge"))
    );

    let path = "release/doc.release.run.v1.examples/ok/stopped.json";
    let stopped: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
    unit.doc_create("doc.release.run.hgraph", stopped)
        .await
        .unwrap();
    let status = run(&["release", "status", "--wait", "2m"], &called);
    assert!(status.status.success(), "{status:?}");
    let text = String::from_utf8(status.stdout).unwrap();
    assert!(text.contains("    hgl-ai release again hgraph\n"), "{text}");
    // How the sync stands is the service's word. There is no forge here to sync from.
    let spec = text.split("hgl_spec: only synced\n").nth(1).unwrap();
    assert!(spec.starts_with("  sync: "), "{text}");
    assert!(!spec.contains("How the sync stands is not known"), "{text}");
    assert!(
        text.contains("\nhgl_core: only synced\n  sync: not synced: "),
        "{text}"
    );
    // The caller may read what was taken in from GitHub, here nothing.
    let intake = run(&["release", "intake"], &called);
    assert!(intake.status.success(), "{intake:?}");
    let text = String::from_utf8(intake.stdout).unwrap();
    assert!(text.contains("nothing was taken in"), "{text}");

    // The ways past a stop, with the rights that the hub gives to each side.
    let again = run(&["release", "again", "hgraph", "--wait", "2m"], &called);
    assert!(again.status.success(), "{again:?}");
    // A publishing run cannot be abandoned without reading the forge for its final tag.
    let ends = ["release", "abandon", "hgraph", "0.9.42", "--wait", "2m"];
    let ends = run(&ends, &called);
    assert_eq!(ends.status.code(), Some(1), "{ends:?}");
    let refused = String::from_utf8(ends.stderr).unwrap();
    assert!(refused.contains("the forge cannot be read"), "{refused}");
    let doc = unit
        .doc_get("doc.release.run.hgraph")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["state"], "publishing");
    // Before publication (no tag on GitHub), abandon needs no forge read.
    let mut preparing = doc.value;
    preparing["state"] = json!("preparing");
    preparing["steps"] = json!([]);
    unit.doc_update("doc.release.run.hgraph", preparing, doc.revision)
        .await
        .unwrap();
    let ends = ["release", "abandon", "hgraph", "0.9.42", "--wait", "2m"];
    let ends = run(&ends, &called);
    assert!(ends.status.success(), "{ends:?}");
    let doc = unit.doc_get("doc.release.run.hgraph").await.unwrap();
    assert_eq!(doc.unwrap().value["state"], "abandoned");
    let skip = "release override skip no-such-message --reason test --wait 2m";
    let skip = run(&skip.split(' ').collect::<Vec<_>>(), &called);
    let refused = String::from_utf8(skip.stderr).unwrap();
    assert!(
        refused.contains("skip no-such-message refused"),
        "{refused}"
    );
    assert!(!refused.contains("is not read here"), "{refused}");
    // There is no forge here, so the word is refused, and the unit writes that down first.
    let head = "89abcdef".repeat(5);
    let base = format!("release override base hgraph {head} 0.9.41 --reason test --wait 2m");
    let base = run(&base.split(' ').collect::<Vec<_>>(), &called);
    let refused = String::from_utf8(base.stderr).unwrap();
    assert!(refused.contains("0.9.41 refused"), "{refused}");
    let doc = unit.doc_get("doc.release.base.hgraph").await.unwrap();
    let decided = &doc.unwrap().value["decided"][0]["refused"];
    let why = decided.as_str().unwrap();
    assert!(refused.contains(why), "{refused}: {why}");
    // No landing is known here, so there is no row to replace.
    let renew = "release override review-renew hgraph 4 --at 1 --reason test --wait 2m";
    let renew = run(&renew.split(' ').collect::<Vec<_>>(), &called);
    let refused = String::from_utf8(renew.stderr).unwrap();
    assert!(refused.contains("has no row 4"), "{refused}");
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
    let shelf = Shelf::new(copies.clone());
    let list = Arc::new(List::own().unwrap());
    let fleet = |token: &PathBuf| {
        let settings = Settings {
            api_base: format!("{}/api/v1", web.address()),
            owner: "some".into(),
            main: "main".into(),
            token_file: token.to_str().unwrap().into(),
        };
        let figures = Arc::new(Live::new(None));
        Fleet::new(settings, shelf.clone(), figures, list.clone()).unwrap()
    };
    let forge = fleet(&token);
    let seen = forge.look("hgraph").await.unwrap();
    assert_eq!(
        (&seen.main, &seen.tags[..]),
        (&second, &["0.9.41".into()][..])
    );
    // Through the object of an annotated tag.
    let tagged = forge.own_tag("hgraph", "0.9.41").await.unwrap();
    assert_eq!(tagged.as_ref(), Some(&first));
    assert_eq!(forge.own_tag("hgraph", "0.9.4").await.unwrap(), None);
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
    assert!(error.contains("git fetch failed: "), "{error}");
    assert!(error.contains("Authentication failed") || error.contains("could not read Username"));
    assert_eq!(forge.line("hgraph", &third).await.unwrap().len(), 3);

    // A merge names the head that landed, which is its second parent. Another landing has none.
    let tree = repo.git(&["rev-parse", "main^{tree}"]);
    let head = repo.git(&["commit-tree", &tree, "-p", &first, "-m", "Side"]);
    let subject = "Merge pull request #9";
    let merge = [
        "commit-tree",
        &tree,
        "-p",
        &third,
        "-p",
        &head,
        "-m",
        subject,
    ];
    let merge = repo.git(&merge);
    repo.git(&["update-ref", "refs/heads/main", &merge]);
    web.publish(&repo);
    let seen = forge.look("hgraph").await.unwrap();
    let line = forge.line("hgraph", &seen.main).await.unwrap();
    let seconds: Vec<_> = line.iter().map(|l| l.second.as_deref()).collect();
    assert_eq!(seconds, [None, None, None, Some(&*head)]);
    assert_eq!((&line[3].commit, &*line[3].subject), (&merge, subject));

    // The tag of a release comes to the forge once, and is never moved.
    forge.push_tag("hgraph", "0.9.42", &merge).await.unwrap();
    assert!(forge.push_tag("hgraph", "0.9.42", &first).await.is_err());
    assert!(forge.push_tag("lib", "0.9.42", &merge).await.is_err());
    forge.look("hgraph").await.unwrap();
    let tagged = forge.own_tag("hgraph", "0.9.42").await.unwrap();
    assert_eq!(tagged, Some(merge.clone()));
    let config = fs::read_to_string(copy.join("config")).unwrap();
    assert!(
        !config.contains(TOKEN) && !config.contains("127.0.0.1"),
        "{config}"
    );
}

/// GitHub sends a file from another address than its API names, and that one gets no token.
#[tokio::test]
async fn a_file_is_read_where_it_leads_to_and_the_token_stays() {
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        net::TcpListener,
        sync::mpsc,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (seen, asked) = mpsc::channel();
    // It ends with the test's process.
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let lines: Vec<_> = lines
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .collect();
            let path = lines[0].split(' ').nth(1).unwrap().to_owned();
            let has_token = lines.iter().any(|line| line.contains(TOKEN));
            let (head, body) = match path.as_str() {
                "/asset" => ("302 Found\r\nlocation: /file", ""),
                "/round" => ("302 Found\r\nlocation: /round", ""),
                "/away" => ("302 Found\r\nlocation: http://files.example/x", ""),
                _ => ("200 OK", "the file"),
            };
            seen.send((path, has_token)).unwrap();
            let length = body.len();
            let _ = write!(
                stream,
                "HTTP/1.1 {head}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
            );
        }
    });
    let http = Http::new().unwrap();
    let authorization = format!("Bearer {TOKEN}");
    let read = async |path: &str, max: usize| {
        let url = format!("{base}{path}");
        let get = Get {
            url: &url,
            authorization: Some(&authorization),
            accept: "application/octet-stream",
            max,
            keep: 100,
            wait: std::time::Duration::from_secs(60),
        };
        http.read(get).await
    };
    let got = read("/asset", 100).await.unwrap();
    assert_eq!(got, Got::of(200, b"the file", 100));
    let both: Vec<_> = asked.try_iter().collect();
    assert_eq!(both, [("/asset".into(), true), ("/file".into(), false)]);
    assert!(read("/asset", 7).await.is_err());
    assert!(read("/round", 100).await.is_err());
    // An address without HTTPS is not asked.
    let why = read("/away", 100).await.unwrap_err().to_string();
    assert!(why.contains("without HTTPS"), "{why}");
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
    let shelf = Shelf::new(dir.path().join("copies"));
    let copy = shelf.copy("lib", Duration::minutes(1));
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

/// Git says the same of a copy and of a remote that lacks something. A good copy stays, and a
/// damaged one is made anew.
#[tokio::test]
async fn only_a_copy_that_is_damaged_itself_is_made_anew() {
    let dir = OwnedDir::new("release-copy").unwrap();
    let web = Web::start(dir.path());
    let repo = web.repository("some", "lib");
    let first = repo.commit(&[("FILE", "first")], "first");
    web.publish(&repo);
    let origin = dir.path().join("served/some/lib.git");
    let remote = Remote {
        url: origin.to_str().unwrap().into(),
        authorization: None,
        main: "main".into(),
    };
    let copies = dir.path().join("copies");
    let copy = Shelf::new(copies.clone()).copy("lib", Duration::minutes(1));
    copy.fetch(&remote).await.unwrap();
    let mark = copies.join("lib.git/mark");
    fs::write(&mark, "").unwrap();

    // The remote takes the last commit for one without a parent, and does not send that.
    repo.commit(&[("FILE", "second")], "second");
    let third = repo.commit(&[("FILE", "third")], "third");
    web.publish(&repo);
    fs::create_dir_all(origin.join("info")).unwrap();
    let grafts = origin.join("info/grafts");
    fs::write(&grafts, format!("{third}\n")).unwrap();
    let error = copy.fetch(&remote).await.unwrap_err().to_string();
    assert!(error.contains("did not send all necessary"), "{error}");
    assert!(mark.exists());
    assert_eq!(copy.line(&first).await.unwrap().len(), 1);
    fs::remove_file(&grafts).unwrap();
    assert_eq!(copy.fetch(&remote).await.unwrap().main, third);
    assert!(mark.exists());

    for file in ["packed-refs", "config", "HEAD", "shallow"] {
        fs::write(&mark, "").unwrap();
        fs::write(copies.join("lib.git").join(file), "[no such thing\n").unwrap();
        assert_eq!(copy.fetch(&remote).await.unwrap().main, third, "{file}");
        assert!(!mark.exists(), "{file}");
    }
}

/// A forge, a GitHub and the unit's sync of `repo` between them, by real Git over HTTP.
struct Sides {
    dir: OwnedDir,
    web: Web,
    forge: web::Repo,
    hub: pages::Pages,
    _key: key::File,
    syncer: Syncer,
    fleet: Arc<Fleet>,
}

impl Sides {
    /// Both have one commit, which is `main` on each.
    fn new(repo: &str) -> Self {
        let dir = OwnedDir::new("release-sync").unwrap();
        let web = Web::start(dir.path());
        let forge = web.repository("some", repo);
        forge.commit(&[("FILE", "0\n")], "First");
        web.publish(&forge);
        let hub = pages::Pages::start(dir.path(), repo);
        let served = dir.path().join(format!("served/some/{repo}.git"));
        hub.git(&["fetch", "--quiet", served.to_str().unwrap(), "+main:main"]);

        let key = key::File::new(0o600);
        let host = dir.path().join("host.toml");
        let text = format!(
            "[release.sync]\nserves = [{repo:?}]\ncommitter = \"A Name <a@example.invalid>\"\n\
             [release.github]\napp_id = 7\nkey_file = {:?}\n\
             [release.public]\nowner = \"some\"\napi_base = \"{}\"\nweb_base = \"{}\"\n",
            key.path(),
            hub.api(),
            hub.web(),
        );
        fs::write(&host, text).unwrap();
        let token = dir.path().join("token");
        fs::write(&token, TOKEN).unwrap();
        let settings = Settings {
            api_base: format!("{}/api/v1", web.address()),
            owner: "some".into(),
            main: "main".into(),
            token_file: token.to_str().unwrap().into(),
        };
        let list = Arc::new(List::own().unwrap());
        let shelf = Shelf::new(dir.path().join("copies"));
        let figures = Arc::new(Live::new(None));
        let fleet = Fleet::new(settings, shelf.clone(), figures, list.clone()).unwrap();
        let fleet = Arc::new(fleet);
        let public = Arc::new(Live::new(Some(host.clone())));
        let git = Arc::new(Copies::new(shelf, public.clone(), list.clone()));
        let http = Arc::new(Http::new().unwrap());
        let client = Client::new(public, list.clone(), http, git, Arc::new(UtcClock));
        let bus = Arc::new(MemoryHub::new(Arc::new(UtcClock)).connect("release"));
        let live = Arc::new(Live::new(Some(host)));
        let syncer = Syncer::new(bus, list, live, fleet.clone(), Arc::new(client));
        Self {
            dir,
            web,
            forge,
            hub,
            _key: key,
            syncer,
            fleet,
        }
    }

    fn land(&self, text: &str) -> String {
        let commit = self.forge.commit(&[("FILE", text)], "Next");
        self.web.publish(&self.forge);
        commit
    }

    /// One try, and what `health` says of it.
    async fn sync(&self) -> String {
        self.syncer.ask_all();
        self.syncer.pass().await;
        self.syncer.checks().swap_remove(1).detail
    }

    fn main(&self) -> String {
        self.hub.git(&["rev-parse", "main"])
    }
}

#[tokio::test]
async fn real_git_brings_github_up_by_one_commit_and_pushes_nothing_over() {
    let sides = Sides::new("hgraph");
    let hub = &sides.hub;
    let same_tree = |commit: &str| {
        hub.git(&["rev-parse", "main^{tree}"])
            == hub.git(&["rev-parse", &format!("{commit}^{{tree}}")])
    };
    let first = sides.main();
    let main = sides.land("1\n");
    let said = sides.sync().await;
    assert!(said.starts_with("in sync with"), "{said}");
    let parents = |of: &str| hub.git(&["log", "-1", "--format=%P", of]);
    assert_eq!(parents("main"), format!("{first} {main}"));
    assert!(same_tree(&main));
    let who = hub.git(&["log", "-1", "--format=%an <%ae> %cn: %s", "main"]);
    assert_eq!(
        who,
        "A Name <a@example.invalid> A Name: Sync from the forge"
    );

    // GitHub's tags are not the forge's, and its refs stay when the forge is read again.
    hub.git(&["tag", "9.9.9", "main"]);
    let second = sides.main();
    let main = sides.land("2\n");
    // A fetch of GitHub's that was cut off left a lock: the copy is made anew, and then
    // lacks the forge's side until the next try.
    let copy = sides.dir.path().join("copies/hgraph.git");
    fs::write(copy.join("refs/github/main.lock"), "").unwrap();
    let said = sides.sync().await;
    assert!(said.starts_with("not synced"), "{said}");
    assert_eq!(sides.main(), second);
    // Who read the forge before that is not told that the commit has no such file, which
    // would stop a run for good: it is an error to try again, after the next look.
    let file = [(&*main, "FILE")];
    let gone = sides.fleet.texts("hgraph", &file).await.unwrap_err();
    assert!(!gone.is::<Wrong>(), "{gone}");
    assert!(gone.to_string().contains("lacks a commit"), "{gone}");
    sides.fleet.look("hgraph").await.unwrap();
    let text = sides.fleet.texts("hgraph", &file).await.unwrap();
    assert_eq!(text, [Some("2\n".into())]);
    let said = sides.sync().await;
    assert!(said.starts_with("in sync with"), "{said}");
    assert_eq!(parents("main"), format!("{second} {main}"));
    assert!(same_tree(&main));
    assert!(sides.fleet.look("hgraph").await.unwrap().tags.is_empty());
    let held = web::git(
        &copy,
        &["for-each-ref", "--format=%(refname)", "refs/github"],
    );
    assert_eq!(held, "refs/github/main");

    // Somebody pushed to GitHub.
    let tree = hub.git(&["rev-parse", "main^{tree}"]);
    let own = ["commit-tree", &tree, "-p", "main", "-m", "By hand"];
    let own = hub.git(&own);
    hub.git(&["update-ref", "refs/heads/main", &own]);
    sides.land("3\n");
    let said = sides.sync().await;
    assert!(said.contains(&own), "{said}");
    assert_eq!(sides.main(), own);
}

#[tokio::test]
async fn real_git_moves_the_taps_main_on_the_forge_forward_only() {
    let sides = Sides::new("homebrew-hgraph");
    let hub = &sides.hub;
    let next = |text: &str| {
        let tree = hub.git(&["rev-parse", "main^{tree}"]);
        let made = hub.git(&["commit-tree", &tree, "-p", "main", "-m", text]);
        hub.git(&["update-ref", "refs/heads/main", &made]);
        made
    };
    let forge = async || sides.fleet.look("homebrew-hgraph").await.unwrap().main;
    next("One");
    let two = next("Two");
    let said = sides.sync().await;
    assert!(said.starts_with(&format!("in sync with {two}")), "{said}");
    assert_eq!((forge().await, sides.main()), (two.clone(), two));

    // The forge's went its own way: neither side moves.
    let own = sides.land("own\n");
    let three = next("Three");
    let said = sides.sync().await;
    assert!(said.contains("The forge's main holds"), "{said}");
    assert_eq!((forge().await, sides.main()), (own, three));
    // Of any other repository the unit moves no `main` on the forge.
    let at = sides.main();
    let refused = sides.fleet.push_main("hgraph", &at, &at);
    let refused = refused.await.unwrap_err().to_string();
    assert!(refused.contains("does not follow GitHub"), "{refused}");
}

/// A name or a commit that is not there is an answer, and no fault of Git.
#[test]
fn the_scripted_github_knows_what_it_does_not_have() {
    let dir = OwnedDir::new("release-holds").unwrap();
    let hub = pages::Pages::start(dir.path(), "a-scratch");
    let first = hub.git(&["rev-parse", "main"]);
    let tree = hub.git(&["rev-parse", "main^{tree}"]);
    let next = hub.git(&["commit-tree", &tree, "-p", &first, "-m", "Next"]);
    assert_eq!(hub.holds(&next, &first), Some(true));
    assert_eq!(hub.holds(&first, &next), Some(false));
    for unknown in ["nowhere", &"9".repeat(40)] {
        assert_eq!(hub.holds("main", unknown), None);
        assert_eq!(hub.holds(unknown, &first), None);
    }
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
        let mut command = program();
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
    assert_eq!(shown.lines().count(), 17, "{shown}");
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
