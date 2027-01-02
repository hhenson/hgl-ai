//! What a release does once its workflows ended well (hgl-ai#4356): the files, the tap, the tag on
//! the forge and the event, on the kit's hub in memory with a scripted forge and GitHub. Time is
//! the scripted clock's. How the client reads each is in `github.rs`; the package index is in
//! `publish.rs`, with the way there. The cases are those of v2's `test-release-run.sh`.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use chrono::Duration;
use futures::FutureExt as _;
use hgl_ai_kit::{
    Hub,
    adaptor::stamp::sha256_hex,
    command::WithValue,
    hub::{Revision, new_id},
    way::{Check, Level},
};
use hgl_ai_release::{
    List, formula,
    list::SHA256,
    prepare::{Act, Asked, Started, Word},
    published::{self, Aim},
    reviews::Renew,
    run,
    sources::{Forge as _, Publisher as _},
    status,
    tap::{Changed, Checked, Pull},
};
use serde_json::{Value, json};

#[path = "support/formula.rs"]
mod rendered;
use rendered::{TARGETS, template};
#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::{Bench, Out, step};

const COMPILER: &str = "hgl-compiler";
const OWN: &str = "hgl-ai";
const TAP: &str = "homebrew-hgraph";
const V: &str = "2026.12.11";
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
        for extension in &archive.beside {
            let text = match extension == SHA256 {
                true => side.clone(),
                false => "bundle".to_owned(),
            };
            files.insert(format!("{name}.{extension}"), (text, false));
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
        let template = template();
        let template = [("packaging/hgl-ai.rb.tmpl", template.as_str())];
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
        let sums = TARGETS.map(|on| (on.to_owned(), sum(&format!("hgl-ai-{V}-{on}.tar.gz"))));
        let text = formula::render(&template(), "some/hgl-ai", V, &sums.into()).unwrap();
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

    /// How many times `evt.release.published` was published to the hub, including retries under
    /// the same event id.
    fn publish_attempts(&self) -> usize {
        self.bench
            .bus
            .sent_calls()
            .into_iter()
            .filter(|(subject, _)| subject == "evt.release.published")
            .count()
    }

    /// Advance through `evt.release.published`, fail the final run write so the run stays
    /// `publishing` with the event stored on the hub.
    async fn stop_after_published_event() -> Self {
        let case = Self::new().await;
        let run_key = run::key(COMPILER).unwrap();
        let event = case.bench.bus.gate("publish:evt.release.published");
        let cut_final_write = async {
            event.reached().await;
            case.bench.bus.cut(&run_key, 0);
            event.open();
        };
        tokio::join!(case.look(), cut_final_write);
        assert_eq!(case.events().len(), 1);
        assert_eq!(case.publish_attempts(), 1);
        assert_eq!(case.bench.run(COMPILER).await["state"], "publishing");
        case
    }

    /// While the forge is unreachable, `abandon` fails transiently without abandoning or
    /// recording a permanent refusal; once reachable, the same request id sees the tag at the cut
    /// and is refused permanently while keeping the run `publishing`.
    async fn abandon_outage_then_refused(&self, id: &str) {
        self.bench.world.down(Some("no route"));
        let err = self
            .bench
            .preparer()
            .act(&abandon_compiler(id))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("the forge cannot be read"),
            "{err:#}"
        );
        assert_eq!(self.bench.run(COMPILER).await["state"], "publishing");

        self.bench.world.down(None);
        let Started::No(why) = self
            .bench
            .preparer()
            .act(&abandon_compiler(id))
            .await
            .unwrap()
        else {
            panic!("abandon succeeded while forge holds tag at cut")
        };
        assert!(why.contains("already published"), "{why}");
        assert_eq!(self.bench.run(COMPILER).await["state"], "publishing");
    }

    /// Overwrite `COMPILER`'s run document with `doc`.
    async fn replace_run(&self, doc: Value) {
        let run_key = run::key(COMPILER).unwrap();
        let old = self.bench.unit().doc_get(&run_key).await.unwrap().unwrap();
        self.bench
            .unit()
            .doc_update(&run_key, doc, old.revision)
            .await
            .unwrap();
    }

    /// Remove `COMPILER` from `serves`, collect its `run-{COMPILER}` health check, restore
    /// `serves`, and return `(all_checks, run_check, prepare_refusal)`.
    async fn unserved_health_and_prepare(&self, prepare_id: &str) -> (Vec<Check>, Check, String) {
        std::fs::write(self.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
        let unit = self.bench.preparer();
        unit.advance_all().await;
        let checks = unit.checks();
        let check = checks
            .iter()
            .find(|c| c.name == format!("run-{COMPILER}"))
            .unwrap()
            .clone();
        std::fs::write(
            self.bench.file(),
            format!("[release.prepare]\nserves = [{COMPILER:?}]\n"),
        )
        .unwrap();
        let Started::No(why) = unit.start(COMPILER, prepare_id, None).await.unwrap() else {
            panic!("prepare succeeded on open run")
        };
        (checks, check, why)
    }

    /// Run `status::status` with `checks` on an unreadable `COMPILER` run and return its `run` stop.
    async fn unread_run_stop(&self, checks: Vec<Check>) -> Value {
        let operator = self.bench.bus.connect("operator");
        let shown = status::status(&operator, &self.bench.list, &Ok(checks))
            .await
            .unwrap_err();
        let shown = shown.downcast_ref::<WithValue>().unwrap();
        let rows = shown.value["releases"].as_array().unwrap();
        let row = rows.iter().find(|r| r["repo"] == COMPILER).unwrap();
        row["stops"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step"] == "run")
            .unwrap()
            .clone()
    }

    /// Assert that removing `COMPILER` from `serves` yields a `run-{COMPILER}` health check with
    /// no `abandon` fix, and that `prepare` also refuses without promising `abandon`.
    async fn assert_published_advice(
        &self,
        health_substr: &str,
        prepare_id: &str,
        prepare_substr: &str,
    ) -> Vec<Check> {
        let (checks, check, why) = self.unserved_health_and_prepare(prepare_id).await;
        assert_eq!(check.fix, None, "{check:?}");
        assert!(check.detail.contains(health_substr), "{}", check.detail);
        assert!(!why.contains("release abandon"), "{why}");
        assert!(why.contains(prepare_substr), "{why}");
        checks
    }

    /// Replace `COMPILER`'s run document with an unreadable `doc` and verify that `health`,
    /// `prepare`, and `status` all omit `abandon` and direct the operator to repair the document.
    async fn assert_unread_published_advice(&self, doc: Value, prepare_id: &str, use_checks: bool) {
        self.replace_run(doc).await;
        let checks = self
            .assert_published_advice("repair the document", prepare_id, "repair the document")
            .await;
        let passed = if use_checks { checks } else { Vec::new() };
        let run_stop = self.unread_run_stop(passed).await;
        assert!(run_stop.get("command").is_none(), "{run_stop}");
        assert!(
            run_stop["reason"]
                .as_str()
                .unwrap()
                .contains("repair the document"),
            "{run_stop}"
        );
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

/// From the tag on the forge on the release is out, so a command that would end the run waits for
/// the look, which writes that down.
#[tokio::test]
async fn a_release_that_is_out_is_not_abandoned_in_the_middle_of_a_look() {
    for at in ["tag", "event"] {
        let case = Case::new().await;
        let unit = case.bench.publisher();
        let fetches = case.bench.world.hold_fetches(COMPILER);
        let event = case.bench.bus.gate("publish:evt.release.published");
        let asked = Asked {
            id: "end-1",
            repo: COMPILER,
            run: None,
            version: None,
            reason: None,
            act: Act::Abandon(V),
        };
        let operator = async {
            let mut run_write = None;
            if at == "tag" {
                // The fetch after the push.
                fetches.came().await;
                while !case.bench.world.synced().contains(&case.to_forge()[1]) {
                    fetches.open();
                    fetches.came().await;
                }
            } else {
                // The event is out, and the run does not say so yet.
                fetches.stay_open();
                event.reached().await;
                let written = case
                    .bench
                    .bus
                    .gate(&format!("put:doc.release.run.{COMPILER}"));
                event.open();
                written.reached().await;
                assert_eq!(case.events().len(), 1);
                assert_eq!(case.bench.run(COMPILER).await["state"], "publishing");
                run_write = Some(written);
            }
            let mut ends = Box::pin(unit.act(&asked));
            assert!(ends.as_mut().now_or_never().is_none());
            match run_write {
                Some(written) => written.open(),
                None => {
                    fetches.stay_open();
                    event.open();
                }
            }
            ends.await.unwrap()
        };
        let (_, went) = tokio::join!(unit.advance_all(), operator);
        let Started::No(why) = went else {
            panic!("{at}: it was abandoned")
        };
        assert!(why.contains("the last one is published"), "{at}: {why}");
        assert_eq!(case.bench.run(COMPILER).await["state"], "published");
        assert_eq!(case.events().len(), 1);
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

    // The list wants this bottle, whatever the formula says.
    let case = Case::new().await;
    case.page(|out| out.files.remove(&bottle()));
    let run = case.after(0).await;
    assert_eq!(step(&run, "check-assets")["tries"], 1);
    let run = case.after(60).await;
    case.stopped(&run, "check-assets", &bottle());

    for extra in [
        "extra.tar.gz".to_owned(),
        format!("hgl-debug-{V}.arm64_tahoe.bottle.tar.gz"),
    ] {
        let case = Case::new().await;
        let file = ("x".to_owned(), false);
        case.page(|out| out.files.insert(extra.clone(), file));
        let run = case.look().await;
        case.stopped(&run, "check-assets", &format!("does not name: {extra}"));
        case.nothing_was_done();
    }
}

/// GitHub does not show the release page when the event is made. It waits for its link.
#[tokio::test]
async fn an_event_without_the_release_page_is_not_sent() {
    let case = Case::new().await;
    let files = case.page(|out| std::mem::take(&mut out.files));
    let done = |name: &str| json!({ "name": name, "state": "done", "at": "20261224T060000Z" });
    case.bench
        .change(COMPILER, |run| {
            let steps = run["steps"].as_array_mut().unwrap();
            let names = [
                "check-assets",
                "tap",
                "check-tap-hgl",
                "check-tap-hgl-debug",
                "forge-tag",
            ];
            steps.extend(names.map(done));
        })
        .await;
    let run = case.look().await;
    assert_eq!(step(&run, "event")["tries"], 1);
    assert!(case.events().is_empty());
    case.page(|out| out.files = files);
    assert_eq!(case.after(1).await["state"], "published");
    let events = case.events();
    let body = events.values().next().unwrap();
    assert_eq!(body["links"][0]["name"], "Release page");
}

// --- The tap -----------------------------------------------------------------------------

/// None of these is merged. Once it is put right on GitHub, `again` goes on.
#[tokio::test]
async fn a_pull_request_that_is_wrong_is_never_merged() {
    type Change = fn(&mut Out, &str);
    let cases: [(&str, Change); 9] = [
        ("no archive of this formula", |out, head| {
            // It is of the release, with its right checksum.
            let text = out.texts.get_mut(&at(head, "hgl-debug")).unwrap();
            for on in ["macos-arm64", "linux-x86_64"] {
                let [own, other] =
                    ["hgl-debug", "hgl"].map(|name| format!("{name}-{V}-{on}.tar.gz"));
                *text = text.replace(&own, &other).replace(&sum(&own), &sum(&other));
            }
        }),
        ("0 times where its bottles are", |out, head| {
            let text = out.texts.get_mut(&at(head, "hgl")).unwrap();
            let lines = text.lines().filter(|line| !line.contains("root_url"));
            *text = lines.map(|line| format!("{line}\n")).collect();
        }),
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

/// The file and the text of the bottle of hgl-ai.
fn own_bottle() -> (String, String) {
    let name = format!("{OWN}-{V}.arm64_tahoe.bottle.tar.gz");
    (name.clone(), name)
}

/// The formula of hgl-ai as the workflow of the bottle leaves it.
fn bottled(plain: &str) -> String {
    let base = format!("https://pages.example/some/{OWN}/releases/download/{V}");
    let sum = sum(&own_bottle().1);
    let stanza = format!(
        "  bottle do\n    root_url \"{base}\"\n    sha256 arm64_tahoe: \"{sum}\"\n  end\n\n"
    );
    plain.replace("\"MIT\"\n\n", &format!("\"MIT\"\n\n{stanza}"))
}

/// The bottle of hgl-ai comes while the checks run: its file on the release page, and a second
/// commit of the pull request.
#[tokio::test]
async fn a_bottle_that_comes_later_is_read_and_its_first_commit_is_the_plain_formula() {
    for wrong in ["", "its bytes", "the first commit"] {
        let mut case = Case::of(OWN, Some("none")).await;
        case.tap(|out| out.checks.clear());
        let run = case.look().await;
        assert_eq!(step(&run, "check-assets")["state"], "done");
        let (name, text) = own_bottle();
        case.page(|out| out.files.insert(name.clone(), (text, wrong == "its bytes")));
        let (first, head) = (case.head.clone(), "b".repeat(40));
        let (_, plain) = case.formulae().remove(0);
        case.pull(&head);
        case.tap(|out| {
            let text = out.texts.get_mut(&at(&head, OWN)).unwrap();
            *text = bottled(&plain);
            if wrong == "the first commit" {
                *out.texts.get_mut(&at(&first, OWN)).unwrap() += "# x\n";
            }
            out.first_commit = Some(first.clone());
            out.checks = vec![check(1, &head, Some("success"))];
        });
        let run = case.after(1).await;
        match wrong {
            "" => {
                assert_eq!(run["state"], "published", "{run}");
                case.head = head;
                assert_eq!(case.merges(), [case.merge()]);
            }
            "its bytes" => {
                case.stopped(&run, "tap", &name);
                case.nothing_was_done();
            }
            _ => {
                case.stopped(&run, "tap", "before its bottle");
                case.nothing_was_done();
            }
        }
    }
}

/// Somebody merged it. The merge is right, and the head that was merged is not.
#[tokio::test]
async fn the_head_of_a_merged_pull_request_is_looked_at_too() {
    let case = Case::of(OWN, None).await;
    case.bench.world.merge(TAP, 7, &case.head).await.unwrap();
    let key = at(&case.head, OWN);
    case.tap(|out| *out.texts.get_mut(&key).unwrap() += "# x\n");
    let run = case.look().await;
    case.stopped(&run, "tap", &case.head);
    assert!(case.bench.world.synced().is_empty());
}

/// An archive is replaced after it was read, and the formula follows it. Its old checksum file
/// stays, so it is not what was released.
#[tokio::test]
async fn an_archive_that_is_replaced_after_its_check_is_never_merged_or_tagged() {
    let archive = format!("hgl-debug-{V}-linux-x86_64.tar.gz");
    let replace = |case: &Case, commit: &str| {
        case.page(|out| out.files.insert(archive.clone(), ("another".into(), false)));
        case.tap(|out| {
            let text = out.texts.get_mut(&at(commit, "hgl-debug")).unwrap();
            *text = text.replace(&sum(&archive), &sum("another"));
        });
    };
    let case = Case::new().await;
    let checks = case.tap(|out| std::mem::take(&mut out.checks));
    case.look().await;
    replace(&case, &case.head);
    case.tap(|out| out.checks = checks);
    let run = case.after(1).await;
    case.stopped(&run, "tap", &archive);
    case.nothing_was_done();

    // After the merge, and before the tag of the forge.
    let case = Case::new().await;
    case.page(|out| out.tag_goes = Some(4));
    case.look().await;
    assert_eq!(case.bench.world.synced(), [TAP]);
    case.page(|out| out.tag_goes = None);
    replace(&case, "main");
    let run = case.after(1).await;
    case.stopped(&run, "forge-tag", &archive);
    assert!(case.bench.world.synced().is_empty());
}

/// The archive and its checksum file are both replaced, so they agree. The formula does not.
#[tokio::test]
async fn a_whole_new_archive_after_the_merge_gets_no_tag() {
    let archive = format!("hgl-debug-{V}-linux-x86_64.tar.gz");
    let case = Case::new().await;
    case.page(|out| out.tag_goes = Some(4));
    case.look().await;
    case.bench.world.synced();
    case.page(|out| {
        out.tag_goes = None;
        let side = format!("{}  {archive}\n", sum("another"));
        out.files.insert(format!("{archive}.sha256"), (side, false));
        out.files.insert(archive.clone(), ("another".into(), false));
    });
    let run = case.after(1).await;
    case.stopped(&run, "forge-tag", "Formula/hgl-debug.rb has the checksum");
    assert!(case.bench.world.synced().is_empty());

    // It is mended on GitHub. The forge gets that before the tag.
    let mended = "f".repeat(40);
    let formulae = case.formulae();
    case.tap(|out| {
        for (file, text) in formulae {
            let text = text.replace(&sum(&archive), &sum("another"));
            out.texts.insert((mended.clone(), file), text);
        }
    });
    case.bench.world.first(TAP, &mended);
    assert_eq!(case.again().await["state"], "published");
    assert_eq!(case.bench.world.main(TAP), mended);
    assert_eq!(case.bench.world.synced(), case.to_forge());
}

/// The check is started again on the same head while the release page is read for the last time
/// before the merge.
#[tokio::test]
async fn a_check_that_starts_again_at_the_last_look_is_waited_for() {
    // The page is read by `check-assets`, and twice by the tap's step.
    for looks in [1, 2] {
        let case = Case::new().await;
        let again = check(2, &case.head, None);
        case.page(|out| out.starts_at_page = Some((looks, TAP, again)));
        let run = case.look().await;
        assert_eq!(step(&run, "tap")["state"], "open", "{looks}");
        assert!(case.page(|out| out.starts_at_page.is_none()), "{looks}");
        case.nothing_was_done();
        let passed = check(2, &case.head, Some("success"));
        case.tap(|out| out.checks[1] = passed);
        assert_eq!(case.after(1).await["state"], "published", "{looks}");
    }
}

/// The unit's own list with this text in the place of that.
fn changed_list(from: &str, to: &str) -> Arc<List> {
    let own = include_str!("../release.toml");
    assert_eq!(own.matches(from).count(), 1, "{from}");
    Arc::new(List::parse(&own.replace(from, to), OWN).unwrap())
}

/// The files are the same, and the list of the next version of the unit wants one more.
#[tokio::test]
async fn a_list_that_wants_more_is_held_against_the_same_files() {
    let mut case = Case::of(OWN, Some("none")).await;
    let checks = case.tap(|out| std::mem::take(&mut out.checks));
    case.look().await;
    case.tap(|out| out.checks = checks);
    let more = "companions = [\"sigstore.json\", \"sbom.json\"]";
    case.bench.list = changed_list("companions = [\"sigstore.json\"]", more);
    let run = case.after(1).await;
    assert_eq!(step(&run, "tap")["tries"], 1);
    let run = case.after(60).await;
    case.stopped(&run, "tap", "x86_64-unknown-linux-musl.tar.gz.sbom.json");
    case.nothing_was_done();
}

/// Put aside the check of this target, as `settle` does.
async fn set_aside(case: &Case, target: &str) {
    let step = json!({
        "name": format!("check-{target}"), "state": "set_aside", "at": "20261224T060000Z",
        "override": "settle-1",
    });
    let change = |run: &mut Value| run["steps"].as_array_mut().unwrap().push(step);
    case.bench.change(case.repo, change).await;
}

/// Of two targets on one page, and of two formulae.
#[tokio::test]
async fn a_check_that_is_set_aside_leaves_every_other_one() {
    let first = "assets = [\"hgl-{version}-{target}.tar.gz\"]\n";
    let both = "assets = [\"hgl-{version}-{target}.tar.gz\", \
                \"hgl-debug-{version}-{target}.tar.gz\"]\n";
    let second = "targets = [\"macos-arm64\", \"linux-x86_64\"]\nchecksums = \"sha256\"\n\n\
                  [[release.target]]\nname = \"debug\"\nkind = \"github-release\"\n\
                  assets = [\"hgl-debug-{version}-{target}.tar.gz\"]\n";
    // In the second list the target that is set aside names the files of the other one too.
    for assets in [first, both] {
        for name in ["hgl", "hgl-debug"] {
            let mut case = Case::new().await;
            case.bench.list = changed_list(both, &format!("{assets}{second}"));
            set_aside(&case, "assets").await;
            let side = format!("{name}-{V}-linux-x86_64.tar.gz.sha256");
            case.page(|out| out.files.insert(side.clone(), ("wrong".into(), false)));
            let run = case.look().await;
            if name == "hgl-debug" {
                case.stopped(&run, "check-debug", &side);
                case.nothing_was_done();
                continue;
            }
            assert_eq!(run["state"], "published", "{run}");
            let events = case.events();
            let body = events.values().next().unwrap();
            let aside = json!([{ "step": "check-assets", "override": "settle-1" }]);
            assert_eq!(body["set_aside"], aside);
        }
    }

    // The last look before the tag does not repeat the one that was set aside.
    for name in ["hgl-debug", "hgl"] {
        let case = Case::new().await;
        set_aside(&case, "tap-hgl-debug").await;
        case.page(|out| out.tag_goes = Some(3));
        let run = case.look().await;
        assert_eq!(step(&run, "forge-tag")["tries"], 1);
        case.page(|out| out.tag_goes = None);
        let key = at(&"e".repeat(40), name);
        case.tap(|out| *out.texts.get_mut(&key).unwrap() += "url\n");
        let run = case.after(1).await;
        match name {
            "hgl-debug" => assert_eq!(run["state"], "published", "{run}"),
            _ => case.stopped(&run, "forge-tag", "Formula/hgl.rb has a line"),
        }
    }
}

/// After a restart the copy of the released repository can be new.
#[tokio::test]
async fn a_template_is_read_also_from_a_new_copy() {
    for at in ["tap", "check-tap-hgl-ai"] {
        let case = Case::of(OWN, Some("none")).await;
        if at == "check-tap-hgl-ai" {
            case.tap(|out| out.checks.clear());
            case.look().await;
            case.bench.world.merge(TAP, 7, &case.head).await.unwrap();
            let done = json!({ "name": "tap", "state": "done", "at": "20261224T060000Z" });
            case.bench
                .change(OWN, |run| {
                    let steps = run["steps"].as_array_mut().unwrap();
                    steps.retain(|step| step["name"] != "tap");
                    steps.push(done);
                })
                .await;
        }
        case.bench.world.bare(OWN);
        assert_eq!(case.look().await["state"], "published", "{at}");
    }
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
    let main = case.bench.world.main(TAP);
    case.tap(|out| {
        out.pulls.clear();
        for (file, text) in formulae {
            out.texts
                .insert(("main".into(), file.clone()), text.clone());
            out.texts.insert((main.clone(), file), text);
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

/// Helper to build an `abandon` request for `COMPILER` at `V`.
fn abandon_compiler(id: &str) -> Asked<'_> {
    Asked {
        id,
        repo: COMPILER,
        run: None,
        version: None,
        reason: Some("by the test"),
        act: Act::Abandon(V),
    }
}

/// Stop between `evt.release.published` and saving the run document: `abandon` reconciles the run
/// as `published` from the stored event and refuses; a restart without a publisher reconciles it
/// too, also when the repository is no longer in `serves`.
#[tokio::test]
async fn a_published_event_is_reconciled_after_a_stop_before_the_run_is_saved() {
    let run_key = run::key(COMPILER).unwrap();

    // 1. Hub fails on the final run write after `evt.release.published` is stored, then `abandon`
    //    arrives before the next look.
    let case = Case::stop_after_published_event().await;
    // Even with the forge down, `abandon` reconciles from the stored event ID and refuses.
    case.bench.world.down(Some("no route"));
    let unit = case.bench.preparer();
    let Started::No(why) = unit.act(&abandon_compiler("end-1")).await.unwrap() else {
        panic!("abandon succeeded after evt.release.published")
    };
    assert!(why.contains("the last one is published"), "{why}");
    assert_eq!(case.bench.run(COMPILER).await["state"], "published");
    assert_eq!(case.events().len(), 1);
    assert_eq!(case.publish_attempts(), 1);
    // Retrying the same request id returns the recorded refusal.
    let Started::No(again) = unit.act(&abandon_compiler("end-1")).await.unwrap() else {
        panic!("retried abandon succeeded")
    };
    assert_eq!(again, why);

    // 2. On restart, a look reconciles the run from the stored event without needing GitHub or a
    //    publisher, and publishes no second attempt.
    let case = Case::stop_after_published_event().await;
    case.page(|out| out.tag_goes = Some(0));
    case.bench.preparer().advance_all().await;
    assert_eq!(case.bench.run(COMPILER).await["state"], "published");
    assert_eq!(case.events().len(), 1);
    assert_eq!(case.publish_attempts(), 1);

    // 3. Even when `serves` no longer names the repository, restart reconciles it and clears idle.
    let case = Case::stop_after_published_event().await;
    std::fs::write(case.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    let unit = case.bench.preparer();
    unit.advance_all().await;
    assert_eq!(case.bench.run(COMPILER).await["state"], "published");
    assert_eq!(case.publish_attempts(), 1);
    assert!(
        !unit
            .checks()
            .iter()
            .any(|c| c.name == format!("run-{COMPILER}")),
        "{:?}",
        unit.checks()
    );

    // 4. Unreadable run document whose saved `evt.release.published` is on the hub refuses `abandon`.
    let case = Case::stop_after_published_event().await;
    let old = case.bench.unit().doc_get(&run_key).await.unwrap().unwrap();
    case.bench
        .unit()
        .doc_update(
            &run_key,
            json!({ "id": "ask-1", "state": "publishing", "version": 7 }),
            old.revision,
        )
        .await
        .unwrap();
    let Started::No(why) = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-unread"))
        .await
        .unwrap()
    else {
        panic!("abandon succeeded on unreadable run with delivered event")
    };
    assert!(why.contains("already published"), "{why}");
    assert_eq!(case.publish_attempts(), 1);

    // 5. `prepare` reconciles the already-published run instead of refusing it as still open.
    let case = Case::stop_after_published_event().await;
    let started = case
        .bench
        .preparer()
        .start(COMPILER, "ask-2", None)
        .await
        .unwrap();
    assert_eq!(case.bench.run(COMPILER).await["state"], "published");
    assert_eq!(case.publish_attempts(), 1);
    assert!(
        matches!(started, Started::No(ref why) if why.contains("nothing is new")),
        "{started:?}"
    );
}

/// A saved announcement in `doc.release.waits.REPO` alone does not prove delivery: if the stop
/// happened before `evt.release.published` reached the hub, restart does not falsely mark the run
/// `published`, `abandon` is still refused because `forge-tag` is done, and the next look sends
/// the saved event. Without `forge-tag` or the forge tag, an undelivered announcement does not
/// block `abandon`.
#[tokio::test]
async fn a_saved_announcement_alone_does_not_prove_delivery() {
    let case = Case::new().await;
    case.bench.bus.cut("evt.release.published", 0);
    case.look().await;
    assert!(case.events().is_empty());
    let run = case.bench.run(COMPILER).await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(step(&run, "forge-tag")["state"], "done");
    let waits_key = format!("doc.release.waits.{COMPILER}");
    let waits = case
        .bench
        .unit()
        .doc_get(&waits_key)
        .await
        .unwrap()
        .unwrap();
    let saved_id = waits.value["published"]["event"]
        .as_str()
        .unwrap()
        .to_owned();

    // A restart without publisher must NOT falsely reconcile `published` from the saved waits.
    case.bench.preparer().advance_all().await;
    assert_eq!(case.bench.run(COMPILER).await["state"], "publishing");
    assert!(case.events().is_empty());

    // `abandon` is still refused because `forge-tag` is done, without marking `published`.
    let Started::No(why) = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-1"))
        .await
        .unwrap()
    else {
        panic!("abandon succeeded after forge-tag was done")
    };
    assert!(why.contains("already published"), "{why}");
    assert_eq!(case.bench.run(COMPILER).await["state"], "publishing");
    assert!(case.events().is_empty());

    // The next look with a publisher delivers the event under the saved id and finishes the run.
    let run = case.after(1).await;
    assert_eq!(run["state"], "published");
    let events = case.events();
    assert_eq!(events.len(), 1);
    assert!(events.contains_key(&saved_id));

    // Distinct case: saved announcement with no delivered event, no `forge-tag` step, and no tag
    // on the forge does not prove publication and still allows `abandon`.
    let case = Case::new().await;
    case.bench
        .unit()
        .doc_create(
            &waits_key,
            json!({
                "run": "ask-1",
                "cut": case.cut,
                "since": "20261224T050000Z",
                "causes": [],
                "filed": {},
                "notes": [],
                "published": { "event": "evt-never-sent", "body": {} },
            }),
        )
        .await
        .unwrap();
    case.bench.preparer().advance_all().await;
    assert_eq!(case.bench.run(COMPILER).await["state"], "publishing");
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-2"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");
}

/// Stop after the tag was pushed to the forge and before `forge-tag` was written as `done`:
/// `abandon` checks the forge and refuses while the tag is at the cut; a forge read failure
/// fails transiently without abandoning or recording a permanent refusal; once the look runs,
/// the release finishes as `published`.
#[tokio::test]
async fn abandon_is_refused_after_the_forge_tag_is_pushed() {
    let case = Case::new().await;
    // Lose the answer to `push_tag` and cut the run update so `forge-tag` stays `open` while the
    // forge already holds the tag at the cut.
    case.page(|out| out.loses = true);
    let run_key = run::key(COMPILER).unwrap();
    let fetches = case.bench.world.hold_fetches(COMPILER);
    let cut_after_push = async {
        fetches.came().await;
        while !case.bench.world.synced().contains(&case.to_forge()[1]) {
            fetches.open();
            fetches.came().await;
        }
        case.bench.bus.cut(&run_key, 0);
        fetches.stay_open();
    };
    tokio::join!(case.look(), cut_after_push);
    let run = case.bench.run(COMPILER).await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(step(&run, "forge-tag")["state"], "open");
    assert!(case.events().is_empty());

    case.abandon_outage_then_refused("end-1").await;

    // Removing the repository from `serves` while `forge-tag` is still `open` (but the tag is
    // already on the forge) omits the unusable `abandon` command in `health` and `prepare`.
    case.assert_published_advice("cannot be abandoned", "ask-2", "finish publication")
        .await;

    // The next look adopts the forge tag and publishes the event.
    let run = case.after(1).await;
    assert_eq!(run["state"], "published");
    assert_eq!(case.events().len(), 1);
}

/// Preserve `abandon` when the tag on the forge is at another commit, or when `forge-tag` began
/// and stopped before any tag reached the forge.
#[tokio::test]
async fn abandon_is_preserved_for_a_tag_at_another_commit_or_no_forge_tag() {
    // 1. `forge-tag` is open/stopped, and the forge has the tag at another commit.
    let case = Case::new().await;
    let other = case.bench.world.land(COMPILER, "Later (#4)", &[]);
    case.bench.world.forge_tag_at(COMPILER, V, &other);
    case.bench
        .change(COMPILER, |run| {
            run["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "forge-tag", "state": "open", "at": "20261224T060000Z" }));
        })
        .await;
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-1"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");

    // 2. Before `forge-tag`, the forge has the tag at another commit (`tap` stopped on it).
    let case = Case::new().await;
    let other = case.bench.world.land(COMPILER, "Later (#4)", &[]);
    case.bench.world.forge_tag_at(COMPILER, V, &other);
    let run = case.look().await;
    case.stopped(&run, "tap", &other);
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-2"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");

    // 3. `forge-tag` began (`open`), and GitHub's tag disappeared before push so the forge has no tag.
    let case = Case::new().await;
    case.page(|out| out.tag_goes = Some(4));
    let run = case.look().await;
    assert_eq!(step(&run, "forge-tag")["state"], "open");
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-3"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");

    // 4. Before `forge-tag`, the forge already has the tag at the cut on a stale/empty copy:
    //    `abandon` refreshes the forge (propagating errors when unreachable) and refuses.
    let case = Case::new().await;
    // Fetch once while the forge has no tag, then add the tag on the forge afterwards.
    case.bench.world.look(COMPILER).await.unwrap();
    case.bench.world.forge_tag_at(COMPILER, V, &case.cut);
    assert_eq!(case.bench.world.own_tag(COMPILER, V).await.unwrap(), None);
    case.abandon_outage_then_refused("end-4").await;
    // Also after a restart with an empty copy (`bare`).
    case.bench.world.bare(COMPILER);
    let Started::No(why) = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-4b"))
        .await
        .unwrap()
    else {
        panic!("abandon succeeded on bare copy while forge holds tag at cut")
    };
    assert!(why.contains("already published"), "{why}");

    // 5. Unreadable `waits` before `forge-tag` still allows `abandon` (as `status` prescribes).
    let case = Case::new().await;
    let waits_key = format!("doc.release.waits.{COMPILER}");
    case.bench
        .unit()
        .doc_create(&waits_key, json!({ "bad": 1 }))
        .await
        .unwrap();
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-5"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");
}

/// A damaged `commit` string in an unreadable publishing run cannot establish that the forge tag
/// is at another commit: when the forge holds the final tag, `abandon` is refused as already
/// published, while a valid commit hash differing from the tag still allows `abandon`, and an
/// absent forge tag still allows `abandon`.
#[tokio::test]
async fn a_damaged_commit_field_does_not_allow_abandoning_a_tagged_release() {
    // 1. Publishing run with valid id/version, unfinished `forge-tag`, and damaged `commit`
    //    while the forge holds the final tag at the real cut: `abandon` must be refused.
    let case = Case::new().await;
    case.bench.world.forge_tag_at(COMPILER, V, &case.cut);
    case.replace_run(json!({
        "repo": COMPILER,
        "id": "ask-1",
        "state": "publishing",
        "version": V,
        "commit": "broken",
        "started_at": "20261224T050000Z",
        "steps": [
            { "name": "tag", "state": "done", "at": "20261224T060000Z" },
            { "name": "forge-tag", "state": "open", "at": "20261224T060100Z" },
        ],
    }))
    .await;
    let Started::No(why) = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-damaged"))
        .await
        .unwrap()
    else {
        panic!("abandon succeeded on a tagged release with a damaged commit field")
    };
    assert!(why.contains("already published"), "{why}");
    let kept = case
        .bench
        .unit()
        .doc_get(&run::key(COMPILER).unwrap())
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        (&kept["state"], &kept["commit"]),
        (&json!("publishing"), &json!("broken"))
    );

    // 2. Same damaged `commit`, but the forge has no tag: `abandon` is still allowed.
    let case = Case::new().await;
    case.replace_run(json!({
        "repo": COMPILER,
        "id": "ask-1",
        "state": "publishing",
        "version": V,
        "commit": "broken",
        "started_at": "20261224T050000Z",
        "steps": [
            { "name": "tag", "state": "done", "at": "20261224T060000Z" },
            { "name": "forge-tag", "state": "open", "at": "20261224T060100Z" },
        ],
    }))
    .await;
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-no-tag"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");

    // 3. Unreadable publishing run with a valid `commit` hash differing from the forge tag:
    //    the valid commit establishes that the tag is elsewhere, so `abandon` is still allowed.
    let case = Case::new().await;
    let other = case.bench.world.land(COMPILER, "Later (#4)", &[]);
    case.bench.world.forge_tag_at(COMPILER, V, &other);
    case.replace_run(json!({
        "repo": COMPILER,
        "id": "ask-1",
        "state": "publishing",
        "version": V,
        "commit": case.cut,
        "started_at": 7,
        "steps": [
            { "name": "tag", "state": "done", "at": "20261224T060000Z" },
            { "name": "forge-tag", "state": "open", "at": "20261224T060100Z" },
        ],
    }))
    .await;
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-valid-other"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    assert_eq!(case.bench.run(COMPILER).await["state"], "abandoned");
}

/// A misplaced run document naming another repository fails validation, and a `forge-tag: done`
/// inside that foreign document must not block recovery of this repository via `abandon` or
/// `withdraw`.
#[tokio::test]
async fn a_foreign_run_document_with_forge_tag_done_still_recovers() {
    let run_key = run::key(COMPILER).unwrap();

    // 1. Misplaced `publishing` document naming another repo with `forge-tag: done` recovers via `abandon`.
    let case = Case::new().await;
    let old = case.bench.unit().doc_get(&run_key).await.unwrap().unwrap();
    case.bench
        .unit()
        .doc_update(
            &run_key,
            json!({
                "repo": "other-repo",
                "id": "ask-foreign",
                "state": "publishing",
                "version": V,
                "commit": case.cut,
                "started_at": "20261224T050000Z",
                "steps": [
                    { "name": "tag", "state": "done", "at": "20261224T060000Z" },
                    { "name": "forge-tag", "state": "done", "at": "20261224T060100Z" },
                ],
            }),
            old.revision,
        )
        .await
        .unwrap();
    let went = case
        .bench
        .preparer()
        .act(&abandon_compiler("recover-1"))
        .await
        .unwrap();
    assert_eq!(went, Started::Yes);
    let run = case.bench.run(COMPILER).await;
    assert_eq!(
        (&run["repo"], &run["state"]),
        (&json!(COMPILER), &json!("abandoned"))
    );

    // 2. Misplaced `preparing` document naming another repo with `forge-tag: done` recovers via `withdraw`.
    let case = Case::new().await;
    let old = case.bench.unit().doc_get(&run_key).await.unwrap().unwrap();
    case.bench
        .unit()
        .doc_update(
            &run_key,
            json!({
                "repo": "other-repo",
                "id": "ask-foreign-2",
                "state": "preparing",
                "started_at": "20261224T050000Z",
                "steps": [
                    { "name": "forge-tag", "state": "done", "at": "20261224T060100Z" },
                ],
            }),
            old.revision,
        )
        .await
        .unwrap();
    let withdraw = Asked {
        id: "recover-2",
        repo: COMPILER,
        run: None,
        version: None,
        reason: Some("misplaced"),
        act: Act::Withdraw,
    };
    let went = case.bench.preparer().act(&withdraw).await.unwrap();
    assert_eq!(went, Started::Yes);
    let run = case.bench.run(COMPILER).await;
    assert_eq!(
        (&run["repo"], &run["state"]),
        (&json!(COMPILER), &json!("withdrawn"))
    );
}

/// Once a release is already published (`forge-tag` done, or delivered `evt.release.published`),
/// `health`, `status`, and `prepare` never promise that `abandon` ends the run: they omit the
/// unusable command and direct the operator to finish publication or repair an unreadable document.
#[tokio::test]
async fn advice_after_forge_tag_done_never_promises_abandon() {
    // 1. Undelivered event after `forge-tag: done`: `health` (unserved) and `prepare`.
    let case = Case::new().await;
    case.bench.bus.cut("evt.release.published", 0);
    case.look().await;
    assert_eq!(
        step(&case.bench.run(COMPILER).await, "forge-tag")["state"],
        "done"
    );
    case.assert_published_advice("finish publication", "ask-2", "finish publication")
        .await;

    // 2. Unreadable `waits` and obsolete saved `abandon` stop command with `forge-tag: done`
    //    both omit `abandon` in `status::stalls`.
    let mut run_val = case.bench.run(COMPILER).await;
    run_val["stop"] = json!({
        "step": "event",
        "reason": "stopped before upgrade",
        "command": format!("hgl-ai release abandon {COMPILER} {V}"),
        "at": "20261224T060500Z",
    });
    let stopped_run = run::Run::read(run_val).unwrap();
    let stalls = status::stalls(
        &stopped_run,
        &Err(anyhow::anyhow!("cannot be read")),
        &case.bench.list,
    );
    let event_stop = stalls.iter().find(|s| s.step == "event").unwrap();
    assert_eq!(event_stop.command, None, "{event_stop:?}");
    let waits_stop = stalls.iter().find(|s| s.step == "waits").unwrap();
    assert_eq!(waits_stop.command, None, "{waits_stop:?}");
    assert!(
        waits_stop.reason.contains("repair the waits document"),
        "{waits_stop:?}"
    );

    // 3. Unreadable run document with `forge-tag: done` omits `abandon` in `status`, `health`,
    //    and `prepare`.
    case.assert_unread_published_advice(
        json!({
            "repo": COMPILER,
            "id": "ask-1",
            "state": "publishing",
            "version": 7,
            "steps": [{ "name": "forge-tag", "state": "done", "at": "20261224T060100Z" }],
        }),
        "ask-3",
        true,
    )
    .await;

    // 4. Unreadable run document with NO steps and a delivered `evt.release.published` omits
    //    `abandon` in `status` (even without service health checks), `prepare`, `health`,
    //    `again`, and `withdraw`.
    let case = Case::stop_after_published_event().await;
    case.assert_unread_published_advice(
        json!({ "id": "ask-1", "state": "publishing", "version": 7 }),
        "ask-4",
        false,
    )
    .await;
    let unit = case.bench.preparer();
    for (id, act, expected) in [
        ("again-unread", Act::Again, "repair the document"),
        ("withdraw-unread", Act::Withdraw, "already published"),
    ] {
        let asked = Asked {
            id,
            repo: COMPILER,
            run: None,
            version: None,
            reason: None,
            act,
        };
        let Started::No(why) = unit.act(&asked).await.unwrap() else {
            panic!("{id} succeeded on unreadable run with delivered event")
        };
        assert!(!why.contains("release abandon"), "{id}: {why}");
        assert!(why.contains(expected), "{id}: {why}");
    }

    // 5. Missing `version` after a push with `forge-tag: open` yields `Unknown` advice: `health`
    //    omits `abandon`, `prepare`/`base`/`renew` are conditional, and `abandon` with the
    //    supplied version still checks the forge and refuses.
    let case = Case::new().await;
    case.bench.world.forge_tag_at(COMPILER, V, &case.cut);
    case.replace_run(json!({
        "repo": COMPILER,
        "id": "ask-1",
        "state": "publishing",
        "commit": case.cut,
        "steps": [{ "name": "forge-tag", "state": "open", "at": "20261224T060100Z" }],
    }))
    .await;
    let (_, check, why) = case.unserved_health_and_prepare("ask-5").await;
    assert_eq!(check.fix, None, "{check:?}");
    assert!(
        check.detail.contains("could not be checked"),
        "{}",
        check.detail
    );
    assert!(why.contains("could not be checked"), "{why}");
    let Started::No(why) = case
        .bench
        .preparer()
        .act(&abandon_compiler("end-missing-ver"))
        .await
        .unwrap()
    else {
        panic!("abandon succeeded when forge holds tag at cut")
    };
    assert!(why.contains("already published"), "{why}");

    // 6. Forge outage on a publishing run (`Unknown`): `base` and `renew` give conditional advice
    //    instead of unconditionally promising `abandon`.
    let case = Case::new().await;
    case.bench.world.down(Some("no route"));
    let unit = case.bench.preparer();
    let word = Word {
        id: "base-1",
        seq: 1,
        repo: COMPILER,
        commit: &case.cut,
        tag: V,
    };
    let why = unit.base(&word).await.unwrap().unwrap_err();
    assert!(why.contains("could not be checked"), "{why}");
    let renew = Renew {
        id: "renew-1",
        repo: COMPILER,
        row: "1",
        at: Revision(1),
    };
    let why = unit.renew(&renew).await.unwrap().unwrap_err();
    assert!(why.contains("could not be checked"), "{why}");

    // 7. A cached health warning from a previous published run does NOT hide the recovery command
    //    of a different, unrelated unreadable run in `status`.
    let case = Case::new().await;
    case.replace_run(json!({ "id": "ask-other", "state": "publishing", "version": "2026.12.12" }))
        .await;
    let stale_check = Check {
        name: format!("run-{COMPILER}"),
        level: Level::Warn,
        detail: format!(
            "the run of {COMPILER} waits: `serves` of [release.prepare] does not name \
             {COMPILER}. The release is already published, so it cannot be abandoned: name it \
             there to finish publication"
        ),
        fix: None,
    };
    let run_stop = case.unread_run_stop(vec![stale_check]).await;
    assert_eq!(
        run_stop["command"],
        format!("hgl-ai release abandon {COMPILER} 2026.12.12")
    );
    assert!(
        run_stop["reason"]
            .as_str()
            .unwrap()
            .contains("If the release is not already published on the forge"),
        "{run_stop}"
    );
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
