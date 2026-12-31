//! What a release does once its workflows ended well (hgl-ai#4356): the files, the tap, the tag on
//! the forge and the event, on the kit's hub in memory with a scripted forge and GitHub. Time is
//! the scripted clock's. How the client reads each is in `github.rs`; the package index is in
//! `publish.rs`, with the way there. The cases are those of v2's `test-release-run.sh`.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Duration;
use hgl_ai_kit::{Hub, adaptor::stamp::sha256_hex, hub::new_id};
use hgl_ai_release::{
    formula,
    prepare::Act,
    published::{self, Aim},
    run,
    sources::Publisher as _,
    tap::{Changed, Checked, Pull},
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::{Bench, Out, step};

const COMPILER: &str = "hgl-compiler";
const OWN: &str = "hgl-ai";
const TAP: &str = "homebrew-hgraph";
const V: &str = "2026.12.11";
const TEMPLATE: &str = "class HglAi < Formula\n  \
    url \"https://pages.example/{{repo}}/releases/download/{{version}}/hgl-ai-{{version}}-aarch64-apple-darwin.tar.gz\"\n  \
    sha256 \"{{sha256:aarch64-apple-darwin}}\"\n  license \"MIT\"\n\nend\n";

/// A release whose tag is on GitHub, whose workflows passed and whose files are all there, with
/// the open pull request 7 of the tap at `head`, which is right and has passed its check.
struct Case {
    bench: Bench,
    repo: &'static str,
    cut: String,
    head: String,
}

/// The files of the release page. The text of an archive is its name.
fn files(bench: &Bench, repo: &str) -> BTreeMap<String, (String, bool)> {
    let r = bench.list.release(repo).unwrap();
    let Aim::Files(archives) = published::aim(r, "assets", V).unwrap() else {
        panic!("no files")
    };
    let mut files = BTreeMap::new();
    for archive in archives {
        let name = &archive.name;
        let side = format!("{}  {name}\n", sha256_hex(name.as_bytes()));
        files.insert(archive.sidecar(), (side, false));
        for extension in &archive.companions {
            files.insert(format!("{name}.{extension}"), ("bundle".into(), false));
        }
        files.insert(name.clone(), (name.clone(), false));
    }
    if repo == COMPILER {
        files.insert(bottle(), (bottle(), false));
    }
    files
}

fn bottle() -> String {
    format!("hgl-{V}.arm64_tahoe.bottle.tar.gz")
}

fn sum(name: &str) -> String {
    sha256_hex(name.as_bytes())
}

/// The formula of the compiler with this name.
fn compilers(name: &str) -> String {
    let base = format!("https://pages.example/some/{COMPILER}/releases/download/{V}");
    let mut text = "class Hgl < Formula\n".to_owned();
    if name == "hgl" {
        let sum = sum(&bottle());
        text += &format!(
            "  bottle do\n    root_url \"{base}\"\n    sha256 arm64_tahoe: \"{sum}\"\n  end\n"
        );
    }
    for on in ["macos-arm64", "linux-x86_64"] {
        let file = format!("{name}-{V}-{on}.tar.gz");
        text += &format!("  url \"{base}/{file}\"\n  sha256 \"{}\"\n", sum(&file));
    }
    text + "end\n"
}

fn path(name: &str) -> String {
    format!("Formula/{name}.rb")
}

/// Where the text of a formula is at a commit.
fn at(commit: &str, name: &str) -> (String, String) {
    (commit.to_owned(), path(name))
}

fn check(id: u64, head: &str, ends: Option<&str>) -> Checked {
    Checked {
        id,
        name: "linux-formula".into(),
        head: head.into(),
        app: "github-actions".into(),
        is_over: ends.is_some(),
        conclusion: ends.map(str::to_owned),
    }
}

impl Case {
    async fn new() -> Self {
        Self::of(COMPILER, Some("none")).await
    }

    /// `approval`: what let the run out. `None`: its tag was found, and nobody did.
    async fn of(repo: &'static str, approval: Option<&str>) -> Self {
        let bench = Bench::new();
        let template = [("packaging/hgl-ai.rb.tmpl", TEMPLATE)];
        let cut = bench.world.land(repo, "New (#3)", &template);
        bench.world.publish(repo, V, &cut, bench.now());
        let files = files(&bench, repo);
        bench.world.out(repo, |out| out.files = files);
        let old = bench.world.land(TAP, "Old", &[]);
        bench.world.first(TAP, &old);
        let mut doc = json!({
            "repo": repo, "id": "ask-1", "state": "publishing", "version": V, "commit": cut,
            "started_at": "20261224T050000Z",
            "proofs": [{
                "platform": "linux-x86_64", "state": "passed", "build": "20261224-050112-7f3a20",
                "run": "20261224-052532-91c020",
            }],
            "steps": [
                { "name": "tag", "state": "done", "at": "20261224T060000Z" },
                { "name": "workflow", "state": "done", "at": "20261224T060000Z" },
            ],
        });
        match approval {
            Some(approval) => doc["approval"] = json!(approval),
            None => doc["steps"][0]["found"] = json!(true),
        }
        let key = run::key(repo).unwrap();
        bench.unit().doc_create(&key, doc).await.unwrap();
        let head = "a".repeat(40);
        let case = Self {
            bench,
            repo,
            cut,
            head: head.clone(),
        };
        case.pull(&head);
        case.tap(|out| out.checks = vec![check(1, &head, Some("success"))]);
        case
    }

    fn tap<T>(&self, with: impl FnOnce(&mut Out) -> T) -> T {
        self.bench.world.out(TAP, with)
    }

    fn page<T>(&self, with: impl FnOnce(&mut Out) -> T) -> T {
        self.bench.world.out(self.repo, with)
    }

    /// The right formulae of this release.
    fn formulae(&self) -> Vec<(String, String)> {
        if self.repo == COMPILER {
            return ["hgl", "hgl-debug"]
                .map(|name| (path(name), compilers(name)))
                .into();
        }
        let target = "aarch64-apple-darwin".to_owned();
        let file = format!("hgl-ai-{V}-{target}.tar.gz");
        let sums = [(target, sum(&file))].into();
        let text = formula::render(TEMPLATE, "some/hgl-ai", V, &sums).unwrap();
        vec![(path("hgl-ai"), text)]
    }

    /// The pull request is open at `head`, with the right formulae.
    fn pull(&self, head: &str) {
        let formulae = self.formulae();
        self.tap(|out| {
            out.pulls = vec![Pull {
                number: 7,
                head: head.into(),
                url: "https://pages.example/pulls/7".into(),
                merged: None,
            }];
            let changed = |(file, _): &(String, String)| Changed {
                file: file.clone(),
                status: "modified".into(),
            };
            out.changed = formulae.iter().map(changed).collect();
            for (file, text) in formulae {
                out.texts.insert((head.into(), file), text);
            }
        });
    }

    /// Each look is by a unit that has just started.
    async fn look(&self) -> Value {
        self.bench.publisher().advance_all().await;
        self.bench.run(self.repo).await
    }

    async fn after(&self, minutes: i64) -> Value {
        self.bench.clock.advance(Duration::minutes(minutes));
        self.look().await
    }

    async fn again(&self) -> Value {
        self.bench.act(&new_id(), self.repo, Act::Again).await;
        self.look().await
    }

    /// What was changed on GitHub.
    fn merges(&self) -> Vec<String> {
        assert!(self.page(|out| out.calls.is_empty()));
        self.tap(|out| out.calls.clone())
    }

    fn merge(&self) -> String {
        format!("merge 7 {}", self.head)
    }

    /// What comes to the forge, in its order: the tap, and the tag last.
    fn to_forge(&self) -> [String; 2] {
        [TAP.into(), format!("{} {V} {}", self.repo, self.cut)]
    }

    /// Each event that says that a release is out: its id and its body.
    fn events(&self) -> BTreeMap<String, Value> {
        let stored = self.bench.bus.stored().into_iter();
        let stored = stored.filter(|m| m.subject == "evt.release.published");
        let events = stored.map(|m| {
            let m = m.decode().unwrap();
            assert_eq!(m.env.about.unwrap().repo.as_deref(), Some(self.repo));
            (m.env.id, m.body)
        });
        events.collect()
    }

    /// The run has stopped at this step for this reason, and nothing went further.
    fn stopped(&self, run: &Value, at: &str, why: &str) {
        let stop = &run["stop"];
        let reason = stop["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{why}: {reason}");
        assert_eq!(stop["step"], at, "{reason}");
        let again = format!("hgl-ai release again {}", self.repo);
        assert_eq!(stop["command"], again, "{reason}");
        assert!(self.events().is_empty(), "{why}");
    }

    fn nothing_was_done(&self) {
        assert!(self.merges().is_empty());
        assert!(self.bench.world.synced().is_empty());
    }
}

// --- To the end --------------------------------------------------------------------------

#[tokio::test]
async fn a_release_is_checked_merged_tagged_and_told_in_that_order() {
    for repo in [COMPILER, OWN] {
        let case = Case::of(repo, Some("none")).await;
        let run = case.look().await;
        assert_eq!(run["state"], "published", "{run}");
        assert!(run["ended_at"].is_string() && run.get("stop").is_none());
        let steps = run["steps"].as_array().unwrap();
        let names: Vec<_> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        let taps = match repo {
            COMPILER => vec!["check-tap-hgl", "check-tap-hgl-debug"],
            _ => vec!["check-tap-hgl-ai"],
        };
        let first = ["tag", "workflow", "check-assets", "tap"];
        let all = [&first[..], &taps, &["forge-tag", "event"]].concat();
        assert_eq!(names, all);
        assert!(steps.iter().all(|s| s["state"] == "done"));
        assert_eq!(step(&run, "tap")["url"], "https://pages.example/pulls/7");
        assert_eq!(case.merges(), [case.merge()]);
        assert_eq!(case.bench.world.synced(), case.to_forge());

        let events = case.events();
        assert_eq!(events.len(), 1);
        let body = events.values().next().unwrap();
        for (key, value) in [
            ("release_commit", json!(case.cut)),
            ("fork_commit", json!(case.cut)),
            ("history", json!("full")),
            ("tag", json!(V)),
            ("version", json!(V)),
            ("approval", json!("none")),
            (
                "builds",
                json!({ "linux-x86_64": "20261224-050112-7f3a20" }),
            ),
            ("runs", json!({ "linux-x86_64": "20261224-052532-91c020" })),
        ] {
            assert_eq!(body[key], value, "{key}");
        }
        let page = format!("https://pages.example/some/{repo}/releases/tag/{V}");
        assert_eq!(
            body["links"],
            json!([{ "name": "Release page", "url": page }])
        );
        for key in ["answer", "set_aside", "override", "missing"] {
            assert!(body.get(key).is_none(), "{key}");
        }

        // It is over: nothing is done again.
        case.after(60).await;
        assert_eq!(case.events().len(), 1);
        assert_eq!(case.merges().len(), 1);
    }
}

/// The hub goes away at any write of the unit: each change is made once, and each event has one id.
#[tokio::test]
async fn a_run_that_was_stopped_after_any_step_goes_on_and_does_nothing_twice() {
    for what in ["run", "waits"] {
        for after in 0..12 {
            let case = Case::new().await;
            let success = case.tap(|out| std::mem::take(&mut out.checks));
            let key = run::key(COMPILER).unwrap();
            let key = key.replace("release.run", &format!("release.{what}"));
            case.bench.bus.cut(&key, after);
            case.look().await;
            case.after(1).await;
            case.tap(|out| out.checks = success);
            for _ in 0..5 {
                case.after(1).await;
            }
            let run = case.bench.run(COMPILER).await;
            assert_eq!(run["state"], "published", "{key} {after}: {run}");
            assert_eq!(case.merges(), [case.merge()], "{key} {after}");
            assert_eq!(case.bench.world.synced(), case.to_forge(), "{key} {after}");
            assert_eq!(case.events().len(), 1, "{key} {after}");
        }
    }
}

/// The answer to the merge, and that to the tag on the forge, is lost.
#[tokio::test]
async fn a_change_whose_answer_is_lost_is_not_made_twice() {
    for of in [TAP, COMPILER] {
        let case = Case::new().await;
        case.bench.world.out(of, |out| out.loses = true);
        case.look().await;
        let run = case.after(1).await;
        assert_eq!(run["state"], "published", "{of}: {run}");
        assert_eq!(case.merges(), [case.merge()], "{of}");
        assert_eq!(case.bench.world.synced(), case.to_forge(), "{of}");
    }
}

/// A repository without a workflow: the tag is all that is published.
#[tokio::test]
async fn a_release_without_files_has_its_tag_and_its_event() {
    let bench = Bench::new();
    let cut = bench.world.land("hgl_std", "New (#3)", &[]);
    bench.world.publish("hgl_std", V, &cut, bench.now());
    let doc = json!({
        "repo": "hgl_std", "id": "ask-1", "state": "publishing", "version": V, "commit": cut,
        "started_at": "20261224T050000Z", "approval": "none",
        "steps": [{ "name": "tag", "state": "done", "at": "20261224T060000Z" }],
    });
    let key = run::key("hgl_std").unwrap();
    bench.unit().doc_create(&key, doc).await.unwrap();
    bench.publisher().advance_all().await;
    assert_eq!(bench.run("hgl_std").await["state"], "published");
    assert_eq!(bench.world.synced(), [format!("hgl_std {V} {cut}")]);
}

// --- The files ---------------------------------------------------------------------------

#[tokio::test]
async fn one_wrong_checksum_stops_the_release_until_it_is_mended() {
    let archive = format!("hgl-debug-{V}-linux-x86_64.tar.gz");
    let side = format!("{archive}.sha256");
    for (name, change) in [
        // The checksum file is of something else.
        (&side, (format!("{}  {archive}\n", sum("x")), false)),
        (&side, (format!("{}  other\n", sum(&archive)), false)),
        // The bytes are not those of the checksum file, or not those that GitHub took.
        (&archive, ("changed".to_owned(), false)),
        (&archive, (archive.clone(), true)),
    ] {
        let case = Case::new().await;
        let good = case.page(|out| out.files.insert(name.clone(), change).unwrap());
        let run = case.look().await;
        case.stopped(&run, "check-assets", &archive);
        case.nothing_was_done();
        case.page(|out| out.files.insert(name.clone(), good));
        assert_eq!(case.again().await["state"], "published");
    }
}

#[tokio::test]
async fn a_file_that_is_not_there_is_waited_for_and_another_one_is_not() {
    let name = format!("hgl-{V}-macos-arm64.tar.gz.sha256");
    let case = Case::new().await;
    case.page(|out| out.files.remove(&name));
    let run = case.look().await;
    assert!(run.get("stop").is_none());
    assert_eq!(step(&run, "check-assets")["tries"], 1);
    let run = case.after(60).await;
    case.stopped(&run, "check-assets", &name);
    case.nothing_was_done();

    let case = Case::new().await;
    let extra = ("x".to_owned(), false);
    case.page(|out| out.files.insert("extra.tar.gz".into(), extra));
    let run = case.look().await;
    case.stopped(&run, "check-assets", "does not name: extra.tar.gz");
    case.nothing_was_done();
}

// --- The tap -----------------------------------------------------------------------------

/// None of these is merged. Once it is put right on GitHub, `again` goes on.
#[tokio::test]
async fn a_pull_request_that_is_wrong_is_never_merged() {
    type Change = fn(&mut Out, &str);
    let cases: [(&str, Change); 7] = [
        ("changes more than the formulae", |out, _| {
            out.changed.push(Changed {
                file: "Formula/other.rb".into(),
                status: "modified".into(),
            });
        }),
        ("changes more than the formulae", |out, _| {
            out.changed[0].status = "removed".into();
        }),
        ("Formula/hgl-debug.rb has the checksum", |out, head| {
            let text = out.texts.get_mut(&at(head, "hgl-debug")).unwrap();
            let archive = format!("hgl-debug-{V}-linux-x86_64.tar.gz");
            *text = text.replace(&sum(&archive), &sum("x"));
        }),
        ("not that of a published file", |out, head| {
            let text = out.texts.get_mut(&at(head, "hgl")).unwrap();
            *text = text.replace(&sum(&bottle()), &sum("x"));
        }),
        ("a line that cannot be checked", |out, head| {
            let text = out.texts.get_mut(&at(head, "hgl")).unwrap();
            *text += "mirror \"https://other.example/x\"\n";
        }),
        ("2 pull requests", |out, _| {
            let mut second = out.pulls[0].clone();
            second.number = 8;
            out.pulls.push(second);
        }),
        ("ended with failure", |out, head| {
            out.checks.push(check(2, head, Some("failure")));
        }),
    ];
    for (why, change) in cases {
        let case = Case::new().await;
        case.tap(|out| change(out, &case.head));
        let run = case.look().await;
        case.stopped(&run, "tap", why);
        case.nothing_was_done();
        case.pull(&case.head);
        let head = case.head.clone();
        case.tap(|out| out.checks = vec![check(3, &head, Some("success"))]);
        assert_eq!(case.again().await["state"], "published", "{why}");
    }
}

/// Where the list has a template, not one line of the formula may be another.
#[tokio::test]
async fn a_formula_that_its_template_does_not_give_is_not_merged() {
    let case = Case::of(OWN, Some("none")).await;
    let key = (case.head.clone(), path("hgl-ai"));
    case.tap(|out| *out.texts.get_mut(&key).unwrap() += "system \"true\"\n");
    let run = case.look().await;
    case.stopped(&run, "tap", "is not what packaging/hgl-ai.rb.tmpl gives");
    case.nothing_was_done();
}

#[tokio::test]
async fn the_checks_of_the_head_are_waited_for_up_to_their_limit() {
    // GitHub shows none.
    let case = Case::new().await;
    case.tap(|out| out.checks.clear());
    let run = case.look().await;
    let tap = step(&run, "tap");
    assert_eq!(tap["state"], "open");
    assert_eq!(tap["url"], "https://pages.example/pulls/7");
    assert!(tap["until"].is_string() && tap.get("tries").is_none());
    assert!(case.after(9).await.get("stop").is_none());
    let run = case.after(1).await;
    case.stopped(&run, "tap", "shows no check linux-formula");
    case.nothing_was_done();
    // `again` waits for as long once more.
    assert!(case.again().await.get("stop").is_none());
    assert!(case.after(9).await.get("stop").is_none());

    // One that goes on has the time of a workflow. It passed before, and was started again.
    let case = Case::new().await;
    let head = case.head.clone();
    case.tap(|out| out.checks.push(check(2, &head, None)));
    case.look().await;
    assert!(case.after(179).await.get("stop").is_none());
    case.nothing_was_done();
    let run = case.after(1).await;
    case.stopped(&run, "tap", "linux-formula is not over after 10800s");
    case.tap(|out| out.checks[1] = check(2, &head, Some("success")));
    assert_eq!(case.again().await["state"], "published");
}

/// The branch moves while its checks run. The new head is looked at from the start.
#[tokio::test]
async fn a_head_that_moves_is_checked_anew() {
    for is_right in [false, true] {
        let mut case = Case::new().await;
        let old = case.tap(|out| std::mem::take(&mut out.checks));
        case.look().await;
        let next = "b".repeat(40);
        case.pull(&next);
        case.tap(|out| out.checks = old);
        if !is_right {
            let key = (next.clone(), path("hgl"));
            case.tap(|out| *out.texts.get_mut(&key).unwrap() += "url\n");
        }
        // The pass is of the old head.
        let run = case.after(9).await;
        case.nothing_was_done();
        if !is_right {
            case.stopped(&run, "tap", "cannot be checked");
            continue;
        }
        // It has its own time.
        assert!(case.after(9).await.get("stop").is_none());
        case.tap(|out| out.checks.push(check(2, &next, Some("success"))));
        assert_eq!(case.after(1).await["state"], "published");
        case.head = next;
        assert_eq!(case.merges(), [case.merge()]);
    }
}

/// The formulae came to the tap's `main` without a pull request from the branch.
#[tokio::test]
async fn formulae_that_are_on_main_already_need_no_pull_request() {
    let case = Case::new().await;
    case.tap(|out| out.pulls.clear());
    let run = case.look().await;
    case.stopped(&run, "tap", "has no pull request from");
    case.nothing_was_done();

    let case = Case::new().await;
    let formulae = case.formulae();
    case.tap(|out| {
        out.pulls.clear();
        for (file, text) in formulae {
            out.texts.insert(("main".into(), file), text);
        }
    });
    let run = case.look().await;
    assert_eq!(run["state"], "published");
    assert_eq!(step(&run, "tap")["found"], true);
    assert!(case.merges().is_empty());
}

/// The forge's tap holds a commit that GitHub's lacks, so it cannot follow.
#[tokio::test]
async fn a_tap_that_cannot_follow_stops_before_the_tag() {
    let case = Case::new().await;
    case.bench.world.own(TAP, Some(&"c".repeat(40)));
    let run = case.look().await;
    case.stopped(&run, "tap", &"c".repeat(40));
    assert!(case.bench.world.synced().is_empty());
    case.bench.world.own(TAP, None);
    assert_eq!(case.again().await["state"], "published");
    assert_eq!(case.merges(), [case.merge()]);
    assert_eq!(case.bench.world.synced(), case.to_forge());
}

/// A tag with no yes and no `approval`, and an open pull request: the owner's own command merges
/// it. The unit still brings the tap and the tag to the forge.
#[tokio::test]
async fn a_run_that_nobody_let_out_does_not_merge() {
    let case = Case::of(COMPILER, None).await;
    let run = case.look().await;
    case.stopped(&run, "tap", "hgl-ai#4340");
    case.nothing_was_done();
    case.bench.world.merge(TAP, 7, &case.head).await.unwrap();
    let run = case.again().await;
    assert_eq!(run["state"], "published", "{run}");
    assert_eq!(case.merges(), [case.merge()], "the one by hand");
    assert_eq!(case.bench.world.synced(), case.to_forge());
    let events = case.events();
    let body = events.values().next().unwrap();
    assert!(body.get("approval").is_none() && body.get("answer").is_none());
}

// --- The tag on the forge ----------------------------------------------------------------

/// GitHub's tag goes away: at the start of the last step, and right before the push.
#[tokio::test]
async fn the_forge_gets_no_tag_that_github_does_not_have() {
    for looks in [4, 5] {
        let case = Case::new().await;
        case.page(|out| out.tag_goes = Some(looks));
        let run = case.look().await;
        assert_eq!(step(&run, "forge-tag")["state"], "open", "{looks}");
        assert_eq!(step(&run, "forge-tag")["tries"], 1, "{looks}");
        assert_eq!(case.bench.world.synced(), [TAP], "{looks}");
        assert!(case.events().is_empty(), "{looks}");
        case.page(|out| out.tag_goes = None);
        assert_eq!(case.after(1).await["state"], "published", "{looks}");
        assert_eq!(case.merges(), [case.merge()], "{looks}");
    }
}

#[tokio::test]
async fn a_tag_that_the_forge_has_is_accepted_at_the_cut_alone() {
    let case = Case::new().await;
    case.bench.world.forge_tag_at(COMPILER, V, &case.cut);
    let run = case.look().await;
    assert_eq!(run["state"], "published");
    assert_eq!(step(&run, "forge-tag")["found"], true);
    assert_eq!(case.bench.world.synced(), [TAP]);

    // On another commit it stops the run before the merge, which could not be taken back.
    let case = Case::new().await;
    let other = case.bench.world.land(COMPILER, "Later (#4)", &[]);
    case.bench.world.forge_tag_at(COMPILER, V, &other);
    let run = case.look().await;
    case.stopped(&run, "tap", &other);
    case.nothing_was_done();
}

// --- The plugin --------------------------------------------------------------------------

/// The list does not have the plugin's number at the Marketplace, so whether that has the version
/// cannot be said. A run that comes to its tag stops before it.
#[tokio::test]
async fn a_release_that_could_not_be_checked_says_what_the_list_lacks() {
    let bench = Bench::new();
    let names: BTreeSet<_> = bench
        .list
        .releases
        .iter()
        .filter(|r| bench.world.can_check(r).is_err())
        .map(|r| r.repo.clone())
        .collect();
    assert_eq!(names, BTreeSet::from(["hgl_jetbrains_plugin".to_owned()]));
}
