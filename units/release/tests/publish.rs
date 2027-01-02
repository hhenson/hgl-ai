//! What a release does once it was let out (hgl-ai#4355): the tag, the dry run on it, the release
//! page and the wait for the workflows, on the kit's hub in memory with a scripted forge and
//! GitHub. Time is the scripted clock's. How the client does each on GitHub is in `github.rs`;
//! what lets a run out is in `approval.rs`, and what comes after the workflows in `outcome.rs`.

use std::collections::BTreeMap;

use chrono::Duration;
use hgl_ai_kit::{Hub, Running, hub::new_id};
use hgl_ai_release::{prepare::Act, run, status};
use serde_json::{Value, json};

#[path = "support/fleet.rs"]
mod fleet;
#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use fleet::{Fleet, answer, hgraph};
use world::{Bench, OnTag, Out, step};

const FLOW: &str = "Build, test, and publish Python distributions";
const RUN: &str = "doc.release.run.hgraph";
const WAITS: &str = "doc.release.waits.hgraph";
const NEXT: &str = "0.9.42";

fn settings(more: &str, approval: &str) -> String {
    format!(
        "status_by = [\"windows-check\"]\n{more}\n[release.prepare.gate]\n\
         hgraph = [\"linux-x86_64\"]\n[release.prepare.approval]\nhgraph = \"{approval}\"\n"
    )
}

/// `hgraph` with 0.9.41 out and one landing since, whose every proof is there. Nothing has
/// looked at them yet. A tag starts its workflow.
struct Case {
    bench: Bench,
    cut: String,
    _services: [Running; 2],
}

impl Case {
    async fn new(approval: &str) -> Self {
        let bench = Bench::new();
        bench.settings(&settings("", approval));
        let forge = bench.adaptor(None).await;
        let (fleet, builder) = Fleet::start(&bench).await;
        let cut = hgraph(&bench, "New (#3)").await;
        bench
            .world
            .out("hgraph", |out| out.starts = Some(("push", FLOW)));
        let run = bench.prepare("hgraph", "ask-1").await;
        assert_eq!(run["commit"], cut);
        fleet.pass_all(&bench, &run).await;
        Self {
            bench,
            cut,
            _services: [forge, builder],
        }
    }

    fn out<T>(&self, with: impl FnOnce(&mut Out) -> T) -> T {
        self.bench.world.out("hgraph", with)
    }

    fn calls(&self) -> Vec<String> {
        self.out(|out| out.calls.clone())
    }

    fn tagged(&self) -> String {
        format!("tag {NEXT} {}", self.cut)
    }

    /// Each look is by a unit that has just started, so every test is one of restarts too.
    async fn look(&self) -> Value {
        look(&self.bench, "hgraph").await
    }

    async fn after(&self, minutes: i64) -> Value {
        self.bench.clock.advance(Duration::minutes(minutes));
        self.look().await
    }

    fn own_writes(&self) -> usize {
        let writes = self.bench.bus.writes();
        writes.iter().filter(|w| w.writer == "release").count()
    }

    /// The owner's answer to the open question.
    async fn answers(&self, with: Value) {
        let run = self.bench.run("hgraph").await;
        let mut body = json!({
            "id": run["question"]["id"], "type": "answer", "user": "owner", "choice": "option",
            "option": "yes",
        });
        for (key, value) in with.as_object().unwrap() {
            body[key] = value.clone();
        }
        let msg = answer(&self.bench, 2, "owner", Some("hgraph"), body);
        self.bench.preparer().answer(&msg).await.unwrap();
    }
}

async fn look(bench: &Bench, repo: &str) -> Value {
    bench.publisher().advance_all().await;
    bench.run(repo).await
}

async fn shown(bench: &Bench) -> String {
    let operator = bench.bus.connect("operator");
    let shown = status::status(&operator, &bench.list, &Ok(Vec::new())).await;
    shown.unwrap().text
}

async fn acts(bench: &Bench, repo: &str, act: Act<'_>) {
    bench.act(&new_id(), repo, act).await;
}

fn has(run: &Value, name: &str) -> bool {
    let steps = run["steps"].as_array().unwrap();
    steps.iter().any(|step| step["name"] == name)
}

fn why(run: &Value) -> &str {
    run["stop"]["reason"].as_str().unwrap()
}

// --- The tag and the workflow that it starts ---------------------------------------------

#[tokio::test]
async fn the_cut_is_tagged_once_and_its_workflow_is_waited_for() {
    let case = Case::new("none").await;
    // The forge's `main` goes on meanwhile: the tag goes on the cut all the same.
    case.bench.world.land("hgraph", "Later (#4)", &[]);
    let run = case.look().await;
    assert_eq!(
        (&run["state"], &run["approval"]),
        (&json!("publishing"), &json!("none"))
    );
    let tag = step(&run, "tag");
    assert_eq!(tag["state"], "done");
    assert!(tag.get("found").is_none());
    let flow = step(&run, "workflow");
    assert_eq!(flow["state"], "open");
    assert_eq!(flow["url"], "https://pages.example/runs/1");
    assert!(flow["until"].is_string());
    assert_eq!(case.calls(), [case.tagged()]);
    let text = shown(&case.bench).await;
    assert!(text.contains("at step workflow, until "), "{text}");
    assert!(!text.contains("stop at"), "{text}");

    // Another look changes nothing, here or there.
    let writes = case.own_writes();
    case.after(1).await;
    assert_eq!(case.own_writes(), writes);

    case.out(|out| out.runs[0].ends = Some("success"));
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "done");
    assert_eq!(run["state"], "publishing");
    // The package index does not have the version yet.
    assert_eq!(step(&run, "check-pypi")["tries"], 1);
    case.out(|out| out.index = index());
    let run = case.after(1).await;
    assert_eq!(run["state"], "published", "{run}");
    assert_eq!(case.calls(), [case.tagged()]);
    // The tag on the forge is last, and nothing is told but that the release is out.
    let tagged = format!("hgraph {NEXT} {}", case.cut);
    assert_eq!(case.bench.world.synced(), [tagged]);
    assert!(case.bench.causes().is_empty());
    let body = released(&case.bench);
    assert_eq!(body["approval"], "none");
    assert!(body.get("answer").is_none());
    let links = body["links"].as_array().unwrap();
    // There is no release page here.
    assert_eq!(links.len(), 5);
    let first = json!({
        "name": "PyPI: hgraph", "url": format!("https://index.example/hgraph/{NEXT}"),
    });
    assert_eq!(links[0], first);
}

/// Each package of `hgraph` with each of its files.
fn index() -> BTreeMap<String, Vec<(String, String)>> {
    let ends = [
        ".tar.gz",
        "-cp312-abi3-manylinux_2_28_x86_64.whl",
        "-cp312-abi3-macosx_26_0_arm64.whl",
        "-cp312-abi3-win_amd64.whl",
    ];
    let packages = ["", "-analytics", "-kafka", "-persistence", "-web"];
    let package = |more: &str| {
        let name = format!("hgraph{more}");
        let file = |end: &str| {
            let file = format!("{}-{NEXT}{end}", name.replace('-', "_"));
            (file.clone(), file)
        };
        (name.clone(), ends.map(file).into())
    };
    packages.map(package).into()
}

/// The one event that says that a release is out.
fn released(bench: &Bench) -> Value {
    let stored = bench.bus.stored().into_iter();
    let mut stored = stored.filter(|m| m.subject == "evt.release.published");
    let body = stored.next().unwrap().decode().unwrap().body;
    assert!(stored.next().is_none());
    body
}

#[tokio::test]
async fn a_package_that_is_not_whole_stops_the_release_at_the_limit() {
    let case = Case::new("none").await;
    case.out(|out| {
        out.ends = vec!["success"];
        out.index = index();
        out.index.get_mut("hgraph-web").unwrap().pop();
    });
    let run = case.look().await;
    assert_eq!(step(&run, "check-pypi")["state"], "open");
    let run = case.after(60).await;
    assert_eq!(run["stop"]["step"], "check-pypi");
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    assert!(why(&run).contains("*win_amd64.whl"), "{}", why(&run));
    assert!(case.bench.world.synced().is_empty());
    case.out(|out| out.index = index());
    acts(&case.bench, "hgraph", Act::Again).await;
    assert_eq!(case.look().await["state"], "published");
}

/// Its checksum is right, and the list does not name it.
#[tokio::test]
async fn a_file_of_a_package_that_nobody_listed_stops_the_release() {
    let case = Case::new("none").await;
    let other = format!("hgraph_web-{NEXT}-cp312-abi3-musllinux_1_2_aarch64.whl");
    case.out(|out| {
        out.ends = vec!["success"];
        out.index = index();
        let files = out.index.get_mut("hgraph-web").unwrap();
        files.push((other.clone(), "x".into()));
    });
    let run = case.look().await;
    assert_eq!(run["stop"]["step"], "check-pypi");
    assert!(why(&run).contains(&other), "{}", why(&run));
    assert!(case.bench.world.synced().is_empty());
}

/// The event has the owner's answer, where there was one.
#[tokio::test]
async fn the_event_of_a_release_has_the_owners_yes() {
    let case = Case::new("owner").await;
    case.out(|out| {
        out.ends = vec!["success"];
        out.index = index();
    });
    let asked = case.look().await;
    case.answers(json!({ "session": "ses-1" })).await;
    let run = case.look().await;
    assert_eq!(run["state"], "published", "{run}");
    let body = released(&case.bench);
    assert_eq!(body["approval"], "owner");
    let answer = json!({
        "id": run["answer"]["id"], "thread": asked["question"]["id"], "at": run["answer"]["at"],
    });
    assert_eq!(body["answer"], answer);
}

/// The hub goes away at any write of the unit: each change on GitHub is made once.
#[tokio::test]
async fn a_run_that_was_stopped_after_any_step_goes_on_and_does_nothing_twice() {
    for key in [RUN, WAITS] {
        for after in 0..10 {
            let case = Case::new("none").await;
            case.out(|out| out.ends = vec!["failure", "success"]);
            case.bench.bus.cut(key, after);
            for _ in 0..8 {
                case.after(1).await;
            }
            let run = case.bench.run("hgraph").await;
            for name in ["tag", "workflow"] {
                assert_eq!(step(&run, name)["state"], "done", "{key} {after} {name}");
            }
            assert!(run.get("stop").is_none(), "{key} {after}");
            let calls = [case.tagged(), "rerun 1".into()];
            assert_eq!(case.calls(), calls, "{key} {after}");
        }
    }
}

/// The unit stopped between the write of `approval` and the tag, and between the tag and the
/// word that it is there.
#[tokio::test]
async fn a_restart_beside_the_tag_makes_no_second_one() {
    let case = Case::new("none").await;
    // It has no way to publish, so it comes to `approval` and no further.
    case.bench.preparer().advance_all().await;
    let run = case.bench.run("hgraph").await;
    assert_eq!(
        (&run["state"], &run["approval"]),
        (&json!("publishing"), &json!("none"))
    );
    assert!(!has(&run, "tag") && case.calls().is_empty());
    case.look().await;
    assert_eq!(case.calls(), [case.tagged()]);

    case.bench
        .change("hgraph", |run| {
            let steps = run["steps"].as_array_mut().unwrap();
            steps.retain(|step| step["name"] != "workflow");
            let tag = steps.iter_mut().find(|step| step["name"] == "tag");
            tag.unwrap()["state"] = json!("open");
        })
        .await;
    let run = case.look().await;
    assert_eq!(step(&run, "tag")["state"], "done");
    // It is the unit's own.
    assert!(step(&run, "tag").get("found").is_none());
    assert_eq!(case.calls(), [case.tagged()]);

    // The answer to the tag is lost.
    let case = Case::new("none").await;
    case.out(|out| out.loses = true);
    let run = case.look().await;
    assert_eq!(step(&run, "tag")["tries"], 1);
    let run = case.after(1).await;
    assert_eq!(step(&run, "tag")["state"], "done");
    assert_eq!(case.calls(), [case.tagged()]);
}

#[tokio::test]
async fn a_tag_at_another_commit_is_never_moved() {
    // It came between the start of the step and the push.
    let case = Case::new("none").await;
    case.out(|out| out.refuses = Some("no route"));
    case.look().await;
    let later = case.bench.world.land("hgraph", "Later (#4)", &[]);
    let at = case.bench.now();
    case.bench.world.publish("hgraph", NEXT, &later, at);
    case.out(|out| out.refuses = None);
    let run = case.after(1).await;
    let ends = format!("hgl-ai release abandon hgraph {NEXT}");
    assert_eq!(run["stop"]["command"], ends);
    assert!(why(&run).contains(&later), "{}", why(&run));
    assert!(case.calls().is_empty());
    acts(&case.bench, "hgraph", Act::Abandon(NEXT)).await;

    // Somebody moved it later.
    let case = Case::new("none").await;
    case.look().await;
    let later = case.bench.world.land("hgraph", "Later (#4)", &[]);
    case.bench.world.move_tag("hgraph", NEXT, &later);
    let run = case.after(1).await;
    assert_eq!(run["stop"]["step"], "workflow");
    assert_eq!(run["stop"]["command"], ends);
    assert_eq!(case.calls(), [case.tagged()]);
}

#[tokio::test]
async fn a_github_that_does_not_answer_is_tried_until_the_limit() {
    let case = Case::new("none").await;
    case.bench.settings(&settings("retry_for = \"2m\"", "none"));
    case.out(|out| out.refuses = Some("no route"));
    let run = case.look().await;
    assert_eq!(step(&run, "tag")["tries"], 1);
    case.after(1).await;
    let run = case.after(1).await;
    assert_eq!(run["stop"]["step"], "tag");
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    assert!(why(&run).contains("no route"), "{}", why(&run));
    case.out(|out| out.refuses = None);
    case.after(1).await;
    assert!(case.calls().is_empty(), "nothing goes on by itself");
    acts(&case.bench, "hgraph", Act::Again).await;
    case.look().await;
    assert_eq!(case.calls(), [case.tagged()]);
}

// --- Only a run that was let out ---------------------------------------------------------

#[tokio::test]
async fn nothing_is_tagged_before_the_owners_own_yes() {
    let case = Case::new("owner").await;
    assert_eq!(case.look().await["state"], "asked");
    for with in [
        json!({ "relayed": true }),
        json!({ "user": "slack:U123" }),
        json!({ "id": "q-00000000", "session": "ses-1" }),
    ] {
        case.answers(with.clone()).await;
        assert_eq!(case.look().await["state"], "asked", "{with}");
    }
    assert!(case.calls().is_empty());
    case.answers(json!({ "session": "ses-1" })).await;
    let run = case.look().await;
    assert_eq!(step(&run, "tag")["state"], "done");
    assert_eq!(case.calls(), [case.tagged()]);
}

/// The tag was made by hand while the owner was asked. The unit accepts what it finds, and
/// changes nothing.
#[tokio::test]
async fn a_tag_that_was_found_is_accepted_and_nothing_is_changed() {
    for ends in ["success", "failure"] {
        let case = Case::new("owner").await;
        assert_eq!(case.look().await["state"], "asked");
        let at = case.bench.now();
        case.bench.world.publish("hgraph", NEXT, &case.cut, at);
        case.out(|out| out.runs.push(on_tag(FLOW, "push", NEXT, &case.cut, ends)));
        let run = case.look().await;
        assert_eq!(run["state"], "publishing", "{ends}");
        assert!(run.get("approval").is_none() && run.get("answer").is_none());
        assert!(run["question"]["withdrawn"].is_object());
        assert_eq!(step(&run, "tag")["found"], true);
        match ends {
            "success" => assert_eq!(step(&run, "workflow")["found"], true),
            _ => {
                assert_eq!(run["stop"]["step"], "workflow");
                assert!(why(&run).contains("hgl-ai#4340"), "{}", why(&run));
            }
        }
        assert!(case.calls().is_empty(), "{ends}");
    }
}

/// The owner said yes, and the tag was made by hand before the unit looked again. The yes lets
/// the unit write only while all that it was given for still holds.
#[tokio::test]
async fn a_yes_lets_a_found_run_write_only_while_every_check_holds() {
    for since in ["nothing", "blocker", "forge tag"] {
        let case = Case::new("owner").await;
        assert_eq!(case.look().await["state"], "asked");
        case.answers(json!({ "session": "ses-1" })).await;
        let world = &case.bench.world;
        world.publish("hgraph", NEXT, &case.cut, case.bench.now());
        let its = on_tag(FLOW, "push", NEXT, &case.cut, "failure");
        case.out(|out| out.runs.push(its));
        match since {
            "blocker" => {
                let row = (
                    "A key is lost".to_owned(),
                    vec!["release-blocker".to_owned()],
                );
                case.bench.board.lock().unwrap().open.insert(700, row);
            }
            "forge tag" => world.forge_tag("hgraph", NEXT),
            _ => {}
        }
        let run = case.look().await;
        assert_eq!(run["state"], "publishing", "{since}");
        assert_eq!(step(&run, "tag")["found"], true, "{since}");
        // To run its failed jobs again is a change on GitHub.
        match since {
            "nothing" => {
                assert_eq!(run["answer"]["choice"], "yes");
                assert_eq!(case.calls(), ["rerun 1"]);
            }
            _ => {
                assert!(run.get("answer").is_none() && run.get("approval").is_none());
                assert_eq!(run["stop"]["step"], "workflow", "{since}");
                assert!(case.calls().is_empty(), "{since}");
            }
        }
    }
}

/// GitHub refused the tag, a blocker came, and somebody made the tag. That the unit had begun to
/// make it is no word on who did.
#[tokio::test]
async fn a_tag_that_the_unit_had_only_begun_is_no_leave_to_write() {
    for blocked in [false, true] {
        let case = Case::new("none").await;
        case.out(|out| out.refuses = Some("no route"));
        let run = case.look().await;
        assert_eq!(step(&run, "tag")["state"], "open");
        let world = &case.bench.world;
        world.publish("hgraph", NEXT, &case.cut, case.bench.now());
        let its = on_tag(FLOW, "push", NEXT, &case.cut, "failure");
        case.out(|out| {
            out.refuses = None;
            out.runs.push(its);
        });
        if blocked {
            let row = (
                "A key is lost".to_owned(),
                vec!["release-blocker".to_owned()],
            );
            case.bench.board.lock().unwrap().open.insert(700, row);
        }
        let run = case.after(1).await;
        assert_eq!(step(&run, "tag")["state"], "done", "{blocked}");
        assert_eq!(run.get("approval").is_none(), blocked);
        // A run that only reads is known by that.
        assert_eq!(step(&run, "tag").get("found").is_some(), blocked);
        assert_eq!(case.calls().is_empty(), blocked);
    }
}

// --- The end of the workflow -------------------------------------------------------------

#[tokio::test]
async fn failed_jobs_run_again_as_often_as_the_setting_says() {
    let case = Case::new("none").await;
    case.out(|out| out.ends = vec!["failure"; 4]);
    case.look().await;
    // Its next attempt fails too, and once is the default.
    let run = case.after(1).await;
    assert_eq!(run["stop"]["step"], "workflow");
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    let ends = format!("hgl-ai release abandon hgraph {NEXT}");
    assert!(why(&run).contains(&ends), "{}", why(&run));
    let calls = [case.tagged(), "rerun 1".into()];
    assert_eq!(case.calls(), calls);
    case.after(1).await;
    assert_eq!(case.calls(), calls);
    assert_eq!(case.bench.causes(), ["stopped"]);

    // The setting is read at each use, and `again` gives new tries.
    let more = settings("reruns = 2", "none");
    case.bench.settings(&more);
    case.out(|out| out.ends = vec!["failure", "success"]);
    acts(&case.bench, "hgraph", Act::Again).await;
    for _ in 0..3 {
        case.after(1).await;
    }
    let run = case.bench.run("hgraph").await;
    assert_eq!(step(&run, "workflow")["state"], "done");
    assert_eq!(case.calls().len(), 4);

    let case = Case::new("none").await;
    case.bench.settings(&settings("reruns = 0", "none"));
    case.out(|out| out.ends = vec!["failure"]);
    let run = case.look().await;
    assert_eq!(run["stop"]["step"], "workflow");
    assert_eq!(case.calls(), [case.tagged()]);
}

#[tokio::test]
async fn a_bad_number_of_new_tries_is_not_taken() {
    let bench = Bench::new();
    let check = || {
        let checks = bench.preparer().checks();
        let check = checks.into_iter().find(|c| c.name == "prepare");
        check.unwrap().detail
    };
    assert!(check().contains("reruns 1"), "{}", check());
    bench.settings("reruns = 11");
    assert!(
        check().contains("reruns is not from 0 to 10"),
        "{}",
        check()
    );
}

/// GitHub took the wish and nothing came of it. It is the same try when it is asked again.
#[tokio::test]
async fn failed_jobs_that_do_not_run_are_asked_for_again() {
    for loses in [false, true] {
        let case = Case::new("none").await;
        case.out(|out| {
            out.ends = vec!["failure", "success"];
            out.drops = true;
        });
        if loses {
            // The tag's own answer is not the one that is lost.
            case.out(|out| out.ends = vec![]);
            case.look().await;
            case.out(|out| {
                (out.runs[0].ends, out.ends) = (Some("failure"), vec!["success"]);
                out.loses = true;
            });
        }
        case.after(1).await;
        case.after(5).await;
        let once = [case.tagged(), "rerun 1".into()];
        assert_eq!(case.calls(), once, "{loses}");
        case.after(6).await;
        let run = case.after(1).await;
        assert_eq!(step(&run, "workflow")["state"], "done", "{loses}");
        assert_eq!(case.calls().len(), 3, "{loses}");
    }
}

/// GitHub can be read all the while and refuses the wish: the limit counts from the first refusal.
#[tokio::test]
async fn a_refusal_to_run_failed_jobs_again_comes_to_its_limit() {
    let case = Case::new("none").await;
    case.bench.settings(&settings("retry_for = \"3m\"", "none"));
    case.look().await;
    case.out(|out| {
        (out.runs[0].ends, out.refuses) = (Some("failure"), Some("no more today"));
    });
    for _ in 0..3 {
        assert!(case.after(1).await.get("stop").is_none());
    }
    // GitHub would take it by now, and the limit is past all the same.
    case.out(|out| out.refuses = None);
    let run = case.after(60).await;
    assert_eq!(run["stop"]["step"], "workflow");
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    assert!(why(&run).contains("no more today"), "{}", why(&run));
    assert_eq!(case.calls(), [case.tagged()]);
    // Each refusal was the same try, so it is still there.
    case.out(|out| out.ends = vec!["success"]);
    acts(&case.bench, "hgraph", Act::Again).await;
    case.look().await;
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "done");
    assert_eq!(case.calls(), [case.tagged(), "rerun 1".into()]);
}

/// A look can last. What GitHub refuses counts from when it did, and nothing is asked past the limit.
#[tokio::test]
async fn a_slow_look_asks_nothing_past_the_limit_of_a_refusal() {
    let case = Case::new("none").await;
    case.bench.settings(&settings("retry_for = \"3m\"", "none"));
    case.look().await;
    let slow = || Some((case.bench.clock.clone(), Duration::minutes(5)));
    case.out(|out| {
        (out.runs[0].ends, out.refuses) = (Some("failure"), Some("no more today"));
        out.slow = slow();
    });
    case.after(1).await;
    assert!(case.after(2).await.get("stop").is_none());
    // It begins before the limit and is over after it.
    case.out(|out| (out.refuses, out.slow) = (None, slow()));
    let run = case.look().await;
    assert!(why(&run).contains("no more today"), "{}", why(&run));
    assert_eq!(case.calls(), [case.tagged()]);
}

/// The look is over in time, and what comes before the request itself is not.
#[tokio::test]
async fn a_slow_request_is_not_sent_past_the_limit_of_a_refusal() {
    let case = Case::new("none").await;
    case.bench.settings(&settings("retry_for = \"3m\"", "none"));
    case.look().await;
    case.out(|out| {
        (out.runs[0].ends, out.refuses) = (Some("failure"), Some("no more today"));
    });
    case.after(1).await;
    let slow = (case.bench.clock.clone(), Duration::minutes(5));
    case.out(|out| (out.refuses, out.slow_ask) = (None, Some(slow)));
    let run = case.after(1).await;
    assert!(why(&run).contains("no more today"), "{}", why(&run));
    assert_eq!(case.calls(), [case.tagged()]);
}

/// GitHub refused to run the failed jobs again, and then does not show the run.
#[tokio::test]
async fn a_refused_run_that_is_gone_stops_at_the_limit_of_the_refusal() {
    let case = Case::new("none").await;
    case.bench.settings(&settings("retry_for = \"3m\"", "none"));
    case.look().await;
    case.out(|out| {
        (out.runs[0].ends, out.refuses) = (Some("failure"), Some("no more today"));
    });
    case.after(1).await;
    case.out(|out| out.runs.clear());
    for _ in 0..2 {
        case.bench.clock.advance(Duration::minutes(1));
        let next = case.bench.publisher().advance_all().await;
        assert!(next > case.bench.now());
    }
    assert!(case.look().await.get("stop").is_none());
    let run = case.after(1).await;
    assert!(why(&run).contains("no more today"), "{}", why(&run));
}

/// The first look after `again` cannot read GitHub. The new tries are not lost by that.
#[tokio::test]
async fn again_gives_new_tries_also_where_the_next_read_fails() {
    let case = Case::new("none").await;
    case.out(|out| out.ends = vec!["failure"; 2]);
    case.look().await;
    assert_eq!(case.after(1).await["stop"]["step"], "workflow");
    acts(&case.bench, "hgraph", Act::Again).await;
    case.bench.world.down(Some("no route"));
    let run = case.look().await;
    assert_eq!(step(&run, "workflow")["tries"], 1);
    case.bench.world.down(None);
    case.out(|out| out.ends = vec!["success"]);
    case.after(1).await;
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "done");
    assert_eq!(case.calls().len(), 3);
}

/// It passed, and the hub went away before the run had that. Its jobs were run again since.
#[tokio::test]
async fn a_pass_is_read_again_until_the_step_is_done() {
    let case = Case::new("none").await;
    case.look().await;
    case.out(|out| out.runs[0].ends = Some("success"));
    case.bench.bus.cut(RUN, 0);
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "open");
    let waits = case.bench.unit().doc_get(WAITS).await.unwrap().unwrap();
    assert_eq!(waits.value["awaited"][0]["passed"], true);
    // It is gone, and what was known of it is no pass.
    let its = case.out(|out| out.runs.remove(0));
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "open");
    case.out(|out| out.runs.push(its));
    case.out(|out| (out.runs[0].attempt, out.runs[0].ends) = (2, None));
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "open");
    case.out(|out| out.runs[0].ends = Some("success"));
    let run = case.after(1).await;
    assert_eq!(step(&run, "workflow")["state"], "done");
}

#[tokio::test]
async fn a_workflow_that_does_not_start_or_end_stops_the_run() {
    let case = Case::new("none").await;
    case.out(|out| out.starts = None);
    case.look().await;
    let run = case.after(9).await;
    assert!(run.get("stop").is_none());
    let run = case.after(1).await;
    assert!(
        why(&run).contains("GitHub shows no run of it"),
        "{}",
        why(&run)
    );
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    // It comes late, and is taken from there.
    case.out(|out| {
        out.runs
            .push(on_tag(FLOW, "push", NEXT, &case.cut, "success"))
    });
    acts(&case.bench, "hgraph", Act::Again).await;
    assert_eq!(step(&case.look().await, "workflow")["state"], "done");

    let case = Case::new("none").await;
    case.look().await;
    let run = case.after(179).await;
    assert!(run.get("stop").is_none());
    let run = case.after(1).await;
    assert!(
        why(&run).contains("is not over after 180m"),
        "{}",
        why(&run)
    );
    // `again` waits for as long once more.
    acts(&case.bench, "hgraph", Act::Again).await;
    let run = case.after(179).await;
    assert_eq!(step(&run, "workflow")["state"], "open");
    assert_eq!(case.calls(), [case.tagged()]);
}

/// Of another workflow, event, tag or commit is not it.
#[tokio::test]
async fn only_the_workflows_own_run_for_the_tag_counts() {
    let case = Case::new("none").await;
    case.out(|out| out.starts = None);
    let other = "f".repeat(40);
    case.out(|out| {
        for (flow, event, tag, commit) in [
            ("CI", "push", NEXT, &case.cut),
            (FLOW, "workflow_dispatch", NEXT, &case.cut),
            (FLOW, "push", "0.9.41", &case.cut),
            (FLOW, "push", NEXT, &other),
        ] {
            out.runs.push(on_tag(flow, event, tag, commit, "success"));
        }
    });
    let run = case.look().await;
    assert_eq!(step(&run, "workflow")["state"], "open");
    assert!(step(&run, "workflow").get("url").is_none());
}

fn on_tag(flow: &str, event: &'static str, tag: &str, commit: &str, ends: &'static str) -> OnTag {
    OnTag {
        workflow: flow.into(),
        event,
        tag: tag.into(),
        commit: commit.into(),
        attempt: 1,
        ends: Some(ends),
    }
}

// --- The plugin: a dry run on the tag, and the release page ------------------------------

const PLUGIN: &str = "hgl_jetbrains_plugin";
const MARKET: &str = "Marketplace release";
const FIRST: &str = "2026.12.12";
const NOTE: &str = "## 2026.12.12\n\nA note.\n";

/// The plugin with its tag on GitHub, whose run was let out by `approval`, or by nobody.
async fn plugin(approval: Option<&str>) -> (Bench, String) {
    let bench = Bench::new();
    let cut = bench.world.land(PLUGIN, "New (#3)", &[]);
    bench.world.publish(PLUGIN, FIRST, &cut, bench.now());
    bench
        .world
        .out(PLUGIN, |out| out.starts = Some(("release", MARKET)));
    let mut doc = json!({
        "repo": PLUGIN, "id": "ask-1", "state": "publishing", "started_at": "20261224T050000Z",
        "version": FIRST, "commit": cut, "note": NOTE,
        "steps": [{ "name": "tag", "state": "done", "at": "20261224T060000Z" }],
    });
    match approval {
        Some(approval) => doc["approval"] = json!(approval),
        None => doc["steps"][0]["found"] = json!(true),
    }
    let key = run::key(PLUGIN).unwrap();
    bench.unit().doc_create(&key, doc).await.unwrap();
    (bench, cut)
}

#[tokio::test]
async fn the_plugin_has_its_dry_run_before_its_release_page() {
    let (bench, cut) = plugin(Some("none")).await;
    let calls = || bench.world.out(PLUGIN, |out| out.calls.clone());
    let ends = |at: usize| {
        bench
            .world
            .out(PLUGIN, |out| out.runs[at].ends = Some("success"));
        bench.clock.advance(Duration::minutes(1));
    };
    let start = format!("start {MARKET}");
    let run = look(&bench, PLUGIN).await;
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    assert!(!has(&run, "github-release"));
    look(&bench, PLUGIN).await;
    assert_eq!(calls(), std::slice::from_ref(&start));

    ends(0);
    let run = look(&bench, PLUGIN).await;
    for name in ["rehearsal", "github-release"] {
        assert_eq!(step(&run, name)["state"], "done", "{name}");
    }
    assert_eq!(step(&run, "workflow")["state"], "open");
    let made = [start, format!("page {FIRST}")];
    assert_eq!(calls(), made);
    let page = bench.world.out(PLUGIN, |out| out.pages[FIRST].clone());
    assert_eq!(page, (cut, FIRST.to_owned(), NOTE.to_owned()));

    // The dry run is not taken for the one that publishes.
    ends(1);
    let run = look(&bench, PLUGIN).await;
    assert_eq!(step(&run, "workflow")["state"], "done");
    assert_eq!(
        step(&run, "workflow")["url"],
        "https://pages.example/runs/2"
    );
    assert_eq!(calls(), made);
}

/// After `again` GitHub shows an older attempt, which passed. It is no pass of the newer one. Where
/// the run is gone, another is started.
#[tokio::test]
async fn again_takes_no_older_attempt_and_starts_anew_where_the_run_is_gone() {
    let (bench, _) = plugin(Some("none")).await;
    let out = |with: &mut dyn FnMut(&mut Out)| bench.world.out(PLUGIN, with);
    let calls = || bench.world.out(PLUGIN, |out| out.calls.clone());
    let after = async || {
        bench.clock.advance(Duration::minutes(1));
        look(&bench, PLUGIN).await
    };
    out(&mut |out| out.ends = vec!["failure"; 2]);
    for _ in 0..2 {
        after().await;
    }
    assert_eq!(after().await["stop"]["step"], "rehearsal");
    let start = format!("start {MARKET}");
    let made = [start.clone(), "rerun 1".to_owned()];
    assert_eq!(calls(), made);

    out(&mut |out| (out.runs[0].attempt, out.runs[0].ends) = (1, Some("success")));
    acts(&bench, PLUGIN, Act::Again).await;
    for _ in 0..2 {
        let run = after().await;
        assert_eq!(step(&run, "rehearsal")["state"], "open");
        assert!(!has(&run, "github-release"));
    }
    assert_eq!(calls(), made);

    // The list lacks it, and GitHub has it.
    out(&mut |out| out.runs[0].tag = "hidden".into());
    assert_eq!(step(&after().await, "rehearsal")["state"], "open");
    assert_eq!(calls(), made);

    // It is gone, and the one in its place does not show yet.
    out(&mut |out| {
        out.runs[0].tag = FIRST.into();
        out.deleted.insert(1);
        out.drops = true;
    });
    after().await;
    let mut made = [&made[..], std::slice::from_ref(&start)].concat();
    assert_eq!(calls(), made);
    // The old one comes back, and passed. It was given up.
    out(&mut |out| {
        out.deleted.clear();
        (out.runs[0].attempt, out.runs[0].ends) = (2, Some("success"));
    });
    let run = after().await;
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    assert!(!has(&run, "github-release"));
    assert_eq!(calls(), made);

    bench.clock.advance(Duration::minutes(10));
    out(&mut |out| out.ends = vec!["success"]);
    after().await;
    made.push(start);
    assert_eq!(calls(), made);
    let run = after().await;
    assert_eq!(step(&run, "rehearsal")["state"], "done");
    assert_eq!(step(&run, "github-release")["state"], "done");
}

#[tokio::test]
async fn the_plugins_release_goes_on_from_any_write() {
    let key = run::key(PLUGIN).unwrap();
    let waits = key.replace("release.run", "release.waits");
    for key in [key, waits] {
        for after in 0..9 {
            let (bench, _) = plugin(Some("none")).await;
            bench
                .world
                .out(PLUGIN, |out| out.ends = vec!["success", "success"]);
            bench.bus.cut(&key, after);
            for _ in 0..8 {
                look(&bench, PLUGIN).await;
                bench.clock.advance(Duration::minutes(1));
            }
            let run = bench.run(PLUGIN).await;
            assert_eq!(step(&run, "workflow")["state"], "done", "{key} {after}");
            let calls = bench.world.out(PLUGIN, |out| out.calls.clone());
            let made = [format!("start {MARKET}"), format!("page {FIRST}")];
            assert_eq!(calls, made, "{key} {after}");
        }
    }
}

/// A tag with no yes and no `approval`: the unit reads each step, creates no release page and
/// starts no workflow. The owner's own command does, and the run goes on from what is there.
#[tokio::test]
async fn a_run_that_nobody_let_out_makes_no_release_page() {
    let (bench, cut) = plugin(None).await;
    let out = |with: &mut dyn FnMut(&mut Out)| bench.world.out(PLUGIN, with);
    let stops = async |at: &str| {
        let run = look(&bench, PLUGIN).await;
        assert_eq!(run["stop"]["step"], at);
        let again = format!("hgl-ai release again {PLUGIN}");
        assert_eq!(run["stop"]["command"], again);
        assert!(why(&run).contains("hgl-ai#4340"), "{}", why(&run));
        assert!(bench.world.out(PLUGIN, |out| out.calls.is_empty()));
    };
    let by_hand = |event| on_tag(MARKET, event, FIRST, &cut, "success");
    stops("rehearsal").await;
    out(&mut |out| out.runs.push(by_hand("workflow_dispatch")));
    acts(&bench, PLUGIN, Act::Again).await;
    stops("github-release").await;
    out(&mut |out| {
        let page = (cut.clone(), "By hand".to_owned(), String::new());
        out.pages.insert(FIRST.into(), page);
        out.runs.push(by_hand("release"));
    });
    acts(&bench, PLUGIN, Act::Again).await;
    let run = look(&bench, PLUGIN).await;
    assert_eq!(step(&run, "github-release")["state"], "done");
    assert_eq!(step(&run, "workflow")["found"], true);
    assert!(bench.world.out(PLUGIN, |out| out.calls.is_empty()));
}

#[tokio::test]
async fn a_release_page_for_another_commit_stops_the_run() {
    let (bench, cut) = plugin(Some("none")).await;
    bench.world.out(PLUGIN, |out| {
        out.runs
            .push(on_tag(MARKET, "workflow_dispatch", FIRST, &cut, "success"));
        let page = ("f".repeat(40), FIRST.to_owned(), String::new());
        out.pages.insert(FIRST.into(), page);
    });
    let run = look(&bench, PLUGIN).await;
    assert_eq!(step(&run, "rehearsal")["found"], true);
    assert_eq!(run["stop"]["step"], "github-release");
    assert_eq!(
        run["stop"]["command"],
        format!("hgl-ai release again {PLUGIN}")
    );
    assert!(bench.world.out(PLUGIN, |out| out.calls.is_empty()));
}

#[tokio::test]
async fn settle_names_only_the_stopped_check_and_survives_redelivery() {
    use hgl_ai_release::way;

    let case = Case::new("owner").await;
    case.out(|out| out.ends = vec!["success"]);
    assert_eq!(case.look().await["state"], "asked");
    let operator = case.bench.bus.connect("operator");
    let service = case.bench.start().await;
    let order = |step, run, id| {
        way::parse(&[
            "settle",
            "hgraph",
            step,
            "--run",
            run,
            "--reason",
            "unavailable",
            "--id",
            id,
        ])
        .unwrap()
    };
    let early = order("check-pypi", "ask-1", "early");
    assert!(way::send(&operator, &early).await.is_err());
    service.stop().await.unwrap();
    case.answers(json!({"session":"ses-1"})).await;
    case.look().await;
    let stopped = case.after(60).await;
    assert_eq!(stopped["stop"]["step"], "check-pypi", "{stopped}");
    let service = case.bench.start().await;
    for bad in [
        order("check-pypi", "old", "stale"),
        order("check-other", "ask-1", "wrong"),
    ] {
        assert!(way::send(&operator, &bad).await.is_err());
    }
    let settle = order("check-pypi", "ask-1", "settle-1");
    way::send(&operator, &settle).await.unwrap();
    service.stop().await.unwrap();
    let run = case.look().await;
    assert_eq!(run["state"], "published", "{run}");
    assert_eq!(run["answer"], stopped["answer"]);
    assert_eq!(step(&run, "tag"), step(&stopped, "tag"));
    let service = case.bench.start().await;
    way::send(&operator, &settle).await.unwrap();
    service.stop().await.unwrap();
    assert_eq!(
        released(&case.bench)["set_aside"],
        json!([{"step":"check-pypi","override":"settle-1"}])
    );
}

#[tokio::test]
async fn a_tag_failure_before_a_check_cannot_be_settled() {
    use hgl_ai_release::prepare::Waiver;
    for moved in [true, false] {
        let case = Case::new("none").await;
        case.out(|out| out.ends = vec!["success"]);
        case.look().await;
        if moved {
            let later = case.bench.world.land("hgraph", "Later (#4)", &[]);
            case.bench.world.move_tag("hgraph", NEXT, &later);
        } else {
            case.out(|out| out.tag_goes = Some(0));
            case.look().await;
        }
        let run = case.after(60).await;
        assert_eq!(run["stop"]["step"], "verify-tag", "{run}");
        assert!(!shown(&case.bench).await.contains("override settle"));
        let request = Waiver::Settle {
            step: "check-pypi",
            run: Some("ask-1"),
        };
        assert!(
            case.bench
                .preparer()
                .waive("skip", "hgraph", request)
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(case.bench.run("hgraph").await, run);
        case.out(|out| out.tag_goes = None);
        case.bench.world.move_tag("hgraph", NEXT, &case.cut);
        acts(&case.bench, "hgraph", Act::Again).await;
        let checked = case.look().await;
        assert_eq!(checked["stop"]["step"], "check-pypi", "{checked}");
        assert!(shown(&case.bench).await.contains("override settle"));
    }
}

#[tokio::test]
async fn a_branch_waiver_cannot_skip_the_dry_run_on_a_tag_after_restart() {
    use hgl_ai_release::{list::Rehearsal, prepare::Waiver};
    let mut case = Case::new("none").await;
    case.bench.world.rehearsals("hgraph", |r| {
        r.there = false;
        r.ends = None;
    });
    let run = case.look().await;
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    let change = case
        .bench
        .preparer()
        .waive("allow", "hgraph", Waiver::Publish(&case.cut))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.set_aside, ["rehearsal"]);
    let list = std::sync::Arc::get_mut(&mut case.bench.list).unwrap();
    list.releases
        .iter_mut()
        .find(|r| r.repo == "hgraph")
        .unwrap()
        .rehearsal = Rehearsal::Tag;
    assert_eq!(case.look().await["state"], "asked");
    case.answers(json!({"session":"ses-1"})).await;
    let run = case.look().await;
    assert_eq!(step(&run, "rehearsal")["state"], "open", "{run}");
    assert_eq!(case.calls(), [case.tagged(), format!("start {FLOW}")]);
    assert!(!has(&run, "workflow"));
}

/// The branch's rehearsal passed, and the list asks for one on the tag before the owner's yes.
#[tokio::test]
async fn a_rehearsal_on_the_branch_is_none_on_the_tag_after_restart() {
    use hgl_ai_release::list::Rehearsal;
    let mut case = Case::new("owner").await;
    let asked = case.look().await;
    assert_eq!(asked["state"], "asked", "{asked}");
    assert_eq!(step(&asked, "rehearsal")["state"], "done");
    let list = std::sync::Arc::get_mut(&mut case.bench.list).unwrap();
    let entry = list.releases.iter_mut().find(|r| r.repo == "hgraph");
    entry.unwrap().rehearsal = Rehearsal::Tag;
    // The question names the rehearsal no more, so it is asked anew.
    let anew = case.look().await;
    assert_eq!(anew["state"], "asked", "{anew}");
    assert_ne!(anew["question"]["id"], asked["question"]["id"]);
    case.answers(json!({"session":"ses-1"})).await;
    let run = case.look().await;
    assert_eq!(step(&run, "tag")["state"], "done", "{run}");
    assert_eq!(step(&run, "rehearsal")["state"], "open", "{run}");
    assert!(!has(&run, "workflow"), "{run}");
    let made = [case.tagged(), format!("start {FLOW}")];
    assert_eq!(case.calls(), made);

    // The tag's own pass counts, also after a restart, and is asked for once.
    case.out(|out| {
        let dry = out.runs.iter_mut().find(|r| r.event == "workflow_dispatch");
        dry.unwrap().ends = Some("success");
    });
    for _ in 0..2 {
        let run = case.after(1).await;
        assert_eq!(step(&run, "rehearsal")["state"], "done", "{run}");
        assert_eq!(step(&run, "workflow")["state"], "open", "{run}");
        assert_eq!(case.calls(), made);
    }
}

/// The list asks for the dry run on the tag while the run is stopped at a check.
#[tokio::test]
async fn a_check_is_not_settled_while_the_tag_has_no_rehearsal_of_its_own() {
    use hgl_ai_release::{list::Rehearsal, prepare::Waiver};
    let mut case = Case::new("none").await;
    case.out(|out| out.ends = vec!["success"]);
    case.look().await;
    let run = case.after(60).await;
    assert_eq!(run["stop"]["step"], "check-pypi", "{run}");
    assert!(shown(&case.bench).await.contains("override settle"));
    let list = std::sync::Arc::get_mut(&mut case.bench.list).unwrap();
    let entry = list.releases.iter_mut().find(|r| r.repo == "hgraph");
    entry.unwrap().rehearsal = Rehearsal::Tag;
    assert!(!shown(&case.bench).await.contains("override settle"));
    let request = Waiver::Settle {
        step: "check-pypi",
        run: Some("ask-1"),
    };
    let preparer = case.bench.preparer();
    let settled = preparer.waive("skip", "hgraph", request).await.unwrap();
    assert!(settled.is_err());
    assert_eq!(case.bench.run("hgraph").await, run);
}

/// The dry run on the tag passed for the one workflow, and then the list names a second.
#[tokio::test]
async fn a_workflow_that_the_list_adds_has_its_own_dry_run_on_the_tag() {
    use hgl_ai_release::{
        list::{How, Rehearsal},
        prepare::Waiver,
    };
    const ADDED: &str = "Added";
    let mut case = Case::new("none").await;
    let entry = |case: &mut Case, with: &dyn Fn(&mut hgl_ai_release::list::Entry)| {
        let list = std::sync::Arc::get_mut(&mut case.bench.list).unwrap();
        with(
            list.releases
                .iter_mut()
                .find(|r| r.repo == "hgraph")
                .unwrap(),
        );
    };
    entry(&mut case, &|r| r.rehearsal = Rehearsal::Tag);
    // The tag starts the one that publishes, and the unit starts the dry run.
    case.out(|out| out.ends = vec!["success"; 2]);
    for _ in 0..2 {
        case.after(1).await;
    }
    let run = case.after(60).await;
    assert_eq!(run["stop"]["step"], "check-pypi", "{run}");
    assert_eq!(step(&run, "rehearsal")["state"], "done");
    assert!(shown(&case.bench).await.contains("override settle"));
    let made = case.calls();

    entry(&mut case, &|r| match &mut r.how {
        How::Sources(release) => release.trigger.workflows.push(ADDED.into()),
        How::Adapter(_) => panic!("hgraph has its sources"),
    });
    assert!(!shown(&case.bench).await.contains("override settle"));
    let request = Waiver::Settle {
        step: "check-pypi",
        run: Some("ask-1"),
    };
    let preparer = case.bench.preparer();
    let settled = preparer.waive("skip", "hgraph", request).await.unwrap();
    assert!(settled.is_err());
    acts(&case.bench, "hgraph", Act::Again).await;
    let run = case.look().await;
    assert_eq!(step(&run, "rehearsal")["state"], "open", "{run}");
    // The first one's pass stands.
    assert_eq!(
        case.calls(),
        [made, vec![format!("start {ADDED}")]].concat()
    );
}

#[tokio::test]
async fn a_cleared_blocker_still_names_the_waiver_on_the_question_and_event() {
    cleared_blocker(true).await;
}

#[tokio::test]
async fn a_blocker_gone_without_an_event_needs_a_fresh_yes_after_the_landing_wait() {
    cleared_blocker(false).await;
}

async fn cleared_blocker(with_event: bool) {
    use hgl_ai_release::prepare::Waiver;
    let case = Case::new("none").await;
    case.bench.board.lock().unwrap().open.insert(
        793,
        ("Holds the release".into(), vec!["release-blocker".into()]),
    );
    case.look().await;
    let change = case
        .bench
        .preparer()
        .waive("allow", "hgraph", Waiver::Publish(&case.cut))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.set_aside, ["blockers"]);
    let asked = case.look().await;
    assert_eq!(asked["state"], "asked");
    case.bench.board.lock().unwrap().open.clear();
    assert!(asked["missing"].to_string().contains("hgraph#793"));
    let missing = if with_event {
        let mut closed = fleet::example("forge/evt.forge.issue.v1.examples/ok/closed.json");
        closed["env"]["about"] = json!({"repo":"hgraph"});
        closed["body"]["number"] = json!(793);
        let msg = fleet::event(&case.bench, 2, closed, "evt.forge.issue.v1");
        case.bench.preparer().issue("hgraph", &msg).await.unwrap();
        json!(["Blockers were set aside by override."])
    } else {
        let waiting = case.look().await;
        assert_eq!(waiting["state"], "preparing");
        assert_eq!(step(&waiting, "blockers")["state"], "open");
        let wait = case.bench.preparer().figures().landed_wait;
        case.bench.clock.advance(wait + Duration::seconds(1));
        json!(["Step previously set aside: blockers"])
    };
    let updated = case.look().await;
    assert_eq!(updated["state"], "asked", "{updated}");
    assert_eq!(updated["commit"], case.cut);
    assert_ne!(updated["question"]["id"], asked["question"]["id"]);
    assert_eq!(updated["missing"], missing);
    if !with_event {
        assert_eq!(step(&updated, "blockers")["state"], "done");
    }
    let question = case
        .bench
        .bus
        .stored()
        .into_iter()
        .rev()
        .find(|m| m.subject == "evt.release.question")
        .unwrap()
        .decode()
        .unwrap()
        .body;
    let release = &question["release"];
    assert_eq!(release["known_bugs"], json!([]));
    assert_eq!(release["missing"], missing);
    assert_eq!(release["override"], "allow");
    assert!(case.calls().is_empty());
    case.answers(json!({"session":"ses-1"})).await;
    case.out(|out| {
        out.ends = vec!["success"];
        out.index = index();
    });
    assert_eq!(case.look().await["state"], "published");
    let event = released(&case.bench);
    assert_eq!(event["missing"], missing);
    assert_eq!(event["override"], "allow");
    assert!(event["answer"].is_object());
}
