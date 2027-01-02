//! The sync up to the cut and the rehearsal on GitHub, on the kit's hub in memory with a
//! scripted forge and GitHub. Time is the scripted clock's. How the client starts and finds a
//! workflow is in `github.rs`; what the checks before it do is in `prove.rs`.
use std::sync::Arc;

use chrono::Duration;
use hgl_ai_kit::{Hub, Running, hub::new_id};
use hgl_ai_release::{
    prepare::{Act, Asked, Preparer, Started},
    status,
    sync::Syncer,
};
use serde_json::{Value, json};

#[path = "support/fleet.rs"]
mod fleet;
#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use fleet::{Fleet, event, example, landed};
use world::{Bench, Rehearsals, step};

const GATE: &str = "status_by = [\"windows-check\"]\n\
     [release.prepare.gate]\nhgraph = [\"linux-x86_64\"]\n";
const SYNCS: &str = "[release.sync]\nserves = [\"hgraph\", \"hgl_std\", \"hgl_jetbrains_plugin\"]";
const FLOW: &str = "Build, test, and publish Python distributions";
const RUN: &str = "doc.release.run.hgraph";
const WAITS: &str = "doc.release.waits.hgraph";

/// hgraph with 0.9.41 out and one landing since, whose every check held. GitHub's `main` lacks
/// that landing.
struct Case {
    bench: Bench,
    fleet: Fleet,
    cut: String,
    syncer: Arc<Syncer>,
    unit: Preparer,
    _services: [Running; 2],
}

fn unit(bench: &Bench, syncer: &Arc<Syncer>) -> Preparer {
    bench.preparer().beside(syncer.clone())
}

impl Case {
    async fn new() -> Self {
        Self::with(SYNCS).await
    }

    async fn with(settings: &str) -> Self {
        let bench = Bench::new();
        bench.settings(&format!("{GATE}{settings}"));
        let old = bench.world.land("hgraph", "Old (#2)", &[]);
        let at = bench.now() - Duration::days(1);
        bench.world.publish("hgraph", "0.9.41", &old, at);
        bench.world.push("hgraph", &old);
        let cut = bench.world.land("hgraph", "New (#3)", &[]);
        let forge = bench.adaptor(None).await;
        let (fleet, builder) = Fleet::start(&bench).await;
        let syncer = Arc::new(bench.syncer());
        let unit = unit(&bench, &syncer);
        let case = Self {
            bench,
            fleet,
            cut: cut.clone(),
            syncer,
            unit,
            _services: [forge, builder],
        };
        let msg = event(
            &case.bench,
            1,
            landed(3, &cut, None),
            "evt.lander.landed.v1",
        );
        case.unit.landed(&msg).await.unwrap();
        case.bench.prepare("hgraph", "ask-1").await;
        case.proven().await;
        case
    }

    /// The same with GitHub's `main` at the cut, and the workflow started.
    async fn started(ends: Option<&'static str>) -> Self {
        let case = Self::new().await;
        case.bench.world.push("hgraph", &case.cut);
        case.github(|r| r.ends = ends);
        case.look().await;
        case
    }

    /// The same with the workflow failed, and its issue filed.
    async fn failed() -> Self {
        let case = Self::started(Some("failure")).await;
        case.look().await;
        assert_eq!(case.bench.issues.all().len(), 1);
        case
    }

    /// The proofs, the reviews and the blockers hold at the run's cut, and it waits for nothing.
    async fn proven(&self) {
        let builds_ready = async |run: &Value| {
            let Some(proofs) = run["proofs"].as_array() else {
                return false;
            };
            if proofs.is_empty() {
                return false;
            }
            for proof in proofs {
                if let Some(id) = proof["build"].as_str()
                    && self
                        .bench
                        .unit()
                        .doc_get(&format!("doc.builder.build.{id}"))
                        .await
                        .unwrap()
                        .is_none()
                {
                    return false;
                }
            }
            true
        };
        let mut run = self.bench.run("hgraph").await;
        if !builds_ready(&run).await {
            // `Fleet::request` writes each build document before replying; a one-shot hub cut
            // during `prove` can interrupt at most one look.
            run = self.look().await;
            if !builds_ready(&run).await {
                run = self.look().await;
            }
        }
        assert!(builds_ready(&run).await, "{run}");
        let commit = run["commit"].as_str().unwrap().to_owned();
        let status = json!({
            "context": "windows",
            "state": "success",
            "by": "windows-check",
            "at": "20261224T055500Z",
            "text": "",
            "url": "https://builds.example/1",
        });
        self.bench
            .board
            .lock()
            .unwrap()
            .statuses
            .insert(commit, vec![status]);
        let mut passed_runs = Vec::new();
        for proof in run["proofs"].as_array().into_iter().flatten() {
            if let Some(id) = proof["build"].as_str() {
                self.fleet.built(id, |_| {}).await;
                let test_run = self.fleet.tested(&self.bench, id, |_| {}).await;
                passed_runs.push((id.to_owned(), test_run));
            }
        }
        let done = |run: &mut Value| {
            if let Some(proofs) = run["proofs"].as_array_mut() {
                for proof in proofs {
                    proof["state"] = json!("passed");
                    if let Some(id) = proof["build"].as_str()
                        && let Some((_, test_run)) = passed_runs.iter().find(|(b, _)| b == id)
                    {
                        proof["run"] = json!(test_run);
                    }
                    if proof["status"] == "windows" {
                        proof["url"] = json!("https://builds.example/1");
                    }
                }
            }
            for name in ["proof", "reviews", "blockers"] {
                let steps = run["steps"].as_array_mut().unwrap();
                steps.retain(|step| step["name"] != name);
                steps.push(json!({ "name": name, "state": "done", "at": "20261224T060000Z" }));
            }
        };
        self.change(RUN, done).await;
        self.change(WAITS, |waits| waits["notes"] = json!([])).await;
    }

    /// Change a document, also where the hub goes away at the first try.
    async fn change(&self, key: &str, with: impl Fn(&mut Value)) {
        let hub = self.bench.unit();
        loop {
            let doc = hub.doc_get(key).await.unwrap().unwrap();
            let mut value = doc.value;
            with(&mut value);
            if hub.doc_update(key, value, doc.revision).await.is_ok() {
                return;
            }
        }
    }

    fn github<T>(&self, with: impl FnOnce(&mut Rehearsals) -> T) -> T {
        self.bench.world.rehearsals("hgraph", with)
    }

    /// The end of the run of the workflow that was started last.
    fn ends(&self, with: &'static str) {
        self.github(|r| r.runs.last_mut().unwrap().3 = Some(with));
    }

    /// How many were started, and the commits that the branch was at.
    fn made(&self) -> (usize, Vec<String>) {
        self.github(|r| {
            assert!(r.branches.iter().all(|(name, _)| name == "release/0.9.42"));
            let at = r.branches.iter().map(|(_, commit)| commit.clone());
            (r.runs.len(), at.collect())
        })
    }

    async fn look(&self) -> Value {
        self.unit.advance_all().await;
        self.bench.run("hgraph").await
    }

    async fn after(&self, minutes: i64) -> Value {
        self.bench.clock.advance(Duration::minutes(minutes));
        self.look().await
    }

    /// The unit stops, and starts with a new copy of the repository.
    fn restart(&mut self) {
        self.bench.world.bare("hgraph");
        self.syncer = Arc::new(self.bench.syncer());
        self.unit = unit(&self.bench, &self.syncer);
    }

    async fn status(&self) -> String {
        let operator = self.bench.bus.connect("operator");
        let shown = status::status(&operator, &self.bench.list, &Ok(Vec::new())).await;
        shown.unwrap().text
    }

    async fn again(&self) {
        let asked = Asked {
            id: &new_id(),
            repo: "hgraph",
            run: None,
            version: None,
            reason: None,
            act: Act::Again,
        };
        assert_eq!(self.unit.act(&asked).await.unwrap(), Started::Yes);
    }

    /// The forge says that the issue was closed.
    async fn close(&self, issue: u64) {
        let mut whole = example("forge/evt.forge.issue.v1.examples/ok/closed.json");
        whole["env"]["about"] = json!({ "repo": "hgraph" });
        whole["body"]["number"] = json!(issue);
        let msg = event(&self.bench, 50, whole, "evt.forge.issue.v1");
        self.unit.issue("hgraph", &msg).await.unwrap();
    }

    /// A change lands by the lander, for the task `issue`.
    async fn fix(&self, pr: u64, issue: Option<u64>) -> String {
        let world = &self.bench.world;
        let commit = world.land("hgraph", &format!("Fix (#{pr})"), &[]);
        let whole = landed(pr, &commit, issue);
        let msg = event(&self.bench, 40 + pr, whole, "evt.lander.landed.v1");
        self.unit.landed(&msg).await.unwrap();
        commit
    }
}

fn is_done(run: &Value) -> bool {
    step(run, "rehearsal")["state"] == "done"
}

fn has(run: &Value, name: &str) -> bool {
    let steps = run["steps"].as_array().unwrap();
    steps.iter().any(|step| step["name"] == name)
}

// --- GitHub's main up to the cut ---------------------------------------------------------

#[tokio::test]
async fn a_cut_is_synced_and_rehearsed_and_nothing_is_published() {
    let case = Case::new().await;
    let run = case.look().await;
    assert_eq!(step(&run, "sync")["state"], "open");
    assert!(!has(&run, "rehearsal") && case.made().0 == 0);
    // It is asked for once.
    case.look().await;
    case.syncer.pass().await;
    assert_eq!(case.bench.world.synced(), ["hgraph"]);

    let run = case.look().await;
    assert_eq!(step(&run, "sync")["state"], "done");
    assert!(step(&run, "sync").get("found").is_none());
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    assert_eq!(case.made(), (1, vec![case.cut.clone()]));
    let of = case.github(|r| r.runs[0].clone());
    let branch = "release/0.9.42".to_owned();
    assert_eq!(of, (FLOW.to_owned(), branch, case.cut.clone(), None));

    let run = case.after(1).await;
    let page = "https://pages.example/runs/1";
    assert_eq!(step(&run, "rehearsal")["url"], page);
    let text = case.status().await;
    assert!(text.contains("at step rehearsal, until "), "{text}");
    assert!(text.contains(page) && !text.contains("stop at"), "{text}");
    case.ends("success");
    let run = case.after(1).await;
    assert!(is_done(&run));
    assert_eq!(step(&run, "rehearsal")["url"], page);
    assert_eq!(
        (&run["state"], &run["approval"], &run["commit"]),
        (&json!("publishing"), &json!("none"), &json!(case.cut))
    );
    assert_eq!(step(&run, "recheck")["state"], "done");
    assert_eq!((case.made().0, case.bench.issues.all().len()), (1, 0));
    assert!(
        case.status()
            .await
            .contains("stop at tag: Every check held")
    );
    let own_writes = || {
        let writes = case.bench.bus.writes();
        writes.iter().filter(|w| w.writer == "release").count()
    };
    let writes = own_writes();
    case.look().await;
    assert_eq!(own_writes(), writes);
}

/// The end of the sync wakes the run: no time passes here.
#[tokio::test]
async fn the_service_goes_on_from_the_sync_by_itself() {
    let case = Case::new().await;
    let unit = Arc::new(unit(&case.bench, &case.syncer));
    let drives = [
        tokio::spawn(case.syncer.clone().drive()),
        tokio::spawn(unit.drive()),
    ];
    case.bench.world.until_rehearsed("hgraph").await;
    drives.iter().for_each(tokio::task::JoinHandle::abort);
    assert_eq!(case.made().1, std::slice::from_ref(&case.cut));
}

#[tokio::test]
async fn a_sync_that_went_past_the_cut_is_as_good() {
    let case = Case::new().await;
    let later = case.bench.world.land("hgraph", "Later (#4)", &[]);
    for commit in [&case.cut, &later] {
        case.bench.world.push("hgraph", commit);
    }
    let run = case.look().await;
    let sync = step(&run, "sync");
    assert_eq!(
        (&sync["state"], &sync["found"]),
        (&json!("done"), &json!(true))
    );
    assert_eq!(case.syncer.pass().await, None);
    assert!(case.bench.world.synced().is_empty());
    // The rehearsal is of the cut all the same.
    assert_eq!(case.made(), (1, vec![case.cut.clone()]));
}

#[tokio::test]
async fn a_repository_that_is_not_synced_names_the_setting() {
    let case = Case::with("").await;
    case.look().await;
    let text = case.status().await;
    assert!(
        text.contains("stop at sync: GitHub's main does not hold the cut"),
        "{text}"
    );
    assert!(text.contains("`serves` of [release.sync]"), "{text}");
    assert!(case.bench.alerts().is_empty());
    case.after(15).await;
    case.look().await;
    assert_eq!(case.bench.causes(), ["setting release.sync.serves"]);

    case.bench.settings(&format!("{GATE}{SYNCS}"));
    case.look().await;
    case.syncer.pass().await;
    let run = case.look().await;
    assert_eq!(step(&run, "sync")["state"], "done");
    assert!(!case.status().await.contains("stop at"));
}

/// The sync tells of its own stop, and the run waits for it without one.
#[tokio::test]
async fn a_sync_that_stops_holds_the_run_until_one_passes() {
    let mut case = Case::new().await;
    case.bench.world.wrong("hgraph", Some(("no_main", None)));
    case.look().await;
    case.syncer.pass().await;
    let run = case.after(60).await;
    assert_eq!(step(&run, "sync")["state"], "open");
    assert!(run.get("stop").is_none());
    assert_eq!(case.bench.causes(), ["no_main"]);
    assert_eq!(case.syncer.pass().await, None, "it is not asked for again");
    // After a restart it is asked for anew.
    case.restart();
    case.look().await;
    case.bench.world.wrong("hgraph", None);
    case.syncer.pass().await;
    let run = case.look().await;
    assert_eq!(step(&run, "sync")["state"], "done");
    assert_eq!(case.made().0, 1);
}

/// A sync that began before the cut is over after the run has asked for its own, which is
/// then under way. The earlier one is no answer.
#[tokio::test]
async fn an_earlier_sync_is_not_taken_for_the_one_that_was_asked_for() {
    for stops in [false, true] {
        let case = Case::new().await;
        let (world, syncer) = (&case.bench.world, &case.syncer);
        world.lags("hgraph", true);
        let gate = world.gate("hgraph");
        syncer.ask("hgraph").unwrap();
        let asks = async {
            gate.came().await;
            assert_eq!(step(&case.look().await, "sync")["state"], "open");
            world.fails("hgraph", stops.then_some("after"));
            gate.open();
        };
        tokio::join!(syncer.pass(), asks);
        world.fails("hgraph", None);
        let looks = async {
            gate.came().await;
            let run = case.look().await;
            assert_eq!(step(&run, "sync")["state"], "open");
            assert!(step(&run, "sync").get("tries").is_none(), "{run}");
            world.lags("hgraph", false);
            gate.open();
        };
        tokio::join!(syncer.pass(), looks);
        assert_eq!(step(&case.look().await, "sync")["state"], "done");
    }
}

#[tokio::test]
async fn a_cut_that_github_does_not_show_after_the_sync_stops_at_the_limit() {
    let case = Case::new().await;
    case.bench.world.lags("hgraph", true);
    case.look().await;
    for _ in 0..80 {
        case.syncer.pass().await;
        case.after(1).await;
    }
    let run = case.bench.run("hgraph").await;
    assert_eq!(run["stop"]["step"], "sync");
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    assert_eq!(case.bench.causes(), ["stopped"]);
    case.bench.world.lags("hgraph", false);
    case.again().await;
    assert_eq!(step(&case.look().await, "sync")["state"], "done");
}

// --- The workflow ------------------------------------------------------------------------

#[tokio::test]
async fn an_older_success_cannot_answer_for_a_running_rehearsal() {
    let mut case = Case::started(Some("success")).await;
    case.github(|r| {
        let mut newer = r.runs[0].clone();
        newer.3 = None;
        r.runs.push(newer);
    });
    let page = "https://pages.example/runs/2";
    assert_eq!(step(&case.look().await, "rehearsal")["url"], page);
    let mut newer = case.github(|r| r.runs.pop().unwrap());
    let run = case.look().await;
    assert!(!is_done(&run));
    assert_eq!(step(&run, "rehearsal")["url"], page);
    newer.3 = Some("failure");
    case.github(|r| r.runs.push(newer));
    assert!(!is_done(&case.look().await));
    let failed = case.github(|r| r.runs.pop().unwrap());
    for _ in 0..3 {
        case.restart();
        let run = case.after(60).await;
        let flow = step(&run, "rehearsal");
        assert_eq!(flow["state"], "open");
        assert_eq!(flow["url"], page);
        assert!(flow["tries"].is_null() && run["stop"].is_null());
        let status = case.status().await;
        assert!(status.contains("ended with failure"), "{status}");
        assert!(status.contains("Its issue is hgraph#800."), "{status}");
    }
    assert_eq!(case.bench.issues.all().len(), 1);
    case.github(|r| r.runs.push(failed));
    case.ends("success");
    assert!(is_done(&case.look().await));
}

/// Only the branch rehearses before the question: hgl_std has no workflow, and the plugin's
/// needs the tag.
#[tokio::test]
async fn what_has_no_rehearsal_on_a_branch_starts_none() {
    let list = hgl_ai_release::List::own().unwrap();
    for (repo, steps) in [
        ("hgraph", &["sync", "rehearsal"][..]),
        ("hgl-compiler", &["sync", "rehearsal"]),
        ("hgl-ai", &["sync", "rehearsal"]),
        ("hgl_std", &["sync"]),
        ("hgl_jetbrains_plugin", &["sync"]),
    ] {
        let entry = list.release(repo).unwrap();
        assert_eq!(hgl_ai_release::prepare::on_github(entry), steps, "{repo}");
    }
}

/// A run that ended well is taken, whoever started it. One that failed before this run came to
/// it says nothing of now.
#[tokio::test]
async fn a_run_that_was_there_counts_if_it_did_not_fail() {
    for (ends, more) in [(Some("success"), 0), (None, 0), (Some("failure"), 1)] {
        let case = Case::new().await;
        case.bench.world.push("hgraph", &case.cut);
        let there = (FLOW.into(), "release/0.9.42".into(), case.cut.clone(), ends);
        case.github(|r| r.runs.push(there));
        let run = case.look().await;
        assert_eq!(case.made().0, 1 + more, "{ends:?}");
        assert_eq!(is_done(&run), ends == Some("success"), "{ends:?}");
        case.ends("success");
        assert!(is_done(&case.after(1).await), "{ends:?}");
        assert!(case.bench.issues.all().is_empty(), "{ends:?}");
    }
}

#[tokio::test]
async fn a_failed_workflow_gets_one_issue_and_the_run_waits() {
    let mut case = Case::failed().await;
    for _ in 0..3 {
        case.after(60).await;
        case.restart();
    }
    let run = case.look().await;
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    assert!(run.get("stop").is_none());
    let all = case.bench.issues.all();
    assert_eq!((all.len(), case.made().0), (1, 1));
    assert_eq!(
        all[0]["title"],
        "Release 0.9.42: the rehearsal on GitHub failed"
    );
    let body = all[0]["body"].as_str().unwrap();
    for part in [
        case.cut.as_str(),
        "ended with failure",
        "`release/0.9.42`",
        "publishes nothing",
        "close this issue: the workflow is then started again",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    let text = case.status().await;
    assert!(
        text.contains("stop at rehearsal: the rehearsal on GitHub failed"),
        "{text}"
    );
    assert!(text.contains("Its issue is hgraph#800."), "{text}");
    let publish = format!("hgl-ai release override publish hgraph {}", case.cut);
    assert!(text.contains(&publish), "{text}");
    // The issue asks for the work, so the operator is not told.
    assert!(case.bench.alerts().is_empty());
}

/// A person ran its failed jobs again on GitHub.
#[tokio::test]
async fn the_same_run_counts_once_it_passes() {
    let case = Case::failed().await;
    case.ends("success");
    assert!(is_done(&case.after(60).await));
    assert_eq!(case.made().0, 1);
    let comments = case.bench.issues.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["number"], 800);
}

#[tokio::test]
async fn an_issue_closed_without_a_change_starts_the_workflow_again() {
    let case = Case::failed().await;
    case.bench.clock.advance(Duration::hours(5));
    case.close(800).await;
    case.github(|r| r.ends = None);
    let run = case.look().await;
    assert_eq!(run["commit"], json!(case.cut));
    assert_eq!(case.made(), (2, vec![case.cut.clone()]));
    // The one that failed is not taken for it, and it has a limit of its own.
    let run = case.after(1).await;
    assert!(run.get("stop").is_none());
    assert_eq!(
        step(&run, "rehearsal")["url"],
        "https://pages.example/runs/2"
    );
    assert_eq!(case.bench.issues.all().len(), 1);
    // It fails again: that is another issue.
    case.ends("failure");
    case.after(1).await;
    assert_eq!(case.bench.issues.all().len(), 2);
}

#[tokio::test]
async fn a_landing_that_closes_the_issue_is_the_next_cut() {
    let case = Case::failed().await;
    case.fix(4, None).await;
    let fix = case.fix(5, Some(800)).await;
    case.fix(6, None).await;
    case.close(800).await;
    let run = case.look().await;
    assert_eq!(
        (&run["commit"], &run["version"]),
        (&json!(fix), &json!("0.9.42"))
    );
    // Everything is proven from the start.
    assert_ne!(step(&run, "proof")["state"], "done");
    assert!(!has(&run, "sync") && !has(&run, "rehearsal"));
    case.proven().await;
    case.github(|r| r.ends = Some("success"));
    case.look().await;
    case.syncer.pass().await;
    case.look().await;
    assert_eq!(case.made(), (2, vec![case.cut.clone(), fix.clone()]));
    assert!(is_done(&case.after(1).await));
    assert_eq!(case.bench.issues.all().len(), 1);
}

/// The lander has not said yet what a landing after the cut was.
#[tokio::test]
async fn a_closed_issue_waits_for_the_landers_word() {
    let case = Case::failed().await;
    let fix = case.bench.world.land("hgraph", "Fix (#4)", &[]);
    case.close(800).await;
    let run = case.look().await;
    assert_eq!(run["commit"], json!(case.cut));
    assert_eq!(case.made().0, 1);
    // Then it counts as the change.
    let run = case.after(15).await;
    assert_eq!(run["commit"], json!(fix));
}

// --- What can stall ----------------------------------------------------------------------

#[tokio::test]
async fn a_start_whose_answer_is_lost_is_one_start() {
    let case = Case::new().await;
    case.bench.world.push("hgraph", &case.cut);
    case.github(|r| (r.loses, r.ends) = (true, Some("success")));
    case.look().await;
    assert!(is_done(&case.after(1).await));
    assert_eq!(case.made().0, 1);
}

#[tokio::test]
async fn a_start_that_comes_to_nothing_is_made_again() {
    let case = Case::new().await;
    case.bench.world.push("hgraph", &case.cut);
    case.bench
        .settings(&format!("start_wait = \"4m\"\n{GATE}{SYNCS}"));
    case.github(|r| r.drops = true);
    case.look().await;
    case.after(3).await;
    assert_eq!(case.github(|r| r.asked), 1);
    case.github(|r| r.drops = false);
    case.after(1).await;
    assert_eq!(case.github(|r| (r.asked, r.runs.len())), (2, 1));
}

/// Also where that is by the limit of requests.
#[tokio::test]
async fn a_start_that_github_refuses_stops_at_the_limit() {
    for status in [403, 429] {
        let case = Case::new().await;
        case.bench.world.push("hgraph", &case.cut);
        case.github(|r| r.refuses = Some(status));
        let run = case.look().await;
        assert_eq!(step(&run, "rehearsal")["tries"], 1);
        case.after(1).await;
        assert_eq!(case.github(|r| r.asked), 2, "{status}");
        let run = case.after(60).await;
        assert_eq!(run["stop"]["step"], "rehearsal", "{status}");
        let why = run["stop"]["reason"].as_str().unwrap();
        let said = format!("GitHub answered {status}");
        assert!(why.contains(FLOW) && why.contains(&said), "{why}");
        assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
        case.github(|r| r.refuses = None);
        case.again().await;
        case.look().await;
        assert_eq!(case.made().0, 1, "{status}");
    }
}

/// The service came back with a new copy, and all that was before the start is done.
#[tokio::test]
async fn a_new_copy_is_brought_up_before_the_branch_is_pushed() {
    let mut case = Case::new().await;
    case.bench.world.push("hgraph", &case.cut);
    case.bench.world.fails("hgraph", Some("branch"));
    let run = case.look().await;
    assert_eq!(step(&run, "sync")["state"], "done");
    case.bench.world.fails("hgraph", None);
    case.restart();
    case.after(1).await;
    assert_eq!(case.made(), (1, vec![case.cut.clone()]));
}

/// The hub goes away before the stop is written: the limit is still over at the next look.
/// `again` gives a whole new one.
#[tokio::test]
async fn a_limit_that_is_over_stays_over_until_the_stop_is_written() {
    let mut case = Case::started(None).await;
    case.bench
        .settings(&format!("timeout.hgraph = \"20m\"\n{GATE}{SYNCS}"));
    case.after(1).await;
    case.bench.bus.cut(RUN, 0);
    assert!(case.after(19).await.get("stop").is_none());
    case.restart();
    let run = case.after(1).await;
    assert_eq!(run["stop"]["step"], "rehearsal");

    case.bench.clock.advance(Duration::hours(3));
    case.again().await;
    case.look().await;
    case.restart();
    assert!(case.after(19).await.get("stop").is_none());
    let run = case.after(1).await;
    assert_eq!(run["stop"]["step"], "rehearsal");
}

#[tokio::test]
async fn a_workflow_over_its_limit_stops_and_again_gives_a_new_one() {
    let case = Case::started(None).await;
    case.bench
        .settings(&format!("timeout.hgraph = \"20m\"\n{GATE}{SYNCS}"));
    let run = case.after(19).await;
    assert!(run.get("stop").is_none());
    let run = case.after(1).await;
    let why = run["stop"]["reason"].as_str().unwrap();
    assert!(
        why.contains("is not over after 20m") && why.contains("/runs/1"),
        "{why}"
    );
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    assert_eq!(case.bench.causes(), ["stopped"]);

    // The same run is waited for again.
    case.again().await;
    let run = case.after(19).await;
    assert!(run.get("stop").is_none());
    case.ends("success");
    assert!(is_done(&case.after(1).await));
    assert_eq!((case.made().0, case.bench.issues.all().len()), (1, 0));
}

/// A read that fails has the limit of any other read, not that of the workflow.
#[tokio::test]
async fn a_rehearsal_that_cannot_be_read_stops_after_the_reads_limit() {
    let case = Case::started(None).await;
    case.after(1).await;
    case.bench.world.fails("hgraph", Some("rehearsal"));
    case.after(1).await;
    let run = case.after(59).await;
    assert!(run.get("stop").is_none());
    let run = case.after(1).await;
    assert_eq!(run["stop"]["step"], "rehearsal");
    case.bench.world.fails("hgraph", None);
    case.ends("success");
    case.again().await;
    assert!(is_done(&case.look().await));
}

/// The hub goes away after any write, and the unit starts again: nothing is done twice.
#[tokio::test]
async fn a_rehearsal_that_is_cut_off_anywhere_goes_on() {
    let whole = |cut: Option<(&'static str, usize)>| async move {
        let mut case = Case::new().await;
        case.bench.world.push("hgraph", &case.cut);
        case.github(|r| r.ends = Some("failure"));
        let before = case.bench.bus.writes().len();
        if let Some((key, after)) = cut {
            case.bench.bus.cut(key, after);
        }
        for _ in 0..3 {
            case.look().await;
            case.restart();
        }
        // A start whose answer was never written down is waited for, and then found.
        assert_eq!(case.made().0, 1, "{cut:?}");
        case.github(|r| r.ends = Some("success"));
        let fix = case.fix(4, Some(800)).await;
        let msg = async || {
            let mut whole = example("forge/evt.forge.issue.v1.examples/ok/closed.json");
            whole["env"]["about"] = json!({ "repo": "hgraph" });
            whole["body"]["number"] = json!(800);
            let msg = event(&case.bench, 50, whole, "evt.forge.issue.v1");
            case.unit.issue("hgraph", &msg).await
        };
        // The hub gives an event again that was not taken.
        if msg().await.is_err() {
            msg().await.unwrap();
        }
        case.look().await;
        case.look().await;
        assert_eq!(
            case.bench.run("hgraph").await["commit"],
            json!(fix),
            "{cut:?}"
        );
        case.bench.world.push("hgraph", &fix);
        case.proven().await;
        for _ in 0..4 {
            case.look().await;
            case.restart();
        }
        let run = case.bench.run("hgraph").await;
        assert!(is_done(&run), "{cut:?}");
        assert_eq!(case.made(), (2, vec![case.cut.clone(), fix]), "{cut:?}");
        assert_eq!(case.bench.issues.all().len(), 1, "{cut:?}");
        let writes = case.bench.bus.writes().split_off(before);
        [RUN, WAITS].map(|key| writes.iter().filter(|w| w.name == key).count())
    };
    let writes = whole(None).await;
    assert!(writes.iter().all(|n| *n >= 5), "{writes:?}");
    for (key, writes) in [RUN, WAITS].into_iter().zip(writes) {
        for after in 0..writes {
            whole(Some((key, after))).await;
        }
    }
}

#[tokio::test]
async fn overriding_a_failed_rehearsal_names_the_workflow_and_keeps_the_cut() {
    use hgl_ai_release::prepare::Waiver;
    let mut case = Case::failed().await;
    let changed = case
        .unit
        .waive("allow", "hgraph", Waiver::Publish(&case.cut))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed.set_aside, ["rehearsal"]);
    case.restart();
    let run = case.look().await;
    assert_eq!(run["state"], "asked", "{run}");
    assert_eq!(run["question"]["commit"], case.cut);
    assert_eq!(
        run["missing"],
        json!([format!("Rehearsal set aside: {FLOW}")])
    );
    assert_eq!(case.made().0, 1);
}
