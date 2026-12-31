//! The client of GitHub on a scripted one, which refuses a token without the right that
//! GitHub's documentation names for a call. Nothing here starts a program, opens a
//! connection or reads a clock.

use std::{fs, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use chrono::Duration;
use hgl_ai_kit::{
    Clock, ScriptedClock, Time,
    adaptor::stamp::sha256_hex,
    command::{Done, WithValue},
    hub::memory::MemoryHub,
    testing::hub_process::OwnedDir,
    way::Level,
};
use hgl_ai_release::{
    List,
    figures::Live,
    github::{Client, Put, Step, http::Reply, proof::prove},
    sources::{Extra, Foreign, Forge, Github, Landing, Pin, Publisher, Seen, Unanswered, Wrong},
    sync::Syncer,
};
use serde_json::{Value, json};

#[path = "support/github.rs"]
mod github;
#[path = "support/key.rs"]
mod key;
use github::{API, GitHub, OWNER, WEB, design, rights};

const REPO: &str = "hgraph";
const TAP: &str = "homebrew-hgraph";
const SCRATCH: &str = "a-scratch";
const FILE: &str = "release.yml";

/// A clock that is at once where one waits for.
#[derive(Clone)]
struct Skips(ScriptedClock);

#[async_trait]
impl Clock for Skips {
    fn now(&self) -> Time {
        self.0.now()
    }

    async fn until(&self, time: Time) {
        self.0.set(self.0.now().max(time));
    }
}

struct World {
    clock: ScriptedClock,
    hub: Arc<GitHub>,
    client: Client,
    key: key::File,
    dir: OwnedDir,
}

impl World {
    fn new() -> Self {
        Self::on(|client| client)
    }

    fn scratch() -> Self {
        Self::on(|client| client.on_scratch(SCRATCH).unwrap())
    }

    fn on(reach: impl Fn(Client) -> Client) -> Self {
        let clock = ScriptedClock::at_epoch();
        let hub = Arc::new(GitHub::new(clock.clone()));
        let dir = OwnedDir::new("release-github").unwrap();
        let live = Arc::new(Live::new(Some(dir.path().join("host.toml"))));
        let list = Arc::new(List::own().unwrap());
        let clock_of = Arc::new(Skips(clock.clone()));
        let client = Client::new(live, list, hub.clone(), hub.clone(), clock_of);
        let world = Self {
            clock,
            hub,
            client: reach(client),
            key: key::File::new(0o600),
            dir,
        };
        world.public("");
        world
    }

    /// The host file, with `more` in `[release.public]`.
    fn public(&self, more: &str) {
        self.file(&format!(
            "[release.public]\napi_base = \"{API}\"\nweb_base = \"{WEB}/\"\n{more}\n"
        ));
    }

    fn file(&self, public: &str) {
        let key = self.key.path();
        let text = format!(
            "[release.forge]\nowner = \"{OWNER}\"\n[release.github]\napp_id = 7\nkey_file = {key:?}\n{public}"
        );
        fs::write(self.dir.path().join("host.toml"), text).unwrap();
    }

    fn main(&self) -> String {
        self.hub.at("heads/main").unwrap()
    }

    /// A commit that `main` does not have.
    fn beside(&self) -> String {
        let main = self.main();
        self.hub.state().store.commit(&[&main])
    }

    fn set(&self, name: &str, commit: &str) {
        use github::Store as _;
        self.hub.state().store.set(name, Some(commit));
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.hub.state().calls)
    }

    fn health(&self) -> (Level, String) {
        let check = self.client.check().unwrap();
        (check.level, check.detail)
    }
}

fn error<T>(result: Result<T>) -> anyhow::Error {
    result.err().expect("an error")
}

fn is_wrong(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Wrong>().is_some()
}

#[tokio::test]
async fn each_step_has_a_token_of_its_own_with_its_rights_alone() {
    let w = World::new();
    for step in Step::ALL {
        let repo = if step == Step::Tap { TAP } else { REPO };
        w.client.step(repo, step).await.unwrap();
        let minted = w.hub.state().minted.pop().unwrap();
        assert_eq!(minted, (repo.to_owned(), step.rights()));
    }
    // The App of the design has what the steps need. It may also write to pull requests,
    // which no step does.
    let mut all = rights(&[("metadata", "read")]);
    for (name, may) in Step::ALL.into_iter().flat_map(Step::rights) {
        if all.get(&name).is_none_or(|held| held != "write") {
            all.insert(name, may);
        }
    }
    let may = all.insert("pull_requests".into(), "write".into());
    assert_eq!(may.as_deref(), Some("read"));
    assert_eq!(all, design());
}

#[tokio::test]
async fn a_repository_or_step_that_the_list_does_not_give_gets_no_token() {
    let w = World::new();
    for (repo, step) in [
        ("another", Step::Read),
        (TAP, Step::Sync),
        (TAP, Step::Intake),
        (REPO, Step::Tap),
        ("hgl_spec", Step::Tag),
        ("..", Step::Read),
    ] {
        let e = error(w.client.step(repo, step).await).to_string();
        assert!(e.contains("does not give"), "{e}");
    }
    assert!(w.hub.state().minted.is_empty());
}

#[tokio::test]
async fn a_step_that_outlasts_its_token_gets_a_new_one() {
    let w = World::new();
    let read = w.client.step(REPO, Step::Read).await.unwrap();
    read.at("heads/main").await.unwrap().unwrap();
    w.clock.advance(Duration::minutes(54));
    read.at("heads/main").await.unwrap().unwrap();
    assert_eq!(w.hub.state().minted.len(), 1);
    w.clock.advance(Duration::minutes(2));
    read.at("heads/main").await.unwrap().unwrap();
    assert_eq!(w.hub.state().minted.len(), 2);
}

#[tokio::test]
async fn an_app_that_is_not_there_or_lacks_a_right_is_named() {
    let w = World::new();
    w.hub.state().installed = Some(rights(&[("contents", "read")]));
    let e = error(w.client.step(REPO, Step::Tag).await).to_string();
    assert!(e.contains("422") && e.contains("are not granted"), "{e}");
    w.hub.state().suspended = true;
    let e = error(w.client.step(REPO, Step::Read).await).to_string();
    assert!(e.contains("suspended"), "{e}");
    w.hub.state().installed = None;
    let e = error(w.client.step(REPO, Step::Read).await).to_string();
    assert!(e.contains("not installed on hgraph"), "{e}");
}

#[tokio::test]
async fn what_a_preparation_reads() {
    let w = World::new();
    w.public("page_size = 2");
    let main = w.main();
    for n in 1..=5 {
        w.set(&format!("refs/tags/0.9.{n}"), &main);
    }
    let tags = w.client.tags(REPO).await.unwrap();
    assert_eq!(tags, ["0.9.1", "0.9.2", "0.9.3", "0.9.4", "0.9.5"]);
    assert_eq!(w.calls(), ["GET tags"; 3]);

    let tagged = w.client.tagged(REPO, "0.9.1").await.unwrap();
    assert_eq!((&tagged.commit, tagged.tree.len()), (&main, 40));
    assert_eq!(tagged.at, "2026-12-01T10:00:00Z".parse::<Time>().unwrap());
    // Through an annotated tag.
    let object = "f".repeat(40);
    w.hub.state().annotated.insert(object, main.clone());
    let through = w.client.tagged(REPO, "0.9.1").await.unwrap();
    assert_eq!(through, tagged);
    assert!(w.client.tagged(REPO, "0.9.9").await.is_err());
    w.public("max_tag_depth = 1");
    let e = error(w.client.tagged(REPO, "0.9.1").await);
    assert!(
        is_wrong(&e)
            && e.to_string()
                .contains("`max_tag_depth` of [release.public]"),
        "{e}"
    );
    w.public("max_tag_depth = 2");
    assert!(w.client.tagged(REPO, "0.9.1").await.is_ok());

    // A list that is too long is an error, and not a short list.
    w.public("page_size = 2\nmax_pages = 2");
    let e = error(w.client.tags(REPO).await).to_string();
    assert!(e.contains("more than 2 pages"), "{e}");
    w.public("page_size = 2\nmax_bytes = 700");
    assert!(w.client.tags(REPO).await.is_ok());
    w.public("page_size = 2\nmax_bytes = 40");
    let e = error(w.client.tags(REPO).await).to_string();
    assert!(e.contains("more than 40 bytes"), "{e}");
}

#[tokio::test]
async fn a_cut_stays_on_main_when_a_sync_went_past_it() {
    let w = World::new();
    let cut = w.main();
    let beside = w.beside();
    assert!(w.client.on_main(REPO, &cut).await.unwrap());
    let next = w.beside();
    w.set("refs/heads/main", &next);
    assert!(w.client.on_main(REPO, &cut).await.unwrap());
    assert!(!w.client.on_main(REPO, &beside).await.unwrap());
    assert!(!w.client.on_main(REPO, &"9".repeat(40)).await.unwrap());

    let tag = w.client.step(REPO, Step::Tag).await.unwrap();
    assert_eq!(tag.put("tags/1.0", &cut, None).await.unwrap(), Put::Made);
}

#[tokio::test]
async fn a_tag_is_made_once_and_never_moved() {
    let w = World::new();
    let (cut, other) = (w.main(), w.beside());
    let tag = w.client.step(REPO, Step::Tag).await.unwrap();
    assert_eq!(tag.put("tags/1.0", &cut, None).await.unwrap(), Put::Made);
    // The service stopped before it wrote that down.
    assert_eq!(tag.put("tags/1.0", &cut, None).await.unwrap(), Put::Was);
    assert_eq!(pushes(&w.calls()), 1);

    let e = error(tag.put("tags/1.0", &other, None).await);
    assert!(is_wrong(&e) && e.to_string().contains(&cut), "{e}");
    assert!(tag.put("tags/1.0", &other, Some(&cut)).await.is_err());
    assert_eq!(pushes(&w.calls()), 0);
    assert_eq!(w.hub.at("tags/1.0").unwrap(), cut);
}

#[tokio::test]
async fn a_push_whose_answer_is_lost_counts_by_what_is_there() {
    let w = World::new();
    let cut = w.main();
    let tag = w.client.step(REPO, Step::Tag).await.unwrap();
    w.hub.state().lose = Some(0);
    assert_eq!(tag.put("tags/1.0", &cut, None).await.unwrap(), Put::Made);
}

#[tokio::test]
async fn a_tag_that_github_does_not_show_yet_is_tried_again() {
    let w = World::new();
    let (cut, other) = (w.main(), w.beside());
    let tag = w.client.step(REPO, Step::Tag).await.unwrap();
    let unseen = ("git/ref/tags/1.0".to_owned(), 1);
    w.hub.state().unseen.extend([unseen]);
    let e = error(tag.put("tags/1.0", &cut, None).await);
    assert!(
        !is_wrong(&e) && e.to_string().contains("not show it yet"),
        "{e}"
    );
    assert_eq!(tag.put("tags/1.0", &cut, None).await.unwrap(), Put::Was);
    assert_eq!(pushes(&w.calls()), 1);
    assert!(is_wrong(&error(tag.put("tags/1.0", &other, None).await)));
}

#[tokio::test]
async fn main_goes_forward_only_and_only_from_where_it_was_seen() {
    let w = World::new();
    let (main, next) = (w.main(), w.beside());
    let sync = w.client.step(REPO, Step::Sync).await.unwrap();
    let put = |to: String, from: String| {
        let sync = &sync;
        async move { sync.put("heads/main", &to, Some(&from)).await }
    };
    // It moved since.
    let moved = w.beside();
    w.set("refs/heads/main", &moved);
    let e = error(put(next.clone(), main.clone()).await);
    assert!(!is_wrong(&e) && e.to_string().contains(&moved), "{e}");
    // The new commit does not follow the one that is there.
    let e = error(put(next.clone(), moved.clone()).await);
    assert!(format!("{e:#}").contains("not after it"), "{e:#}");
    assert_eq!(w.main(), moved);
    w.set("refs/heads/main", &main);
    assert_eq!(put(next.clone(), main).await.unwrap(), Put::Made);
    // A closed main says why.
    w.hub.state().bypass = false;
    let e = format!("{:#}", error(put(w.beside(), next).await));
    assert!(
        e.contains("rule violations") && e.contains("[step sync]"),
        "{e}"
    );
}

#[tokio::test]
async fn a_release_page_is_made_once_and_only_on_its_tag() {
    let w = World::new();
    let (cut, other) = (w.main(), w.beside());
    let page = w.client.step(REPO, Step::Page).await.unwrap();
    let make = |at: String| {
        let page = &page;
        async move { page.page("1.0", &at, "1.0", "Note").await }
    };
    // The tag was made just now, and GitHub does not show it yet.
    let e = error(make(cut.clone()).await);
    assert!(
        !is_wrong(&e) && e.to_string().contains("does not show the tag 1.0"),
        "{e}"
    );
    w.set("refs/tags/1.0", &other);
    assert!(is_wrong(&error(make(cut.clone()).await)));
    assert!(w.hub.state().pages.is_empty());
    w.set("refs/tags/1.0", &cut);
    // The answer to the write is lost, and the page is there.
    w.hub.state().lose = Some(0);
    assert_eq!(make(cut.clone()).await.unwrap(), Put::Made);
    assert_eq!(make(cut.clone()).await.unwrap(), Put::Was);
    assert_eq!(posts(&w), 1);
    // One that the list shows before the tag does is the same page.
    w.hub.state().pages.clear();
    let unseen = ("releases/tags/1.0".to_owned(), 1);
    w.hub.state().unseen.extend([unseen]);
    assert_eq!(make(cut).await.unwrap(), Put::Made);
}

/// A repository with many releases: the list is read as far as the tag, and only one page of
/// it counts against `max_bytes`.
#[tokio::test]
async fn a_long_list_of_releases_is_read_as_far_as_it_has_to_be() {
    let w = World::new();
    let cut = w.main();
    w.public("page_size = 2\nmax_bytes = 8000");
    let page = w.client.step(REPO, Step::Page).await.unwrap();
    let there = |tag: &str, draft: bool| {
        json!({
            "id": 1, "tag_name": tag, "name": tag, "target_commitish": cut, "draft": draft,
            "body": "x".repeat(3000),
        })
    };
    for n in 1..=9 {
        let tag = format!("0.{n}");
        w.hub.state().pages.insert(tag.clone(), there(&tag, false));
    }
    w.set("refs/tags/0.2x", &cut);
    w.set("refs/tags/1.0", &cut);
    let lists = || w.calls().iter().filter(|c| *c == "GET releases").count();
    // A draft of the tag is on the second page.
    w.hub
        .state()
        .pages
        .insert("0.2x".into(), there("0.2x", true));
    let e = error(page.page("0.2x", &cut, "0.2x", "Note").await);
    assert!(is_wrong(&e) && e.to_string().contains("draft"), "{e}");
    assert_eq!(lists(), 2);
    // There is none yet: the whole list says so, though it is longer than one answer may be.
    let made = page.page("1.0", &cut, "1.0", "Note").await;
    assert_eq!(made.unwrap(), Put::Made);
    assert_eq!(lists(), 5);
}

/// The release pages that were written since the last time.
fn posts(w: &World) -> usize {
    w.calls().iter().filter(|c| *c == "POST releases").count()
}

#[tokio::test]
async fn a_release_page_that_is_there_and_wrong_is_refused() {
    let w = World::new();
    let (cut, other) = (w.main(), w.beside());
    w.set("refs/tags/1.0", &cut);
    let page = w.client.step(REPO, Step::Page).await.unwrap();
    let good = json!({
        "id": 1, "tag_name": "1.0", "name": "1.0", "target_commitish": cut, "draft": false,
        "body": "Mended since",
    });
    for (field, value, why) in [
        (
            "name",
            json!("Another\u{1b}"),
            Some("title `Another\u{fffd}`"),
        ),
        ("name", Value::Null, Some("title")),
        ("target_commitish", json!(other), Some("is for")),
        ("draft", json!(true), Some("draft")),
        // GitHub names a branch where the page was made for a tag that was there.
        ("target_commitish", json!("main"), None),
        ("body", json!(""), None),
    ] {
        let mut there = good.clone();
        there[field] = value;
        w.hub.state().pages.insert("1.0".into(), there);
        let made = page.page("1.0", &cut, "1.0", "Note").await;
        match why {
            None => assert_eq!(made.unwrap(), Put::Was),
            Some(why) => {
                let e = error(made);
                assert!(is_wrong(&e) && e.to_string().contains(why), "{e}");
            }
        }
    }
    assert_eq!((posts(&w), w.hub.state().pages.len()), (0, 1));
}

#[tokio::test]
async fn a_pull_request_is_merged_once_and_only_at_its_head() {
    let w = World::new();
    let (head, other) = (w.beside(), w.beside());
    let tap = w.client.step(TAP, Step::Tap).await.unwrap();
    let pull = || github::Pull {
        head: head.clone(),
        open: true,
        merged: false,
    };
    w.hub.state().pulls = vec![pull(), pull(), pull()];
    assert!(is_wrong(&error(tap.merge(1, &other).await)));
    assert_eq!(tap.merge(1, &head).await.unwrap(), Put::Made);
    assert_eq!(tap.merge(1, &head).await.unwrap(), Put::Was);
    w.hub.state().lose = Some(0);
    assert_eq!(tap.merge(2, &head).await.unwrap(), Put::Made);
    w.hub.state().pulls[2].open = false;
    assert!(is_wrong(&error(tap.merge(3, &head).await)));
    let merges = w.calls();
    let merges = merges.iter().filter(|c| c.starts_with("PUT"));
    assert_eq!(merges.count(), 2);
}

/// The one next answer of GitHub.
fn next(w: &World, body: Value) {
    w.hub.state().next = Some(Reply {
        status: 200,
        body: body.to_string(),
        ..Reply::default()
    });
}

#[tokio::test]
async fn a_release_page_is_read_with_its_files() {
    let w = World::new();
    assert!(w.client.released(REPO, "1.0").await.unwrap().is_none());
    let page = |files: Value| {
        json!({
            "tag_name": "1.0", "draft": false, "html_url": "https://pages.example/p", "assets": files,
        })
    };
    let file = json!({
        "id": 5, "name": "a.zip", "state": "uploaded", "size": 3, "digest": "sha256:00",
        "browser_download_url": "https://pages.example/d/a.zip",
    });
    next(&w, page(json!([file])));
    let read = w.client.released(REPO, "1.0").await.unwrap().unwrap();
    assert_eq!(read.slug, format!("{OWNER}/{REPO}"));
    assert_eq!(read.digest("a.zip"), Some("00"));
    assert_eq!(read.base(), Some("https://pages.example/d"));
    // One entry that cannot be read is not left out.
    for bad in [json!([file, { "id": 6 }]), Value::Null] {
        next(&w, page(bad));
        assert!(w.client.released(REPO, "1.0").await.is_err());
    }

    // A file is read with the token, and kept only where it is small.
    let at = |id: u64| format!("{API}/repos/{OWNER}/{REPO}/releases/assets/{id}");
    let large = "x".repeat(5000);
    w.hub.state().places = [
        (at(5), (200, "one".to_owned())),
        (at(6), (200, large.clone())),
    ]
    .into();
    let small = w.client.file(REPO, 5).await.unwrap();
    assert_eq!((small.size, small.text.as_deref()), (3, Some("one")));
    assert_eq!(small.sha256, sha256_hex(b"one"));
    let read = w.client.file(REPO, 6).await.unwrap();
    assert_eq!((read.size, read.text), (5000, None));
    assert_eq!(read.sha256, sha256_hex(large.as_bytes()));
    assert!(w.client.file(REPO, 7).await.is_err());
    let reads = std::mem::take(&mut w.hub.state().reads);
    assert_eq!(reads, [(at(5), true), (at(6), true), (at(7), true)]);
    w.public("max_file = 2");
    assert!(w.client.file(REPO, 5).await.is_err());
}

/// Neither place gets a credential, and a release that needs one that is not set gets no tag.
#[tokio::test]
async fn the_index_and_the_marketplace_are_asked_without_a_token() {
    let w = World::new();
    let list = List::own().unwrap();
    let can = |w: &World| w.client.can_check(list.release(REPO).unwrap());
    let why = error(can(&w)).to_string();
    assert!(why.contains("index_base"), "{why}");
    assert!(w.client.indexed("demo", "1.0").await.is_err());
    assert!(w.client.marketed("7", "1.0").await.is_err());
    w.public(
        "index_base = \"https://index.example/api\"\nmarket_base = \"https://market.example\"",
    );
    can(&w).unwrap();

    assert!(w.client.indexed("demo", "1.0").await.unwrap().is_none());
    let index = "https://index.example/api/demo/1.0/json";
    let updates = "https://market.example/api/plugins/7/updates";
    let set = |url: &str, status: u16, text: String| {
        let mut state = w.hub.state();
        state.places.insert(url.into(), (status, text));
    };
    let file = json!({
        "filename": "demo-1.0.tar.gz", "url": "https://files.example/1", "size": 3,
        "digests": { "sha256": sha256_hex(b"one") }, "yanked": false,
    });
    let of = |files: Value| {
        json!({ "info": { "release_url": "https://index.example/p" }, "urls": files }).to_string()
    };
    set(index, 200, of(json!([file])));
    let read = w.client.indexed("demo", "1.0").await.unwrap().unwrap();
    assert_eq!(read.page, "https://index.example/p");
    assert_eq!(read.files[0].sha256, sha256_hex(b"one"));
    set("https://files.example/1", 200, "one".into());
    let sum = w.client.index_file(&read.files[0]).await.unwrap();
    assert_eq!((sum.sha256, sum.size), (sha256_hex(b"one"), 3));
    for (status, text) in [
        (200, of(json!([file, {}]))),
        (200, "no JSON".into()),
        (500, String::new()),
    ] {
        set(index, status, text);
        assert!(w.client.indexed("demo", "1.0").await.is_err());
    }

    assert!(w.client.marketed("7", "1.0").await.is_err());
    set(updates, 200, json!([{ "version": "0.9" }]).to_string());
    assert_eq!(w.client.marketed("7", "1.0").await.unwrap(), None);
    set(
        updates,
        200,
        json!([{ "version": "1.0" }, { "version": "0.9" }]).to_string(),
    );
    let page = w.client.marketed("7", "1.0").await.unwrap();
    assert_eq!(page.as_deref(), Some("https://market.example/plugin/7"));
    assert!(w.hub.state().reads.iter().all(|(_, token)| !token));
}

#[tokio::test]
async fn the_pull_request_of_the_tap_is_read_whole() {
    let w = World::new();
    let (head, merge) = ("a".repeat(40), "b".repeat(40));
    let pull = |number: u64, state: &str, merged: Option<&str>| {
        json!({
            "number": number, "state": state, "merged_at": merged, "merge_commit_sha": merge,
            "html_url": "https://pages.example/1",
            "head": { "sha": head, "ref": "codex/x-1" }, "base": { "ref": "main" },
        })
    };
    let merged_at = Some("2026-12-24T06:00:00Z");
    let all = json!([
        pull(1, "open", None),
        pull(2, "closed", None),
        pull(3, "closed", merged_at)
    ]);
    next(&w, all);
    // One that was closed and not merged is none.
    let pulls = w.client.pulls(TAP, "codex/x-1").await.unwrap();
    let read: Vec<_> = pulls.iter().map(|p| (p.number, p.merged.clone())).collect();
    assert_eq!(read, [(1, None), (3, Some(merge.clone()))]);
    next(&w, json!([pull(1, "open", None)]));
    assert!(w.client.pulls(TAP, "another").await.is_err());

    // The files of the head itself, or of what was merged.
    w.calls();
    let files = json!([{ "filename": "Formula/x.rb", "status": "modified" }]);
    next(&w, json!({ "status": "ahead", "files": files }));
    let changed = w.client.changed(TAP, &pulls[0]).await.unwrap();
    assert_eq!(
        (&*changed[0].file, &*changed[0].status),
        ("Formula/x.rb", "modified")
    );
    next(&w, files);
    assert_eq!(w.client.changed(TAP, &pulls[1]).await.unwrap(), changed);
    let compared = format!("GET compare/main...{head}");
    assert_eq!(w.calls(), [compared, "GET pulls/3/files".into()]);
    for bad in [
        json!({ "status": "ahead" }),
        json!({ "files": [] }),
        json!({ "files": [{ "filename": "x" }] }),
    ] {
        next(&w, bad);
        assert!(w.client.changed(TAP, &pulls[0]).await.is_err());
    }

    next(&w, json!([{ "sha": merge }, { "sha": head }]));
    assert_eq!(w.client.first_commit(TAP, 1).await.unwrap(), merge);
    for bad in [json!([]), json!([{ "sha": "x" }])] {
        next(&w, bad);
        assert!(w.client.first_commit(TAP, 1).await.is_err());
    }

    // GitHub breaks the text of a file into lines.
    next(
        &w,
        json!({ "encoding": "base64", "content": "Y2xh\nc3M=\n" }),
    );
    let text = w.client.text(TAP, "Formula/x.rb", &head).await.unwrap();
    assert_eq!(text.as_deref(), Some("class"));
    next(&w, json!({ "encoding": "none", "content": "" }));
    assert!(w.client.text(TAP, "Formula/x.rb", "main").await.is_err());

    let run = json!({
        "id": 9, "name": "a", "head_sha": head, "status": "completed", "conclusion": "success",
        "app": { "slug": "github-actions" },
    });
    next(&w, json!({ "total_count": 1, "check_runs": [run] }));
    let checks = w.client.checked(TAP, &head).await.unwrap();
    assert!(checks[0].is_over && checks[0].app == "github-actions");
    next(&w, json!({ "check_runs": [{ "name": "a" }] }));
    assert!(w.client.checked(TAP, &head).await.is_err());
}

#[tokio::test]
async fn a_workflow_is_started_once_and_waited_for() {
    let w = World::new();
    let main = w.main();
    w.set("refs/heads/release/1.0", &main);
    let start = w.client.step(REPO, Step::Start).await.unwrap();
    let begin = || start.start(FILE, "release/1.0", &main);
    w.hub.state().lose = Some(0);
    assert!(begin().await.is_err());
    assert_eq!(begin().await.unwrap(), Put::Was);
    assert_eq!(w.hub.state().started.len(), 1);

    let watch = w.client.step(REPO, Step::Watch).await.unwrap();
    let event = "workflow_dispatch";
    let done = watch
        .finished(FILE, &main, event, "release/1.0")
        .await
        .unwrap();
    assert_eq!(done.head_sha, main);

    // One that failed is over at once, with its address.
    w.hub.state().ends = Some("failure");
    let from = w.clock.now();
    let e = error(watch.finished(FILE, &main, event, "release/1.0").await).to_string();
    assert!(
        e.contains("failure") && e.contains(&format!("{WEB}/runs/")),
        "{e}"
    );
    assert_eq!(w.clock.now(), from);

    // One that goes on, and one that never came, end with the limit.
    w.hub.state().ends = None;
    let e = error(watch.finished(FILE, &main, event, "release/1.0").await).to_string();
    assert!(e.contains("not over in 900s"), "{e}");
    assert_eq!(w.clock.now(), from + Duration::minutes(15));
    let e = error(watch.finished(FILE, &main, "push", "1.0").await).to_string();
    assert!(e.contains("release.yml has not started"), "{e}");
}

#[tokio::test]
async fn a_run_of_another_workflow_at_the_commit_is_not_taken_for_it() {
    let w = World::new();
    let main = w.main();
    let (branch, event) = ("release/1.0", "workflow_dispatch");
    w.set("refs/heads/release/1.0", &main);
    let start = w.client.step(REPO, Step::Start).await.unwrap();
    let begin = |file: &'static str| start.start(file, branch, &main);
    let watch = w.client.step(REPO, Step::Watch).await.unwrap();
    // Another one was started on the branch, and ended well. Its file is not this one's end
    // or beginning either.
    for other in ["ci.yml", "old-release.yml", "release.yml.yml"] {
        assert_eq!(begin(other).await.unwrap(), Put::Made);
    }
    let e = error(watch.finished(FILE, &main, event, branch).await).to_string();
    assert!(e.contains("release.yml has not started"), "{e}");
    assert_eq!(begin(FILE).await.unwrap(), Put::Made);
    assert_eq!(begin(FILE).await.unwrap(), Put::Was);

    // A tag starts two. The one that fails has the lower number.
    w.hub.state().tag_starts = vec![FILE, "ci.yml"];
    w.set("refs/tags/1.0", &main);
    w.hub.state().ends_of.insert(FILE, Some("failure"));
    let e = error(watch.finished(FILE, &main, "push", "1.0").await).to_string();
    assert!(e.contains("failure"), "{e}");
    let ci = watch
        .finished("ci.yml", &main, "push", "1.0")
        .await
        .unwrap();
    assert!(
        ci.path.starts_with(".github/workflows/ci.yml"),
        "{}",
        ci.path
    );
    w.hub.state().ends_of.insert(FILE, None);
    let e = error(watch.finished(FILE, &main, "push", "1.0").await).to_string();
    assert!(e.contains("not over"), "{e}");
}

/// The rehearsal goes by the workflow's name in the list, on the branch and the commit alone.
#[tokio::test]
async fn a_rehearsal_is_the_newest_run_of_its_workflow_on_its_branch() {
    let w = World::new();
    let main = w.main();
    let (name, branch) = ("Release bundles", "release/1.0");
    let workflows = vec![("CI", "ci.yml", "active"), (name, FILE, "active")];
    w.hub.state().workflows = workflows.clone();
    let look = async || w.client.rehearsal(REPO, name, branch, &main).await;

    for _ in 0..2 {
        w.client.branch(REPO, branch, &main).await.unwrap();
    }
    assert_eq!(w.hub.at("heads/release/1.0"), Some(main.clone()));
    assert_eq!(pushes(&w.calls()), 1);
    // Another workflow there, and this one on another branch, are not it.
    w.hub
        .state()
        .started
        .push(("ci.yml".into(), branch.into(), main.clone()));
    w.hub
        .state()
        .started
        .push((FILE.into(), "main".into(), main.clone()));
    assert_eq!(look().await.unwrap(), None);

    w.hub.state().ends = None;
    w.client.rehearse(REPO, name, branch).await.unwrap();
    let first = look().await.unwrap().unwrap();
    assert_eq!(first.over, None);
    assert_eq!(first.url, format!("{WEB}/runs/{}", first.id));
    // It is started again also where one was there, and the newest counts.
    w.hub.state().ends = Some("failure");
    w.client.rehearse(REPO, name, branch).await.unwrap();
    let second = look().await.unwrap().unwrap();
    assert!(second.id > first.id);
    let why = second.over.unwrap().unwrap_err();
    assert!(
        why.contains("failure") && why.contains(&second.url),
        "{why}"
    );
    w.hub.state().ends = Some("success");
    assert_eq!(look().await.unwrap().unwrap().over, Some(Ok(())));
    let started = w.hub.state().started.clone();
    assert_eq!(started.len(), 4);
    assert_eq!(
        started[3],
        (FILE.to_owned(), branch.to_owned(), main.clone())
    );

    let row = |id, status: &str, conclusion: Option<&str>| {
        json!({
            "id": id, "path": format!(".github/workflows/{FILE}"), "event": "workflow_dispatch",
            "head_branch": branch, "head_sha": main, "status": status, "conclusion": conclusion,
            "html_url": format!("{WEB}/runs/{id}"),
        })
    };
    let old = row(11, "completed", Some("success"));
    let mut latest = row(12, "in_progress", None);
    w.hub.state().run_rows = Some(vec![old.clone(), latest.clone()]);
    let running = look().await.unwrap().unwrap();
    assert_eq!((running.id, running.over), (12, None));
    latest.as_object_mut().unwrap().remove("head_branch");
    w.hub.state().run_rows = Some(vec![old.clone(), latest]);
    assert!(look().await.is_err());
    w.hub.state().run_rows = Some(vec![old, row(12, "completed", Some("failure"))]);
    let failed = look().await.unwrap().unwrap();
    assert_eq!(failed.id, 12);
    assert!(failed.over.unwrap().is_err());
    w.hub.state().run_rows = None;

    // The branch goes forward with a new cut, and never back.
    let next = w.hub.state().store.commit(&[&main]);
    w.client.branch(REPO, branch, &next).await.unwrap();
    assert_eq!(w.hub.at("heads/release/1.0"), Some(next));
    assert!(w.client.branch(REPO, branch, &main).await.is_err());

    // Only a start whose answer is lost may have been made; one that the limit of requests
    // keeps off was not.
    let unanswered = |e: anyhow::Error| e.is::<Unanswered>();
    w.hub.state().lose = Some(0);
    let e = error(w.client.rehearse(REPO, name, branch).await);
    assert!(unanswered(e));
    assert_eq!(w.hub.state().started.len(), 5);
    for path in ["actions/workflows", "dispatches"] {
        w.hub.state().limits = Some(path);
        let e = error(w.client.rehearse(REPO, name, branch).await);
        assert!(e.to_string().contains("limit of requests"), "{path}: {e}");
        assert!(!unanswered(e), "{path}");
    }
    w.hub.state().limits = None;
    assert_eq!(w.hub.state().started.len(), 5);

    // A name that GitHub does not know yet, or that is not one workflow's.
    w.hub.state().workflows = vec![("CI", "ci.yml", "active"), (name, FILE, "deleted")];
    let e = error(look().await);
    assert!(
        e.to_string().contains("knows no workflow") && !is_wrong(&e),
        "{e}"
    );
    w.hub.state().workflows = [workflows, vec![(name, "old.yml", "active")]].concat();
    let e = error(w.client.rehearse(REPO, name, branch).await).to_string();
    assert!(e.contains(&format!("several workflows `{name}`")), "{e}");
    assert_eq!(w.hub.state().started.len(), 5);
}

/// A release's own workflow goes by its file, its event, the tag and the commit. A branch can
/// have the name of the tag, and GitHub shows a run by the name alone.
#[tokio::test]
async fn a_run_on_a_tag_is_not_one_of_a_branch_with_its_name() {
    let w = World::new();
    let (main, other) = (w.main(), w.beside());
    let name = "Release bundles";
    w.hub.state().workflows = vec![(name, FILE, "active")];
    let row = |id: u64, from: &str, event: &str, tag: &str, at: &str| {
        json!({
            "id": id, "path": format!(".github/workflows/{FILE}{from}"), "event": event,
            "head_branch": tag, "head_sha": at, "status": "completed", "conclusion": "success",
            "html_url": format!("{WEB}/runs/{id}"), "run_attempt": 2,
        })
    };
    let look = async || w.client.run_of(REPO, name, "push", "1.0", &main).await;
    w.hub.state().run_rows = Some(vec![
        row(2, "@refs/heads/1.0", "push", "1.0", &main),
        row(3, "", "workflow_dispatch", "1.0", &main),
        row(4, "", "push", "1.1", &main),
        row(5, "", "push", "1.0", &other),
    ]);
    assert_eq!(look().await.unwrap(), None);
    let its = row(1, "@refs/tags/1.0", "push", "1.0", &main);
    w.hub.state().run_rows.as_mut().unwrap().push(its);
    let run = look().await.unwrap().unwrap();
    assert_eq!((run.id, run.attempt, run.over), (1, 2, Some(Ok(()))));
    // Another tag's is not it, whatever name it shows.
    let another = row(6, "@refs/tags/1.1", "push", "1.0", &main);
    w.hub.state().run_rows = Some(vec![another]);
    assert_eq!(look().await.unwrap(), None);

    // The branch is gone, and a run that does not say what it is of can be its own.
    let kept = |of: &str, kind: &str, minute: u32| {
        json!({
            "ref": format!("refs/heads/{of}"), "activity_type": kind,
            "timestamp": format!("2026-12-24T06:{minute:02}:00Z"),
        })
    };
    let made = |minute: u32| {
        let mut run = row(7, "", "push", "1.0", &main);
        run["created_at"] = json!(format!("2026-12-24T06:{minute:02}:00Z"));
        run
    };
    let (gone, new) = ("branch_deletion", "branch_creation");
    let before = kept("main", "push", 1);
    let on_record = |record: Vec<Value>| w.hub.state().activity = record;
    on_record(vec![
        kept("1.0", gone, 20),
        kept("1.0", new, 10),
        before.clone(),
    ]);
    // An older run that is the tag's own does not take the place of one that can be too.
    let older = row(1, "@refs/tags/1.0", "push", "1.0", &main);
    for (minute, is_its) in [(5, true), (10, false), (15, false), (20, false), (25, true)] {
        w.hub.state().run_rows = Some(vec![older.clone(), made(minute)]);
        match look().await {
            Ok(run) => assert!(is_its && run.unwrap().id == 7, "{minute}"),
            Err(e) => assert!(
                !is_its && e.to_string().contains("delete it"),
                "{minute}: {e}"
            ),
        }
    }
    w.hub.state().run_rows = Some(vec![made(15)]);
    // It was made anew and taken away again in one second, in whatever order that is shown.
    for (a, b) in [(gone, new), (new, gone)] {
        on_record(vec![kept("1.0", a, 20), kept("1.0", b, 20), before.clone()]);
        assert!(look().await.is_err());
    }
    // Another branch says nothing of it, and shows that the record goes back far enough.
    on_record(vec![kept("main", "push", 20), before.clone()]);
    assert!(look().await.unwrap().is_some());
    // Nothing on record, a record that begins later, one out of order, one that cannot be read, and
    // a run without its time: none of them is evidence.
    for record in [
        vec![],
        vec![kept("main", "push", 15)],
        vec![
            kept("main", "push", 16),
            kept("main", "push", 20),
            before.clone(),
        ],
        // Also where that comes after what would have been enough.
        vec![before.clone(), kept("1.0", gone, 20)],
        vec![json!({ "ref": "refs/heads/1.0" }), before.clone()],
    ] {
        on_record(record.clone());
        let e = error(look().await);
        assert!(e.to_string().contains("cannot be told"), "{record:?}: {e}");
    }
    on_record(vec![before.clone()]);
    w.hub.state().run_rows = Some(vec![row(7, "", "push", "1.0", &main)]);
    assert!(look().await.is_err());
    w.hub.state().run_rows = Some(vec![made(15)]);
    assert!(look().await.unwrap().is_some());

    // While there is such a branch no run counts, and none is started.
    w.set("refs/tags/1.0", &main);
    w.set("refs/heads/1.0", &main);
    let start = async || w.client.start_on_tag(REPO, name, "1.0", None).await;
    for e in [error(look().await), error(start().await)] {
        assert!(e.to_string().contains("take the branch away"), "{e}");
        assert!(!is_wrong(&e) && !e.is::<Unanswered>(), "{e}");
    }
    assert!(w.hub.state().started.is_empty());
}

#[tokio::test]
async fn a_release_tags_starts_and_runs_again_with_the_token_of_each_step() {
    let w = World::new();
    let (main, other) = (w.main(), w.beside());
    let name = "Marketplace release";
    w.hub.state().workflows = vec![(name, FILE, "active")];
    assert_eq!(w.client.tag_at(REPO, "1.0").await.unwrap(), None);
    for _ in 0..2 {
        w.client.put_tag(REPO, "1.0", &main).await.unwrap();
    }
    assert_eq!(pushes(&w.calls()), 1);
    let at = w.client.tag_at(REPO, "1.0").await.unwrap();
    assert_eq!(at.as_ref(), Some(&main));
    let e = error(w.client.put_tag(REPO, "1.0", &other).await);
    assert!(is_wrong(&e), "{e}");

    // At its limit nothing is sent, and it is sure that nothing was.
    let now = Some(w.clock.now());
    let late = w.client.start_on_tag(REPO, name, "1.0", now).await;
    let e = error(late);
    assert!(e.to_string().contains("limit is past"), "{e}");
    assert!(!e.is::<Unanswered>());
    assert!(w.client.rerun_failed(REPO, 7, now).await.is_err());
    assert!(w.hub.state().started.is_empty() && w.hub.state().rerun.is_empty());

    // Each token is near its end when it comes, so the request needs another one, and that one
    // comes after the limit.
    let soon = Some(w.clock.now() + Duration::minutes(3));
    let takes = vec![Duration::zero(), Duration::minutes(5)];
    w.hub.state().life = Duration::minutes(2);
    w.hub.state().mint_takes = takes;
    let given = w.hub.state().minted.len();
    let e = error(w.client.rerun_failed(REPO, 7, soon).await);
    assert!(e.to_string().contains("limit is past"), "{e}");
    assert!(!e.is::<Unanswered>() && w.hub.state().rerun.is_empty());
    assert_eq!(w.hub.state().minted.len(), given + 2);
    // In time it goes out with the one that was looked at, and no third is asked for.
    let soon = Some(w.clock.now() + Duration::minutes(3));
    w.client.rerun_failed(REPO, 5, soon).await.unwrap();
    assert_eq!(w.hub.state().minted.len(), given + 4);
    w.hub.state().rerun.clear();
    w.hub.state().life = Duration::hours(1);

    let later = Some(w.clock.now() + Duration::minutes(1));
    let start = w.client.start_on_tag(REPO, name, "1.0", later);
    start.await.unwrap();
    let started = (FILE.to_owned(), "1.0".to_owned(), main.clone());
    assert_eq!(w.hub.state().started, [started]);
    w.client.rerun_failed(REPO, 7, None).await.unwrap();
    assert!(w.client.has_run(REPO, 7).await.unwrap());
    assert!(!w.client.has_run(REPO, 6).await.unwrap());
    // Its answer can be lost, and the jobs run again all the same.
    w.hub.state().lose = Some(0);
    let e = error(w.client.rerun_failed(REPO, 8, None).await);
    assert!(e.is::<Unanswered>(), "{e}");
    assert_eq!(w.hub.state().rerun, [7, 8]);
    w.hub.state().limits = Some("rerun-failed-jobs");
    let e = error(w.client.rerun_failed(REPO, 9, None).await);
    assert!(!e.is::<Unanswered>(), "{e}");

    // A page that somebody made by hand counts with any title.
    let has = async || w.client.has_page(REPO, "1.0", &main).await;
    assert!(!has().await.unwrap());
    let page = json!({
        "id": 1, "tag_name": "1.0", "name": "By hand", "target_commitish": main, "draft": false,
    });
    w.hub.state().pages.insert("1.0".into(), page);
    assert!(has().await.unwrap());
    w.hub.state().pages.clear();
    let made = w.client.make_page(REPO, "1.0", &main, "1.0", "Note");
    made.await.unwrap();
    assert_eq!(w.hub.state().pages["1.0"]["body"], "Note");
}

#[tokio::test]
async fn a_refusal_shows_githubs_words_and_no_token() {
    let w = World::new();
    let read = w.client.step(REPO, Step::Read).await.unwrap();
    let token = "scripted-installation-token-0";
    let next = |status: u16, spent: bool, body: String| {
        w.hub.state().next = Some(Reply {
            status,
            spent,
            body,
            ..Reply::default()
        });
    };
    next(500, false, format!(r#"{{"message":"Bad {token}\nline"}}"#));
    let e = format!("{:?}", error(read.tags().await));
    assert!(
        e.contains("500") && e.contains("Bad [redacted] line"),
        "{e}"
    );
    assert!(!e.contains(token), "{e}");
    next(403, true, "{}".into());
    let e = error(read.tags().await).to_string();
    assert!(e.contains("limit of requests"), "{e}");
    // No redirect is followed, and no odd answer is taken for an empty list.
    for (status, body) in [(302, ""), (404, "{}"), (200, "{}"), (200, "<html>")] {
        next(status, false, body.into());
        assert!(read.tags().await.is_err(), "{status} {body}");
    }
    let mut elsewhere = Reply {
        status: 200,
        body: "[]".into(),
        ..Reply::default()
    };
    elsewhere.links = vec![Some(
        "<https://elsewhere.example/v3/tags>; rel=\"next\"".into(),
    )];
    w.hub.state().next = Some(elsewhere);
    w.calls();
    assert!(read.tags().await.is_err());
    assert_eq!(w.calls(), ["GET tags"]);
}

#[tokio::test]
async fn the_settings_are_read_again_and_a_bad_one_changes_nothing() {
    let w = World::new();
    let (level, line) = w.health();
    assert_eq!(level, Level::Ok);
    for part in [
        "App 7",
        "owner some",
        "answer_wait 30s",
        "max_pages 100",
        "min_life 60s",
        "clock_skew 300s",
        "max_tag_depth 8",
    ] {
        assert!(line.contains(part), "{line}");
    }
    w.public("max_pages = 7");
    assert!(w.health().1.contains("max_pages 7"));
    for bad in [
        "max_pages = 0",
        "page_size = 101",
        "renew_before = \"31m\"",
        "min_life = \"31m\"",
        "clock_skew = \"31m\"",
        "max_tag_depth = 0",
        "answer_wait = \"soon\"",
        "owner = \"a/b\"",
        "surprise = 1",
    ] {
        w.public(bad);
        let (level, line) = w.health();
        assert!(
            level == Level::Warn && line.contains("max_pages 7"),
            "{line}"
        );
        assert!(w.client.step(REPO, Step::Read).await.is_ok(), "{bad}");
    }
    for base in [
        "http://api.example/v3",
        "https://me:hidden@api.example/v3",
        "https://api.example/v3?hidden=1",
        "ftp://api.example",
        "hidden",
    ] {
        w.file(&format!("[release.public]\napi_base = \"{base}\"\n"));
        let (level, line) = w.health();
        assert!(level == Level::Warn && !line.contains("hidden"), "{line}");
    }

    // Neither address has a default: without them there is no GitHub, and nobody is asked.
    w.file("");
    let (level, line) = w.health();
    assert!(
        level == Level::Warn && line.contains("is not set"),
        "{line}"
    );
    w.calls();
    assert!(w.client.tags(REPO).await.is_err());
    assert!(w.calls().is_empty());
    // A key that others can read is not used.
    w.public("");
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(w.key.path(), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(w.health().1.contains("0600"));
    assert!(w.client.tags(REPO).await.is_err());
}

// --- What the public has open --------------------------------------------------------------

/// One entry of GitHub's list, of an account that is this to the repository.
fn entry(number: u64, day: u32, association: &str) -> Value {
    json!({
        "number": number, "title": format!("Title {number}"), "body": "It fails.",
        "created_at": format!("2026-12-{day:02}T10:00:00Z"),
        "user": { "login": "some-one", "type": "User" }, "author_association": association,
    })
}

#[tokio::test]
async fn what_the_public_has_open_is_read_whole_and_nothing_else() {
    let w = World::new();
    w.public("page_size = 2");
    let mut pull = entry(18, 9, "FIRST_TIME_CONTRIBUTOR");
    pull["pull_request"] = json!({ "url": "https://elsewhere.example/18" });
    pull["html_url"] = json!("https://elsewhere.example/18");
    let mut bot = entry(17, 8, "NONE");
    bot["user"]["type"] = json!("Bot");
    // Its account is gone, and it has no text.
    let mut gone = entry(13, 5, "NONE");
    (gone["user"], gone["body"]) = (Value::Null, Value::Null);
    w.hub.state().opened = vec![
        pull,
        bot,
        entry(16, 7, "OWNER"),
        entry(15, 7, "MEMBER"),
        entry(14, 6, "COLLABORATOR"),
        gone,
        entry(12, 4, "CONTRIBUTOR"),
        entry(11, 3, "NONE"),
        entry(10, 2, "NONE"),
        entry(9, 1, "NONE"),
    ];
    let from: Time = "2026-12-04T10:00:00Z".parse().unwrap();
    let opened = w.client.opened(REPO, from).await.unwrap();
    let numbers: Vec<_> = opened.iter().map(|item| item.number).collect();
    assert_eq!(numbers, [18, 13, 12]);
    // The address is by the settings, and not by what the answer says.
    assert!(opened[0].pull);
    assert_eq!(opened[0].url, format!("{WEB}/{OWNER}/{REPO}/pull/18"));
    assert_eq!(opened[2].url, format!("{WEB}/{OWNER}/{REPO}/issues/12"));
    assert_eq!((opened[1].by.as_deref(), &*opened[1].body), (None, ""));
    assert_eq!(opened[2].by.as_deref(), Some("some-one"));
    // It reads no page after the one with the first that is too old.
    assert_eq!(w.calls(), ["GET issues"; 4]);
    let minted = w.hub.state().minted.clone();
    assert_eq!(minted, [(REPO.to_owned(), Step::Intake.rights())]);

    let complete = w.hub.state().opened.clone();
    for (at, field) in [(3, "author_association"), (1, "type"), (1, "user")] {
        let mut rows = complete.clone();
        let entry = &mut rows[at];
        let object = match field {
            "type" => &mut entry["user"],
            _ => entry,
        };
        object.as_object_mut().unwrap().remove(field);
        w.hub.state().opened = rows;
        assert!(w.client.opened(REPO, from).await.is_err(), "{field}");
    }
    w.hub.state().opened = complete;
    let restored = w.client.opened(REPO, from).await.unwrap();
    let again: Vec<_> = restored.iter().map(|i| i.number).collect();
    assert_eq!(again, numbers);
}

#[tokio::test]
async fn a_list_that_is_not_whole_is_an_error() {
    let w = World::new();
    w.public("page_size = 1\nmax_pages = 1");
    w.hub.state().opened = vec![entry(2, 9, "NONE"), entry(1, 8, "NONE")];
    let e = error(w.client.opened(REPO, Time::UNIX_EPOCH).await);
    assert!(e.to_string().contains("more than 1 pages"), "{e}");
    let w = World::new();
    w.hub.state().opened = vec![json!({ "number": 1 })];
    let e = error(w.client.opened(REPO, Time::UNIX_EPOCH).await);
    assert!(e.to_string().contains("cannot be read"), "{e}");
}

// --- The proof on a scratch repository ----------------------------------------------------

/// Each part of a proof with its end.
fn parts(value: &Value) -> Vec<(&str, &str)> {
    let rows = value["parts"].as_array().unwrap().iter();
    rows.map(|row| (row["part"].as_str().unwrap(), row["end"].as_str().unwrap()))
        .collect()
}

fn text(result: &Result<Done>) -> &str {
    match result {
        Ok(done) => &done.text,
        Err(e) => &e.downcast_ref::<WithValue>().unwrap().text,
    }
}

/// Those that were not proved, with their end.
fn open(result: &Result<Done>) -> Vec<(String, String)> {
    let value = match result {
        Ok(done) => &done.value,
        Err(e) => &e.downcast_ref::<WithValue>().unwrap().value,
    };
    let open = parts(value).into_iter().filter(|(_, end)| *end != "proved");
    open.map(|(a, b)| (a.into(), b.into())).collect()
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    of.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
}

#[tokio::test]
async fn the_proof_uses_every_step_and_cleans_up() {
    let w = World::scratch();
    w.hub.state().unknown_for = 3;
    let before = w.main();
    let done = prove(&w.client, SCRATCH).await;
    assert!(done.is_ok(), "{}", text(&done));
    let done = done.unwrap();
    let names: Vec<_> = parts(&done.value)
        .into_iter()
        .map(|(part, _)| part)
        .collect();
    assert_eq!(
        names,
        [
            "rights",
            "read",
            "narrow",
            "sync",
            "bypass",
            "branch",
            "start",
            "watch",
            "tag",
            "tag starts",
            "page",
            "branch alone",
            "tag alone",
            "tap",
            "issue",
            "intake",
            "clean"
        ]
    );
    assert!(!done.text.contains("scripted-installation-token"));
    let state = w.hub.state();
    for step in Step::ALL {
        let used = (SCRATCH.to_owned(), step.rights());
        assert!(state.minted.contains(&used), "{}", step.word());
    }
    use github::Store as _;
    let refs = state.store.refs();
    assert_eq!(refs.keys().collect::<Vec<_>>(), ["refs/heads/main"]);
    assert_eq!(
        state.store.holds(&refs["refs/heads/main"], &before),
        Some(true)
    );
    assert!(state.pages.is_empty() && state.issues == [false]);
}

#[tokio::test]
async fn the_proof_says_whether_a_push_needs_the_right_to_workflows() {
    let alone = rights(&[("contents", "write")]);
    for (guarded, says) in [
        (
            true,
            "was refused: `STEP` needs `workflows write` (git push",
        ),
        (false, "was taken: `STEP` does not need `workflows write`"),
    ] {
        let w = World::scratch();
        w.hub.state().guarded = guarded;
        let done = prove(&w.client, SCRATCH).await;
        assert!(done.is_ok(), "{}", text(&done));
        for step in ["branch", "tag"] {
            let row = format!("{step} alone: a push with `contents write` alone ");
            let line = text(&done).lines().find(|l| l.contains(&row));
            let says = says.replace("STEP", step);
            assert!(line.unwrap().contains(&says), "{}", text(&done));
        }
        assert!(
            w.hub
                .state()
                .minted
                .contains(&(SCRATCH.into(), alone.clone()))
        );
        only_main(&w);
    }
}

#[tokio::test]
async fn the_names_of_further_rights_are_shown_as_githubs_words() {
    let w = World::scratch();
    w.public("max_message = 40");
    let more = format!("odd\u{1b}[31m\n{}", "x".repeat(500));
    w.hub
        .state()
        .installed
        .as_mut()
        .unwrap()
        .insert(more, "write".into());
    let done = prove(&w.client, SCRATCH).await;
    let shown = text(&done).lines().next().unwrap();
    let more = shown.split("more than the unit uses: ").nth(1).unwrap();
    assert!(more.starts_with("odd\u{fffd}[31m xxx"), "{more}");
    assert_eq!(more.chars().count(), 40);
}

/// Nothing of a proof is left but what it says: no ref beside `main`, no page and no open
/// pull request.
fn only_main(w: &World) {
    use github::Store as _;
    let state = w.hub.state();
    let refs = state.store.refs();
    assert_eq!(refs.keys().collect::<Vec<_>>(), ["refs/heads/main"]);
    assert!(state.pages.is_empty() && state.pulls.iter().all(|pull| !pull.open));
}

#[tokio::test]
async fn what_a_part_made_before_it_failed_is_taken_away_too() {
    // A token that has more than its step.
    let w = World::scratch();
    w.hub.state().loose = true;
    let done = prove(&w.client, SCRATCH).await;
    assert_eq!(open(&done), pairs(&[("narrow", "failed")]));
    only_main(&w);
    // The tap's branch is pushed, and its pull request cannot be opened.
    let w = World::scratch();
    w.hub
        .state()
        .installed
        .as_mut()
        .unwrap()
        .insert("pull_requests".into(), "read".into());
    let done = prove(&w.client, SCRATCH).await;
    assert_eq!(
        open(&done),
        pairs(&[("rights", "failed"), ("tap", "failed")])
    );
    assert!(
        w.calls()
            .iter()
            .any(|c| c.starts_with("push refs/heads/proof-tap-"))
    );
    only_main(&w);
}

/// Without a token to take the refs away, each is named, and so is what else is left.
#[tokio::test]
async fn what_cannot_be_taken_away_is_named_also_without_a_token() {
    let w = World::scratch();
    w.hub
        .state()
        .installed
        .as_mut()
        .unwrap()
        .remove("workflows");
    let done = prove(&w.client, SCRATCH).await;
    let line = text(&done).lines().find(|l| l.contains("may be left"));
    let line = line.unwrap_or_else(|| panic!("{}", text(&done)));
    for part in ["heads/proof-tap-", "tags/proof-", "token for tag"] {
        assert!(line.contains(part), "{part}: {line}");
    }
}

#[tokio::test]
async fn a_right_that_is_missing_fails_its_parts_and_no_others() {
    for (right, failed) in [
        ("workflows", &["sync"][..]),
        ("actions", &["start"]),
        ("checks", &["tag starts", "tap"]),
        ("pull_requests", &["tap", "intake"]),
        ("issues", &["issue", "intake"]),
    ] {
        let w = World::scratch();
        w.hub.state().installed.as_mut().unwrap().remove(right);
        let done = prove(&w.client, SCRATCH).await;
        assert!(done.is_err());
        let open = open(&done);
        assert!(text(&done).contains(&format!("the App lacks {right}")));
        assert!(open.contains(&("rights".into(), "failed".into())));
        for part in failed {
            let end = open.iter().find(|(name, _)| name == part);
            assert_eq!(end.expect(part).1, "failed", "{right}: {}", text(&done));
        }
        assert!(
            !open
                .iter()
                .any(|(name, _)| name == "read" || name == "narrow")
        );
    }
}

#[tokio::test]
async fn what_shows_nothing_is_not_called_proved() {
    // No rule on main: the place in its bypass list is not seen.
    let w = World::scratch();
    w.hub.state().rules = vec!["deletion"];
    let done = prove(&w.client, SCRATCH).await;
    assert_eq!(open(&done), pairs(&[("bypass", "not proved")]));
    // A rule that holds the App too.
    let w = World::scratch();
    w.hub.state().bypass = false;
    let done = prove(&w.client, SCRATCH).await;
    let ends = open(&done);
    assert!(ends.starts_with(&pairs(&[("sync", "failed"), ("bypass", "not proved")])));
    assert!(text(&done).contains("rule violations"), "{}", text(&done));
    // A tag that starts nothing, and a workflow that fails.
    let w = World::scratch();
    w.hub.state().tag_starts = Vec::new();
    let done = prove(&w.client, SCRATCH).await;
    assert_eq!(open(&done), pairs(&[("tag starts", "failed")]));
    let w = World::scratch();
    w.hub.state().ends = Some("failure");
    let done = prove(&w.client, SCRATCH).await;
    assert_eq!(
        open(&done),
        pairs(&[("watch", "failed"), ("tag starts", "failed")])
    );
}

#[tokio::test]
async fn a_proof_that_was_cut_off_at_any_write_can_be_run_again() {
    let mut writes = 0;
    loop {
        let w = World::scratch();
        w.hub.state().lose = Some(writes);
        let _ = prove(&w.client, SCRATCH).await;
        if w.hub.state().lose.is_some() {
            break;
        }
        // Also what was written with no answer is taken away.
        only_main(&w);
        w.clock.advance(Duration::seconds(1));
        let again = prove(&w.client, SCRATCH).await;
        assert!(again.is_ok(), "write {writes}: {}", text(&again));
        writes += 1;
    }
    assert!(writes > 10, "{writes}");
}

#[tokio::test]
async fn the_proof_takes_no_repository_of_the_list() {
    for repo in [REPO, TAP, "hgl_spec", "another", "a/scratch", ""] {
        let w = World::new();
        assert!(w.client.on_scratch(repo).is_err(), "{repo}");
    }
    let w = World::scratch();
    assert!(w.client.step(REPO, Step::Read).await.is_err());
    assert!(w.hub.state().minted.is_empty());
}

// --- The sync ----------------------------------------------------------------------------

/// A landing on the forge, on top of `on`.
fn landed(w: &World, on: &str) -> String {
    w.hub.state().store.commit(&[on])
}

fn pushes(calls: &[String]) -> usize {
    calls.iter().filter(|c| c.starts_with("push")).count()
}

const BY: &str = "Test <test@example.invalid>";

#[tokio::test]
async fn a_sync_is_one_commit_with_both_parents_and_the_forges_tree() {
    use github::Store as _;
    let w = World::new();
    let mut public = w.main();
    let mut main = public.clone();
    // Day after day, each on top of the sync commit before.
    for _ in 0..3 {
        main = landed(&w, &main);
        let made = w.client.bring_up(REPO, &main, BY).await.unwrap();
        assert_eq!(made, w.main());
        {
            let state = w.hub.state();
            assert_eq!(state.store.parents(&made), [public, main.clone()]);
            assert_eq!(state.store.tree(&made), state.store.tree(&main));
        }
        assert!(w.client.on_main(REPO, &main).await.unwrap());
        public = made;
    }
    assert_eq!(pushes(&w.calls()), 3);
    // It is there: also where the forge's was read before a later one was synced.
    let older = w.hub.state().store.parents(&main)[0].clone();
    for main in [&main, &older] {
        assert_eq!(w.client.bring_up(REPO, main, BY).await.unwrap(), public);
    }
    assert_eq!((pushes(&w.calls()), w.main()), (0, public));
}

#[tokio::test]
async fn a_commit_of_githubs_own_is_never_pushed_over() {
    let w = World::new();
    let start = w.main();
    let main = landed(&w, &start);
    let synced = w.client.bring_up(REPO, &main, BY).await.unwrap();
    let main = landed(&w, &main);
    // On top of a sync commit: an ordinary one, and a merge of the forge's with a tree of
    // its own.
    let (plain, merge) = {
        let store = &mut w.hub.state().store;
        (store.commit(&[&synced]), store.commit(&[&synced, &main]))
    };
    w.calls();
    for own in [plain, merge] {
        w.set("refs/heads/main", &own);
        let next = landed(&w, &main);
        let e = error(w.client.bring_up(REPO, &next, BY).await);
        let foreign = e.downcast_ref::<Foreign>().unwrap();
        assert_eq!((&foreign.commit, w.main()), (&own, own.clone()));
        // The forge gets it as an ordinary change, and the next one passes.
        let brought = w.hub.state().store.commit(&[&next, &own]);
        w.client.bring_up(REPO, &brought, BY).await.unwrap();
        assert!(w.client.on_main(REPO, &brought).await.unwrap());
    }
    assert_eq!(pushes(&w.calls()), 2);
}

#[tokio::test]
async fn a_repository_that_is_not_there_or_has_no_main_is_not_made() {
    use github::Store as _;
    let w = World::new();
    let main = landed(&w, &w.main());
    w.hub.state().store.set("refs/heads/main", None);
    let e = error(w.client.bring_up(REPO, &main, BY).await);
    assert!(is_wrong(&e) && e.to_string().contains("no main"), "{e}");
    w.hub.state().installed = None;
    assert!(w.client.bring_up(REPO, &main, BY).await.is_err());
    // It asked, and wrote nothing.
    assert_eq!(w.calls(), ["GET git/ref/heads/main"]);
    assert!(w.hub.state().store.refs().is_empty());
    // The tap is not brought up from here.
    assert!(w.client.bring_up(TAP, &main, BY).await.is_err());
}

#[tokio::test]
async fn a_sync_that_was_cut_off_or_overtaken_is_right_after_the_next() {
    let w = World::new();
    let main = landed(&w, &w.main());
    // The answer to the push is lost.
    w.hub.state().lose = Some(0);
    let made = w.client.bring_up(REPO, &main, BY).await.unwrap();
    assert_eq!(made, w.main());
    // Stopped before the push: the commit is in the copy alone, and is made again.
    let next = landed(&w, &main);
    w.hub.state().store.commit_like(&[&made, &next], &next);
    w.calls();
    w.client.bring_up(REPO, &next, BY).await.unwrap();
    assert_eq!(pushes(&w.calls()), 1);
    // What GitHub has then is compared, whatever was pushed.
    let main = landed(&w, &next);
    w.hub.state().another_tree = true;
    let e = error(w.client.bring_up(REPO, &main, BY).await);
    assert!(
        is_wrong(&e) && e.to_string().contains("its tree is not that"),
        "{e}"
    );
    // A rule of GitHub's stops the push, and nothing moves.
    let w = World::new();
    let (held, later) = (w.main(), landed(&w, &w.main()));
    w.hub.state().bypass = false;
    let e = error(w.client.bring_up(REPO, &later, BY).await);
    // It came past the look for a foreign commit.
    assert_eq!(
        e.downcast_ref(),
        Some(&hgl_ai_release::sources::At::Push),
        "{e:#}"
    );
    assert_eq!(w.main(), held);
}

#[tokio::test]
async fn the_tap_is_read_with_a_token_that_only_reads() {
    let w = World::new();
    assert_eq!(w.client.take_main(TAP).await.unwrap(), w.main());
    let minted = w.hub.state().minted.clone();
    assert_eq!(minted, [(TAP.to_owned(), Step::Read.rights())]);
}

/// A forge whose `main` is at this commit of GitHub's store, and pins nothing.
struct At(String);

#[async_trait]
impl Forge for At {
    async fn look(&self, _: &str) -> Result<Seen> {
        let main = self.0.clone();
        Ok(Seen { main, tags: vec![] })
    }
    async fn line(&self, _: &str, _: &str) -> Result<Vec<Landing>> {
        unreachable!("a sync reads no line")
    }
    async fn texts(&self, _: &str, _: &[(&str, &str)]) -> Result<Vec<Option<String>>> {
        unreachable!("a sync reads no file")
    }
    async fn pins(&self, _: &str, _: &str) -> Result<Vec<Pin>> {
        Ok(Vec::new())
    }
    async fn title(&self, _: &str, _: u64) -> Result<String> {
        unreachable!("a sync reads no title")
    }
    async fn beyond(&self, _: &str, _: &str, _: &str) -> Result<Vec<Extra>> {
        unreachable!("only the tap asks this")
    }
    async fn push_main(&self, _: &str, _: &str, _: &str) -> Result<()> {
        unreachable!("only the tap is pushed")
    }
    async fn own_tag(&self, _: &str, _: &str) -> Result<Option<String>> {
        unreachable!("only a release asks this")
    }
    async fn push_tag(&self, _: &str, _: &str, _: &str) -> Result<()> {
        unreachable!("only a release is tagged")
    }
}

/// The sync of `REPO` with the forge at `main`, as after a start: whether it stopped, with
/// what `health` says of it.
async fn synced(w: World, main: &str) -> (World, bool, String) {
    w.public("[release.sync]\nserves = [\"hgraph\"]");
    let World {
        clock,
        hub,
        client,
        key,
        dir,
    } = w;
    let client = Arc::new(client);
    let bus = MemoryHub::new(Arc::new(clock.clone())).connect("release");
    let figures = Arc::new(Live::new(Some(dir.path().join("host.toml"))));
    let list = Arc::new(List::own().unwrap());
    let forge = Arc::new(At(main.to_owned()));
    let syncer = Syncer::new(Arc::new(bus), list, figures, forge, client.clone());
    syncer.ask_all();
    // One that stops is not tried again.
    assert_eq!(syncer.pass().await, None);
    let check = syncer.checks().swap_remove(1);
    drop(syncer);
    let client = Arc::into_inner(client).unwrap();
    let w = World {
        clock,
        hub,
        client,
        key,
        dir,
    };
    (w, check.level != Level::Ok, check.detail)
}

/// What the operator is told by, where the sync of `main` is wrong.
async fn cause(w: &World, main: &str) -> (&'static str, Option<String>) {
    let e = error(w.client.is_synced(REPO, main).await);
    e.downcast_ref::<Wrong>().unwrap().cause.clone().unwrap()
}

#[tokio::test]
async fn a_sync_with_another_tree_stays_a_stop_until_the_trees_are_equal() {
    let w = World::new();
    let main = landed(&w, &w.main());
    w.hub.state().another_tree = true;
    let (w, stopped, said) = synced(w, &main).await;
    assert!(stopped && said.contains("its tree is not that"), "{said}");
    let there = w.main();
    assert_eq!(cause(&w, &main).await, ("other_tree", Some(there)));
    w.hub.state().another_tree = false;
    // The next tick, by another start of the service: GitHub holds the commit by now.
    assert!(w.client.on_main(REPO, &main).await.unwrap());
    let (w, stopped, said) = synced(w, &main).await;
    assert!(stopped && said.contains("its tree is not that"), "{said}");
    assert_eq!(pushes(&w.calls()), 1);
    // The forge takes what is there, and the next sync has its tree.
    let public = w.main();
    let brought = w.hub.state().store.commit(&[&main, &public]);
    let (w, stopped, said) = synced(w, &brought).await;
    assert!(!stopped && said.starts_with("in sync with"), "{said}");
    let (w, stopped, _) = synced(w, &brought).await;
    assert!(!stopped);
    assert_eq!(pushes(&w.calls()), 1);
}

/// Another service brought a later landing there. The one that looked before that is not
/// told of a fault: it looks at the forge again.
#[tokio::test]
async fn a_main_that_a_later_sync_brought_up_is_no_stop() {
    let w = World::new();
    let first = landed(&w, &w.main());
    let second = landed(&w, &first);
    w.client.bring_up(REPO, &second, BY).await.unwrap();
    let e = error(w.client.is_synced(REPO, &first).await);
    assert!(
        !is_wrong(&e) && format!("{e:#}").contains("looked at again"),
        "{e:#}"
    );
    assert!(w.client.is_synced(REPO, &second).await.unwrap());
}

#[tokio::test]
async fn a_repository_without_a_main_on_github_stops_at_once() {
    use github::Store as _;
    let w = World::new();
    let main = landed(&w, &w.main());
    w.hub.state().store.set("refs/heads/main", None);
    let (w, stopped, said) = synced(w, &main).await;
    assert!(stopped && said.contains("hgraph has no main"), "{said}");
    assert!(!said.contains("until the limit"), "{said}");
    assert_eq!(w.calls(), ["GET git/ref/heads/main"]);
    assert_eq!(cause(&w, &main).await, ("no_main", None));
}
