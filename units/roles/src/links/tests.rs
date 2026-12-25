use super::*;
use crate::{Env, job::example};
use serde_json::json;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const BUILD: &str = "20261218-170511-b07e42";

fn limits(dir: &std::path::Path) -> Limits {
    let file = dir.join("host.toml");
    let set = "[roles]\nclone_url = \"https://forge.invalid/team/{repo}.git\"\n";
    std::fs::write(&file, set).unwrap();
    Limits::read(&Env::from([
        ("HGL_AI_HOST_FILE".into(), file.into()),
        ("XDG_STATE_HOME".into(), dir.into()),
    ]))
}

/// The deputy's job with `record` laid over the example's thread record.
fn job(record: Value) -> Job {
    let mut v = example("deputy-answers");
    for (key, value) in record.as_object().unwrap() {
        v["owner_thread"]["record"][key] = value.clone();
    }
    let j = Job::parse(&v).unwrap();
    j.reads.begin(&j);
    j
}

/// Whether a message of `j` may link the record `to`, whatever thread it goes to.
fn may(j: &Job, to: &str) -> bool {
    may_in(j, None, to)
}

/// The same of a message in `thread`.
fn may_in(j: &Job, thread: Option<&str>, to: &str) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let limits = limits(dir.path());
    match target(&limits, to) {
        Ok(Target::Record(key)) => stands(&j.reads.records(&limits, thread), &key),
        other => panic!("{to} is no record: {other:?}"),
    }
}

fn sent(j: &Job, kind: &str, body: Value, value: Value) {
    let reply = json!({"ok":{"id":"req-1","state":"done","value":value}});
    let asked = json!({"kind":kind,"body":body});
    j.reads
        .reply(j, "send", &asked, reply.to_string().as_bytes());
}

fn read(j: &Job, doc: &str, ok: Value) {
    let reply = json!({"ok":ok}).to_string();
    j.reads
        .reply(j, "read", &json!({"doc":doc}), reply.as_bytes());
}

/// The job for an event that woke the deputy.
fn woken(title: &str, link: &str) -> Job {
    let mut v = example("deputy-answers");
    v.as_object_mut().unwrap().remove("owner_thread");
    v["notes"][0]["note"] = crate::job::contract("roles/note.wake.v1.examples/ok/beside.json");
    let event = &mut v["notes"][0]["note"]["body"]["event"];
    event["title"] = json!(title);
    event["link"] = json!(link);
    let j = Job::parse(&v).unwrap();
    j.reads.begin(&j);
    j
}

#[test]
fn a_wake_may_link_what_the_thread_that_it_writes_in_names() {
    let j = woken("A roll-back", "https://console.example/deploy");
    let (chosen, other) = (Some("c-39470001"), Some("c-39470002"));
    assert!(!may_in(&j, chosen, "demo#7"));
    let record = json!({"id":"c-39470001","title":"Lander queue",
        "messages":[{"sender":"owner","body":"See demo#7."},
            {"sender":"deputy","body":"Or demo#90."}]});
    let doc = "doc.owner.thread.c-39470001";
    read(&j, doc, json!({"value":record,"revision":7}));
    assert!(may_in(&j, chosen, "demo#7") && !may_in(&j, chosen, "demo#90"));
    // The thread itself was read. What it names stands in no other.
    assert!(may_in(&j, other, "c-39470001") && !may_in(&j, other, "demo#7"));
    assert!(!may(&j, "demo#7"));
    let page = json!({"thread":"c-39470002",
        "messages":[{"sender":"owner","body":"See demo#8."}]});
    sent(&j, THREADS, json!({"thread":"c-39470002"}), page);
    assert!(may_in(&j, other, "demo#8") && !may_in(&j, chosen, "demo#8"));
}

#[tokio::test]
async fn a_wake_links_its_event_by_a_word_whatever_the_link_is() {
    let stop = Stop::new(&Env::new());
    for link in [
        "https://console.example/?at=1&by='a'",
        "evt.deploy.rolled_back evt-1",
    ] {
        let j = woken("A roll-back", link);
        let mut body = json!({"links":[{"to":EVENT,"text":"The event"},{"to":"c-39470001"}]});
        name_event(&j, &mut body);
        let named = json!([{"to":link,"text":"The event"},{"to":"c-39470001"}]);
        assert_eq!(body["links"], named);
        let own = json!({"links":[named[0]]});
        assert_eq!(check(&j, &stop, None, &own).await, Ok(()), "{link}");
    }
    // The owner's words are no event.
    let owners = job(json!({}));
    let mut body = json!({"links":[{"to":EVENT}]});
    name_event(&owners, &mut body);
    assert_eq!(body, json!({"links":[{"to":EVENT}]}));
    let why = check(&owners, &stop, None, &body).await.unwrap_err();
    assert!(why.contains("names no record"), "{why}");
}

#[tokio::test]
async fn a_wake_may_link_its_event_where_that_has_no_page() {
    let bare = "evt.deploy.rolled_back evt-1";
    let link = |to: &str| json!({"links":[{"to":to}]});
    let stop = Stop::new(&Env::new());
    let j = woken("A roll-back", bare);
    assert_eq!(check(&j, &stop, None, &link(bare)).await, Ok(()));
    for other in ["evt.deploy.rolled_back evt-2", "evt-1"] {
        let why = check(&j, &stop, None, &link(other)).await.unwrap_err();
        assert!(why.contains("names no record"), "{why}");
    }
    let owners = job(json!({}));
    assert!(check(&owners, &stop, None, &link(bare)).await.is_err());
}

#[test]
fn a_wake_may_link_its_event_and_what_the_event_names() {
    let page = "https://console.example/deploy";
    let j = woken("demo#12 needs a decision: two ways", page);
    assert!(may(&j, page) && may(&j, "demo#12"));
    assert!(!may(&j, "demo#13") && !may(&j, "c-39470001"));
    let j = woken("A pull request", "https://forge.invalid/team/demo/pulls/40");
    assert!(may(&j, "demo#40"));
    // The thread of the event is the turn's own, so what its record names stands in it.
    let j = woken("A thread", "https://console.example/t/c-39470001");
    assert!(may(&j, "c-39470001") && !may(&j, "demo#7"));
    let record = json!({"id":"c-39470001","messages":[{"sender":"owner","body":"See demo#7."}]});
    let doc = "doc.owner.thread.c-39470001";
    read(&j, doc, json!({"value":record,"revision":7}));
    assert!(may(&j, "demo#7"));
}

#[test]
fn a_link_is_to_a_record_or_into_a_repository() {
    let dir = tempfile::tempdir().unwrap();
    let limits = limits(dir.path());
    let to = |to: &str| target(&limits, to);
    for (link, record) in [
        ("demo#12", "demo#12"),
        ("Demo#12", "demo#12"),
        ("https://forge.invalid/team/demo/issues/12", "demo#12"),
        (
            "https://forge.invalid/team/demo/pulls/12#comment-5",
            "demo#12",
        ),
        ("c-39470001", "c-39470001"),
        ("doc.owner.thread.c-39470001", "c-39470001"),
        (BUILD, BUILD),
        (
            "doc.builder.build.20261218-170511-b07e42",
            "doc.builder.build.20261218-170511-b07e42",
        ),
        (
            "doc.tester.run.20261218-170511-b07e42",
            "doc.tester.run.20261218-170511-b07e42",
        ),
        ("doc.demo#12", "doc.demo#12"),
        ("doc.rules", "doc.rules"),
        (COMMIT, COMMIT),
        ("https://other.invalid/page", "https://other.invalid/page"),
    ] {
        assert_eq!(to(link), Ok(Target::Record(record.into())), "{link}");
    }
    let place = |commit: Option<&str>, file: Option<&str>| -> Result<Target, String> {
        Ok(Target::Repository {
            repo: "demo".into(),
            commit: commit.map(str::to_owned),
            file: file.map(str::to_owned),
        })
    };
    let at = |rest: &str| to(&format!("https://forge.invalid/team/demo{rest}"));
    assert_eq!(at(""), place(None, None));
    assert_eq!(
        at("/src/branch/main/docs/a%20b.md#part"),
        place(None, Some("docs/a b.md"))
    );
    assert_eq!(at("/src/branch/main"), place(None, None));
    // Other ways to write the same address.
    let same = place(None, Some("a.md"));
    assert_eq!(at("/%73rc/branch/main/a.md"), same);
    for start in [
        "https://FORGE.invalid/team",
        "https://forge.invalid:443/team",
        "https://forge.invalid./team",
        "https://forge.invalid:0443/team",
        "https:///forge.invalid/team",
        "https://forge.invalid/%74eam",
    ] {
        let link = format!("{start}/demo/src/branch/main/a.md");
        assert_eq!(to(&link), same, "{link}");
    }
    // Another repository may be meant, or none.
    for start in [
        "https://forge.invalid/Team",
        "https://forge.invalid//team",
        "https://user@forge.invalid/team",
        "http://forge.invalid/team",
        "http://forge.invalid:80/team",
    ] {
        let link = format!("{start}/demo/src/branch/main/a.md");
        assert!(to(&link).is_err(), "{link}");
    }
    for bad in [
        "https://:8443/page",
        "https://",
        "https://other.invalid:port/a",
    ] {
        assert!(to(bad).is_err(), "{bad}");
    }
    for page in [
        "https://forge.invalid:8443/team/demo/src/branch/main/a.md",
        // The usual port of the other scheme.
        "https://forge.invalid:80/team/demo/src/branch/main/a.md",
        "http://forge.invalid:443/team/demo/src/branch/main/a.md",
        "https://forge.invalid/team/demo/wiki/a%2Fb",
        "https://forge.invalid/team",
        "https://forge.invalid/other/demo/src/branch/main/a.md",
        "https://other.invalid/a//b",
    ] {
        assert_eq!(to(page), Ok(Target::Record(page.into())), "{page}");
    }
    // What is checked is what the address says.
    for rest in [
        "/src/branch/main/docs//a.md",
        "/src/branch/main/docs/",
        "/src/branch/main/docs/../a.md",
        "/src/branch/main/docs/%2e%2e/a.md",
        "/src/branch/main/docs%2Fa.md",
        "/src/branch/v3/a.md",
        "/issues/12/anything",
        "/raw/branch/main/a.md",
        "/blob/main/a.md",
        "/tree/main",
        "/pull/12",
        "/%62lob/main/a.md",
        "/%69ssues/12/anything",
        "/src/branch/main/docs%5Ca.md",
        "/wiki/a%5Cb",
        "%2Fsrc/branch/main/a.md",
        "/wiki/../src/branch/main/a.md",
        "/src/branch/main/docs\\..\\a.md",
        "/pulls/12/",
        "//issues/12",
    ] {
        assert!(at(rest).is_err(), "{rest}");
    }
    assert_eq!(at(&format!("/commit/{COMMIT}")), place(Some(COMMIT), None));
    assert_eq!(
        at(&format!("/src/commit/{COMMIT}/a.md?plain=1")),
        place(Some(COMMIT), Some("a.md"))
    );
    for (link, why) in [
        ("#12", "names no repository"),
        ("12", "names no record"),
        ("demo#0", "names no record"),
        ("team/demo#12", "names no record"),
        ("docs/a.md", "names no record"),
        ("0123456", "names no record"),
        ("", "names no record"),
        ("https://forge.invalid/team/demo/issues/new", "no issue"),
        (
            "https://forge.invalid/team/demo/commit/0123456",
            "whole commit ID",
        ),
        (
            "https://forge.invalid/team/demo/src/branch/main/%zz",
            "cannot be read",
        ),
    ] {
        let got = to(link).unwrap_err();
        assert!(got.contains(why), "{link}: {got}");
    }
}

#[test]
fn what_the_bridge_answered_counts_as_read() {
    let j = job(json!({}));
    assert!(may(&j, "c-39470001") && !may(&j, "demo#12"));
    // It has no such document.
    read(&j, "doc.state.task.demo.12", json!({"missing":true}));
    assert!(!may(&j, "demo#12") && !may(&j, "doc.state.task.demo.12"));
    let task = json!({"repo":"demo","issue":12,"head":COMMIT});
    read(
        &j,
        "doc.state.task.demo.12",
        json!({"value":task,"revision":3}),
    );
    for to in ["demo#12", "doc.state.task.demo.12", COMMIT] {
        assert!(may(&j, to), "{to}");
    }
    // Another document of that task was not read, and a build is not its task.
    assert!(!may(&j, "doc.state.timeline.demo.12"));
    let build = json!({"id":BUILD,"repo":"demo","issue":13});
    let name = format!("doc.builder.build.{BUILD}");
    read(&j, &name, json!({"value":build,"revision":1}));
    assert!(may(&j, BUILD) && may(&j, &name) && !may(&j, "demo#13"));
    assert!(!may(&j, &format!("doc.tester.run.{BUILD}")));
    // A day's line sums a landing up.
    let day = json!({"day":"2026-12-22","lines":[{"kind":"landing","repo":"demo","pr":32}]});
    let name = "doc.state.day.2026-12-22";
    read(&j, name, json!({"value":day,"revision":1}));
    assert!(may(&j, name) && !may(&j, "demo#32"));
    // A list has names alone.
    let names = json!({"ok":{"names":["doc.state.task.demo.14"]}}).to_string();
    let prefix = json!({"prefix":"doc.state.task."});
    j.reads.reply(&j, "list", &prefix, names.as_bytes());
    assert!(!may(&j, "doc.state.task.demo.14"));
}

#[test]
fn a_record_that_a_search_gave_counts_as_read() {
    let j = job(json!({}));
    let row = |n: u64| json!({"repo":"demo","issue":n,"title":"See demo#99"});
    sent(&j, FIND, json!({}), json!({"issues":[row(21), row(22)]}));
    sent(&j, FIND, json!({}), json!({"issue":row(23)}));
    let found = json!({
        "threads":[{"id":"q-0badc0de","title":"Weekly?","updated_at":"20261201T090000Z"}],
        "days":[{"day":"2026-12-22","kind":"landing","repo":"demo","issue":31,"pr":32}]});
    sent(&j, THREADS, json!({}), found);
    for to in [
        "demo#21",
        "demo#22",
        "demo#23",
        "q-0badc0de",
        "demo#31",
        "demo#32",
        "doc.state.day.2026-12-22",
    ] {
        assert!(may(&j, to), "{to}");
    }
    // What a found record names was not read itself.
    assert!(!may(&j, "demo#99"));

    let asked = json!({"id":BUILD});
    let gone = json!({"gone":"with-task"});
    sent(&j, "req.builder.log", asked.clone(), gone);
    assert!(!may(&j, BUILD));
    let refused = json!({"ok":{"id":"req-1","state":"refused","reason":"no such build"}});
    let log = json!({"kind":"req.builder.log","body":asked.clone()});
    j.reads
        .reply(&j, "send", &log, refused.to_string().as_bytes());
    assert!(!may(&j, BUILD));
    sent(&j, "req.builder.log", asked, json!({"data":""}));
    assert!(may(&j, BUILD) && may(&j, &format!("doc.builder.build.{BUILD}")));
    assert!(!may(&j, &format!("doc.tester.run.{BUILD}")));
}

#[test]
fn a_record_that_stands_in_the_thread_needs_no_read() {
    let said = |sender: &str, body: &str, links: Value| {
        json!({"id":"m-1","sender":sender,"at":"20261223T160000Z","body":body,
            "links":links})
    };
    let j = job(json!({
        "issue":"demo#1",
        "messages":[
            said("owner", "And (demo#2), https://other.invalid/page?", json!([])),
            said("deputy", "Or demo#90.", json!([{"to":"demo#3"}])),
        ],
        "changes":[{"kind":"land","repo":"demo","pr":4,"what":"Landed demo#8."}],
        "decisions":[
            {"by":"owner","line":"First demo#9.","issue":"demo#5",
                "replaces":{"thread":"q-0badc0de","id":"dec-1"}},
            {"by":"deputy","line":"Then demo#92."},
        ],
        "proposals":[{"act":"decision","issue":"demo#91"}],
    }));
    for to in [
        "demo#1",
        "demo#2",
        "https://other.invalid/page",
        "demo#3",
        "demo#4",
        "demo#5",
        "demo#8",
        "demo#9",
        "q-0badc0de",
    ] {
        assert!(may(&j, to), "{to}");
    }
    // The deputy's own words were not checked.
    for to in ["demo#90", "demo#91", "demo#92"] {
        assert!(!may(&j, to), "{to}");
    }
    // Nor are they once the whole thread is read.
    let messages = [said("deputy", COMMIT, json!([]))];
    let whole = json!({"id":"c-39470001","messages":messages});
    read(
        &j,
        "doc.owner.thread.c-39470001",
        json!({"value":whole,"revision":8}),
    );
    assert!(!may(&j, COMMIT));

    // Older messages of this thread stand in it too. Those of another one do not.
    let place = |thread: &str, issue: &str| {
        let messages = [said("owner", issue, json!([]))];
        json!({"thread":thread,"messages":messages,"older":0,"newer":0})
    };
    sent(&j, THREADS, json!({}), place("c-39470001", "demo#6"));
    sent(&j, THREADS, json!({}), place("c-39470002", "demo#7"));
    assert!(may(&j, "demo#6") && may(&j, "c-39470002"));
    assert!(!may(&j, "demo#7"));
}

#[tokio::test]
async fn a_page_of_the_forge_that_stands_in_the_thread_may_be_linked() {
    let dir = tempfile::tempdir().unwrap();
    limits(dir.path());
    let stop = Stop::new(&Env::from([
        (
            "HGL_AI_HOST_FILE".into(),
            dir.path().join("host.toml").into(),
        ),
        ("XDG_STATE_HOME".into(), dir.path().into()),
    ]));
    let wiki = "https://forge.invalid/team/demo/wiki/Home";
    let j = job(json!({"messages":[{"id":"m-1","sender":"owner","body":format!("See {wiki}.")}]}));
    let link = |to: &str| json!({"links":[{"to":to}]});
    assert_eq!(check(&j, &stop, None, &link(wiki)).await, Ok(()));
    // The thread is no way past the check of what can be checked.
    for bad in [
        "https://forge.invalid/team/demo/src/branch/main/docs/../missing.md",
        "https://FORGE.invalid/team/demo/src/branch/main/docs//missing.md",
        "https://forge.invalid/team/x/../demo/src/branch/main/missing.md",
        "https://forge.invalid/team/demo/wiki/%2e%2e/src/branch/main/missing.md",
        "https://forge.invalid/team/demo/issues/12/anything",
        "https://forge.invalid/team/demo/%73rc/branch/main/missing.md",
        "https://forge.invalid/team/demo/%69ssues/12/anything",
        "https://forge.invalid/team/demo/wiki/a%5Cb",
        "https://other.invalid/a/../b",
    ] {
        let j =
            job(json!({"messages":[{"id":"m-1","sender":"owner","body":format!("See {bad}")}]}));
        assert!(check(&j, &stop, None, &link(bad)).await.is_err(), "{bad}");
    }
    let other = "https://forge.invalid/team/demo/wiki/Other";
    let why = check(&j, &stop, None, &link(other)).await.unwrap_err();
    assert!(why.contains("does not stand in the thread"), "{why}");
}

#[tokio::test]
async fn a_refusal_that_does_not_fit_says_how_much_is_missing() {
    let j = job(json!({}));
    let long = format!("https://other.invalid/{}", "x".repeat(5000));
    let mut links = vec![json!({"to":long}), json!({"to":"#12"})];
    let stop = Stop::new(&Env::new());
    let why = check(&j, &stop, None, &json!({"links":links}))
        .await
        .unwrap_err();
    assert!(why.len() < 1024 && why.contains("--link #12"), "{why}");
    // As the endpoint shows it, which doubles each backslash.
    let slashes: Vec<_> = (0..12)
        .map(|_| json!({"to":format!("#{}", "\\".repeat(59))}))
        .collect();
    let why = check(&j, &stop, None, &json!({"links":slashes}))
        .await
        .unwrap_err();
    let shown = single_line(&why, 1024);
    let listed = shown.matches("--link").count();
    let rest = format!(" {} more links are refused.", 12 - listed);
    assert!(listed > 0 && shown.ends_with(&rest), "{shown}");
    links.extend((0..50).map(|n| json!({"to":format!("demo#{}", n + 100)})));
    let why = check(&j, &stop, None, &json!({"links":links}))
        .await
        .unwrap_err();
    assert!(why.len() < 1024, "{why}");
    assert!(why.contains("send the message again"), "{why}");
    assert!(why.ends_with("more links are refused."), "{why}");
}

#[test]
fn the_forge_s_own_path_is_compared_as_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let set = "[roles]\nclone_url = \"https://forge.invalid:3000/team%20one/{repo}.git\"\n";
    std::fs::write(&file, set).unwrap();
    let limits = Limits::read(&Env::from([
        ("HGL_AI_HOST_FILE".into(), file.into()),
        ("XDG_STATE_HOME".into(), dir.path().into()),
    ]));
    for start in ["team%20one", "team one", "%74eam%20one"] {
        let link = format!("https://forge.invalid:03000/{start}/demo/src/branch/main/a.md");
        let file = Target::Repository {
            repo: "demo".into(),
            commit: None,
            file: Some("a.md".into()),
        };
        assert_eq!(target(&limits, &link), Ok(file), "{link}");
    }
}

#[test]
fn a_forge_on_the_other_scheme_s_port_is_not_the_one_without_a_port() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let set = "[roles]\nclone_url = \"https://forge.invalid:80/{repo}.git\"\n";
    std::fs::write(&file, set).unwrap();
    let limits = Limits::read(&Env::from([
        ("HGL_AI_HOST_FILE".into(), file.into()),
        ("XDG_STATE_HOME".into(), dir.path().into()),
    ]));
    let bare = "https://forge.invalid/demo/src/branch/main/a.md";
    assert_eq!(target(&limits, bare), Ok(Target::Record(bare.into())));
    let own = target(
        &limits,
        "https://forge.invalid:80/demo/src/branch/main/a.md",
    );
    assert!(matches!(own, Ok(Target::Repository { .. })), "{own:?}");
}
