//! The setting `approval`, the recheck, and the question to the owner where one is needed
//! (hgl-ai#4354; the design on hgl-ai#4341, sections 3, 6 and 7). Time is the scripted
//! clock's, and nothing here sleeps or starts a program.

use std::{
    cell::{Cell, RefCell},
    fs,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::Duration;
use futures::{FutureExt as _, StreamExt as _};
use hgl_ai_kit::{
    Draft, Hub, Message, Running, Time,
    hub::{About, memory::Gate, new_id},
    way::Level,
};
use hgl_ai_release::{
    figures::Live,
    installed::Installed,
    prepare::{Act, Asked, Preparer, Started},
    revoked::Rules,
    schema, service,
    sources::{Github, Opened, Tagged, WorkflowRun},
    status,
};
use serde_json::{Value, json};

#[path = "support/fleet.rs"]
mod fleet;
#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use fleet::{Fleet, answer, event, example, head, hgraph, landed, receipt};
use world::{Bench, World, step};

const BASE_SETTINGS: &str = "status_by = [\"windows-check\"]\n\
     [release.prepare.gate]\nhgraph = [\"linux-x86_64\"]\n";
const RUN: &str = "doc.release.run.hgraph";
const WAITS: &str = "doc.release.waits.hgraph";

fn settings_for(approval: Option<&str>) -> String {
    match approval {
        Some(mode) => format!("{BASE_SETTINGS}[release.prepare.approval]\nhgraph = \"{mode}\"\n"),
        None => BASE_SETTINGS.to_owned(),
    }
}

/// `hgraph` with 0.9.41 out and one reviewed landing `#3` since, whose rehearsal on GitHub
/// already passed.
struct Case {
    bench: Bench,
    fleet: Fleet,
    seq: Cell<u64>,
    first: String,
    _services: [Running; 3],
}

impl Case {
    async fn new(approval: Option<&str>) -> Self {
        let bench = Bench::new();
        bench.settings(&settings_for(approval));
        let forge = bench.adaptor(None).await;
        let (fleet, builder) = Fleet::start(&bench).await;
        let coordinator = bench.coordinator().await;
        let first = hgraph(&bench, "Keep the order (#3)").await;
        Self {
            bench,
            fleet,
            seq: Cell::new(1),
            first,
            _services: [forge, builder, coordinator],
        }
    }

    fn set_approval(&self, mode: Option<&str>) {
        self.bench.settings(&settings_for(mode));
    }

    fn event(&self, whole: Value, kind: &str) -> Message {
        self.seq.set(self.seq.get() + 1);
        event(&self.bench, self.seq.get(), whole, kind)
    }

    async fn landed(&self, pr: u64, commit: &str, issue: Option<u64>) {
        let msg = self.event(landed(pr, commit, issue), "evt.lander.landed.v1");
        self.bench.preparer().landed(&msg).await.unwrap();
    }

    async fn fix(&self, pr: u64, issue: Option<u64>) -> String {
        let commit = self
            .bench
            .world
            .land("hgraph", &format!("Fix (#{pr})"), &[]);
        self.landed(pr, &commit, issue).await;
        commit
    }

    fn windows(&self, commit: &str, state: &str, by: &str) {
        fleet::windows(&self.bench, commit, state, by);
    }

    fn open_issue(&self, number: u64, title: &str, labels: &[&str]) {
        let labels = labels.iter().map(|l| (*l).to_owned()).collect();
        self.bench
            .board
            .lock()
            .unwrap()
            .open
            .insert(number, (title.to_owned(), labels));
    }

    fn remove_issue(&self, number: u64) {
        self.bench.board.lock().unwrap().open.remove(&number);
    }

    async fn issue_event(&self, kind: &str, number: u64, title: Option<&str>, labels: &[&str]) {
        let path = match kind {
            "issue-closed" => "forge/evt.forge.issue.v1.examples/ok/closed.json",
            "issue-labelled" => "forge/evt.forge.issue.v1.examples/ok/labelled.json",
            "issue-edited" => "forge/evt.forge.issue.v1.examples/ok/edited.json",
            _ => "forge/evt.forge.issue.v1.examples/ok/opened.json",
        };
        let mut whole = example(path);
        whole["env"]["about"] = json!({ "repo": "hgraph" });
        whole["body"]["number"] = json!(number);
        if let Some(title) = title {
            whole["body"]["title"] = json!(title);
        }
        if kind == "issue-labelled" {
            whole["body"]["names"] = json!(labels);
        }
        let msg = self.event(whole, "evt.forge.issue.v1");
        self.bench.preparer().issue("hgraph", &msg).await.unwrap();
    }

    async fn prepare(&self) -> Value {
        self.bench.prepare("hgraph", "ask-1").await
    }

    async fn look(&self) -> Value {
        self.bench.preparer().advance_all().await;
        self.bench.run("hgraph").await
    }

    /// Pass all proofs (Linux, macOS, Windows) at the run's current commit, then advance.
    async fn all_pass(&self) -> Value {
        let run = self.bench.run("hgraph").await;
        self.fleet.pass_all(&self.bench, &run).await;
        self.look().await
    }

    /// Every `evt.release.question` published on the hub: `(id, ask_thread, body)`.
    fn questions(&self) -> Vec<(String, String, Value)> {
        self.bench
            .bus
            .stored()
            .into_iter()
            .filter(|m| m.subject == "evt.release.question")
            .map(|m| {
                let m = m.decode().unwrap();
                assert!(
                    schema::accepts("evt.release.question.v1", &m.body),
                    "{}",
                    m.body
                );
                let ask = m.env.about.unwrap().ask.unwrap();
                (m.env.id, ask, m.body)
            })
            .collect()
    }

    /// Deliver an `evt.owner.answer` directly to `Preparer::answer`.
    async fn answer_raw(&self, sender: &str, repo: Option<&str>, body: Value) {
        self.seq.set(self.seq.get() + 1);
        let msg = answer(&self.bench, self.seq.get(), sender, repo, body);
        self.bench.preparer().answer(&msg).await.unwrap();
    }

    /// A valid owner `yes` from the page, in a passkey session.
    async fn say_yes(&self, qid: &str) {
        let body = json!({
            "id": qid,
            "type": "answer",
            "user": "github:owner-login",
            "handle": "owner-a",
            "choice": "option",
            "option": "yes",
            "session": "ses-passkey-1",
        });
        assert!(schema::accepts("evt.owner.answer.v1", &body));
        self.answer_raw("owner", Some("hgraph"), body).await;
    }

    /// An owner `not_now`.
    async fn say_not_now(&self, qid: &str) {
        let body = json!({
            "id": qid,
            "type": "answer",
            "user": "github:owner-login",
            "handle": "owner-a",
            "choice": "option",
            "option": "not_now",
        });
        assert!(schema::accepts("evt.owner.answer.v1", &body));
        self.answer_raw("owner", Some("hgraph"), body).await;
    }

    async fn status(&self) -> (Value, String) {
        let operator = self.bench.bus.connect("operator");
        let checks = Ok(self.bench.preparer().checks());
        let done = status::status(&operator, &self.bench.list, &checks)
            .await
            .unwrap();
        (done.value, done.text)
    }
}

fn row<'a>(run: &'a Value, platform: &str) -> &'a Value {
    run["proofs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["platform"] == platform)
        .unwrap()
}

// --- The setting `approval` --------------------------------------------------------------

#[tokio::test]
async fn the_approval_setting_defaults_to_none_validates_and_keeps_last_good() {
    let case = Case::new(None).await;
    let check = || {
        let checks = case.bench.preparer().checks();
        checks.into_iter().find(|c| c.name == "prepare").unwrap()
    };
    let c = check();
    assert_eq!(c.level, Level::Ok);
    assert!(c.detail.contains("approval: hgraph none,"), "{}", c.detail);
    let (val, text) = case.status().await;
    assert!(text.contains("  approval: none\n"), "{text}");
    assert_eq!(val["releases"][0]["approval"], "none");

    // Change to `owner` with no restart.
    case.set_approval(Some("owner"));
    let c = check();
    assert_eq!(c.level, Level::Ok);
    assert!(c.detail.contains("approval: hgraph owner,"), "{}", c.detail);
    let (val, text) = case.status().await;
    assert!(text.contains("  approval: owner\n"), "{text}");
    assert_eq!(val["releases"][0]["approval"], "owner");

    // Bad tables keep the last good one (`owner`) in force and never echo invalid values.
    let secret = "secret_value_not_allowed";
    for (bad, why) in [
        (
            format!("[release.prepare.approval]\nhgraph = \"{secret}\"\n"),
            "approval.hgraph is not none or owner",
        ),
        (
            "[release.prepare.approval]\nelsewhere = \"owner\"\n".to_owned(),
            "approval.elsewhere: not a released",
        ),
        ("[release.prepare\n".to_owned(), "cannot be read as TOML"),
    ] {
        // Use one `Live` across the good and bad reads, as the running service does.
        let live: Live = Live::new(Some(case.bench.file()));
        assert_eq!(live.check(&case.bench.list).level, Level::Ok);
        fs::write(case.bench.file(), &bad).unwrap();
        let warn = live.check(&case.bench.list);
        assert_eq!(warn.level, Level::Warn, "{bad}");
        assert!(warn.detail.contains(why), "{why}: {}", warn.detail);
        assert!(!warn.detail.contains(secret), "{}", warn.detail);
        assert!(
            warn.detail.contains("In force:") && warn.detail.contains("hgraph owner"),
            "{}",
            warn.detail
        );
        // Restore good file for the next iteration.
        case.set_approval(Some("owner"));
    }
}

/// Until `[release.prepare]` has been read well once, no release starts or goes out.
#[tokio::test]
async fn until_a_table_is_read_well_once_no_release_goes_out() {
    let case = Case::new(None).await;
    case.prepare().await;
    // Start a fresh service with a broken host file before any table was read well.
    fs::write(
        case.bench.file(),
        "[release.prepare]\nserves = [\"hgraph\"]\n[release.prepare.approval]\nhgraph = \"bad\"\n",
    )
    .unwrap();
    let unit = case.bench.preparer();
    let check = unit
        .checks()
        .into_iter()
        .find(|c| c.name == "prepare")
        .unwrap();
    assert_eq!(check.level, Level::Warn);
    assert!(
        check.detail.contains("No table has been read yet"),
        "{}",
        check.detail
    );
    // Even if all proofs are ready, nothing goes out while no table was read well once.
    let run = case.bench.run("hgraph").await;
    let commit = run["commit"].as_str().unwrap().to_owned();
    case.windows(&commit, "success", "windows-check");
    for proof in run["proofs"].as_array().into_iter().flatten() {
        if let Some(id) = proof["build"].as_str() {
            case.fleet.pass(&case.bench, id).await;
        }
    }
    unit.advance_all().await;
    assert_eq!(case.bench.run("hgraph").await["state"], "preparing");
    assert!(case.questions().is_empty());

    // Once the file is fixed, the same service reads it and proceeds without a restart.
    case.set_approval(None);
    unit.advance_all().await;
    let run = case.bench.run("hgraph").await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "none");
}

// --- Every row of the table --------------------------------------------------------------

/// Row 1: every proof there, `approval = none` -> `publishing` with `approval = none` written
/// before anything else, no question.
#[tokio::test]
async fn row_1_every_proof_there_with_none_publishes_without_a_question() {
    let case = Case::new(None).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "none");
    assert_eq!(step(&run, "recheck")["state"], "done");
    assert!(run.get("question").is_none());
    assert!(run.get("answer").is_none());
    assert!(case.questions().is_empty());
}

/// Row 2: every proof there, `approval = owner` -> one question to the owner; passkey `yes`
/// moves to `publishing` with `approval = owner`; `not_now` declines.
#[tokio::test]
async fn row_2_every_proof_there_with_owner_asks_and_acts_on_yes_or_not_now() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    assert!(run.get("approval").is_none());
    assert_eq!(step(&run, "question")["state"], "open");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();
    assert_eq!(run["question"]["version"], "0.9.42");
    assert_eq!(run["question"]["commit"], case.first);

    let qs = case.questions();
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0].1, qid);
    let body = &qs[0].2;
    assert_eq!(body["type"], "ask");
    assert!(body.get("suggested").is_none());
    assert_eq!(body["release"]["version"], "0.9.42");
    assert_eq!(body["release"]["commit"], case.first);
    assert_eq!(body["release"]["since"], "0.9.41");
    assert_eq!(body["release"]["known_bugs"], json!([]));
    assert!(body["release"].get("missing").is_none());
    assert!(body["release"]["note"].as_str().unwrap().contains("0.9.42"));
    assert_eq!(body["release"]["changes"].as_array().unwrap().len(), 1);
    let proofs = body["release"]["proofs"].as_array().unwrap();
    assert!(proofs.iter().all(|p| p["state"] == "passed"), "{proofs:?}");

    // Another look sends no second question and writes nothing of its own.
    let own_writes = || {
        let writes = case.bench.bus.writes();
        writes.iter().filter(|w| w.writer == "release").count()
    };
    let writes = own_writes();
    case.look().await;
    assert_eq!(case.questions().len(), 1);
    assert_eq!(own_writes(), writes);

    // Owner says `yes` from the page in a passkey session.
    case.say_yes(&qid).await;
    let run = case.bench.run("hgraph").await;
    assert_eq!(run["answer"]["choice"], "yes");
    assert_eq!(step(&run, "question")["state"], "done");
    let run = case.look().await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "owner");
    assert_eq!(step(&run, "recheck")["state"], "done");
    assert_eq!(case.questions().len(), 1);

    // Separate run where owner says `not_now`.
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let qid = run["question"]["id"].as_str().unwrap().to_owned();
    case.say_not_now(&qid).await;
    let run = case.bench.run("hgraph").await;
    assert_eq!(run["state"], "declined");
    assert_eq!(run["answer"]["choice"], "not_now");
    assert!(run["ended_at"].is_string());
    assert!(run.get("approval").is_none());
}

/// The recheck is held at a fetch. An answer to another question leaves it alone, and the
/// owner's yes to this one is taken at once. The recheck is then made anew.
#[tokio::test]
async fn an_answer_does_not_wait_for_a_long_recheck() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let qid = run["question"]["id"].as_str().unwrap().to_owned();
    let unit = case.bench.preparer();
    let yes = |seq, id: &str| {
        let body = json!({
            "id": id, "type": "answer", "user": "github:owner-login", "handle": "owner-a",
            "choice": "option", "option": "yes", "session": "ses-passkey-1",
        });
        answer(&case.bench, seq, "owner", Some("hgraph"), body)
    };
    let fetches = case.bench.world.hold_fetches("hgraph");
    let mut look = Box::pin(unit.advance_all());
    assert!(look.as_mut().now_or_never().is_none());
    fetches.came().await;
    let other = yes(900, "q-00000000");
    let went = unit.answer(&other).now_or_never();
    went.expect("it waits for the look").unwrap();
    // One that began anew would fetch again.
    assert!(look.as_mut().now_or_never().is_none());
    assert!(fetches.came().now_or_never().is_none());

    let own = yes(901, &qid);
    let (_, went) = tokio::join!(look, async {
        let went = unit.answer(&own).await;
        let run = case.bench.run("hgraph").await;
        assert_eq!(
            (&run["state"], &run["answer"]["choice"]),
            (&json!("asked"), &json!("yes"))
        );
        fetches.came().await;
        fetches.stay_open();
        went
    });
    went.unwrap();
    assert_eq!(case.bench.run("hgraph").await["state"], "publishing");
}

/// Row 3: something is missing -> nothing goes out and nobody is asked; the run waits.
#[tokio::test]
async fn row_3_something_missing_waits_without_asking_under_either_setting() {
    for mode in ["none", "owner"] {
        let case = Case::new(Some(mode)).await;
        case.open_issue(700, "[P1] Crash on startup", &["bug"]);
        case.prepare().await;
        let run = case.all_pass().await;
        assert_eq!(run["state"], "preparing", "{mode}");
        assert!(run.get("question").is_none(), "{mode}");
        assert!(run.get("approval").is_none(), "{mode}");
        assert!(case.questions().is_empty(), "{mode}");
    }
}

#[tokio::test]
async fn closed_blocker_still_requires_approval_for_the_waived_step() {
    let case = Case::new(Some("none")).await;
    case.open_issue(702, "Startup failure", &["release-blocker"]);
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(step(&run, "blockers")["state"], "open");

    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            let blockers = run["steps"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["name"] == "blockers")
                .unwrap();
            *blockers = json!({
                "name": "blockers", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            });
            run["override"] = json!(override_id);
            run["missing"] = json!(["Open release-blocker: hgraph#702 (Startup failure)"]);
        })
        .await;
    case.remove_issue(702);
    case.issue_event("issue-closed", 702, None, &[]).await;
    case.bench.clock.advance(Duration::minutes(15));

    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qs = case.questions();
    assert_eq!(qs.len(), 1);
    let release = &qs[0].2["release"];
    assert_eq!(release["known_bugs"], json!([]));
    assert_eq!(release["override"], override_id);
    assert_eq!(
        release["missing"],
        json!(["Blockers were set aside by override."])
    );
    assert_eq!(run["missing"], release["missing"]);
    assert_eq!(case.look().await["state"], "asked");
    assert_eq!(case.questions().len(), 1);

    case.open_issue(702, "Startup failure", &["release-blocker"]);
    let run = case.look().await;
    let qs = case.questions();
    let release = &qs.last().unwrap().2["release"];
    assert_eq!(release["override"], override_id);
    assert_eq!(
        release["missing"],
        json!(["Open release-blocker: hgraph#702 (Startup failure)"])
    );
    assert_eq!(run["missing"], release["missing"]);
}

/// Row 4: `override publish` with something missing -> one question naming each missing thing,
/// whatever the setting (`none` or `owner`), including when P1 bugs cannot be read.
#[tokio::test]
async fn row_4_override_publish_asks_with_missing_whatever_the_setting() {
    for (mode, bugs_readable) in [("none", true), ("owner", true), ("none", false)] {
        let case = Case::new(Some(mode)).await;
        case.open_issue(701, "[P1] Slow startup", &["bug"]);
        case.windows(&case.first, "failure", "windows-check");
        if !bugs_readable {
            case.bench.board.lock().unwrap().no_label = vec!["bug".into()];
        }
        case.prepare().await;
        let override_id = new_id();
        let preparer = case.bench.preparer();
        let request = |cut| hgl_ai_release::prepare::Waiver::Publish(cut);
        let wrong = "a".repeat(40);
        let stale = preparer
            .waive("stale", "hgraph", request(&wrong))
            .await
            .unwrap();
        assert!(stale.is_err());
        let changed = preparer
            .waive(&override_id, "hgraph", request(&case.first))
            .await
            .unwrap()
            .unwrap();
        assert!(changed.set_aside.iter().any(|s| s == "proof"));
        assert!(changed.set_aside.iter().any(|s| s == "blockers"));

        let run = case.look().await;
        assert_eq!(run["state"], "asked", "{mode} {bugs_readable}");
        assert!(run.get("approval").is_none());
        let qid = run["question"]["id"].as_str().unwrap().to_owned();
        let qs = case.questions();
        assert_eq!(qs.len(), 1);
        let rel = &qs[0].2["release"];
        assert_eq!(rel["override"], override_id);
        let missing = rel["missing"].as_array().unwrap();
        assert!(
            missing
                .iter()
                .any(|m| m == "The proof on windows-x86_64 is failed."),
            "{missing:?}"
        );
        if bugs_readable {
            assert_eq!(
                rel["known_bugs"],
                json!([{ "repo": "hgraph", "issue": 701, "title": "[P1] Slow startup" }])
            );
        } else {
            assert!(rel.get("known_bugs").is_none());
            assert!(
                missing
                    .iter()
                    .any(|m| m == "The known open P1 bugs could not be read."),
                "{missing:?}"
            );
            // Persisted in `doc.release.run.missing` as well as on the question card.
            let stored = run["missing"].as_array().unwrap();
            assert!(
                stored
                    .iter()
                    .any(|m| m == "The known open P1 bugs could not be read."),
                "{stored:?}"
            );
        }

        // Changing setting to `none` does NOT withdraw an `override publish` question.
        case.set_approval(Some("none"));
        let run = case.look().await;
        assert_eq!(run["state"], "asked");
        assert_eq!(case.questions().len(), 1);

        // Passkey `yes` lets it proceed to `publishing`.
        case.say_yes(&qid).await;
        let run = case.look().await;
        assert_eq!(run["state"], "publishing");
        assert_eq!(run["approval"], "none");
        assert_eq!(run["override"], override_id);
    }
}

// --- Security: Never takes a relayed yes, Slack yes, or yes for another commit -----------

#[tokio::test]
async fn a_relayed_yes_a_slack_yes_accept_and_wrong_sender_are_refused() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    // 1. Relayed yes (no session, relayed: true).
    case.answer_raw(
        "owner",
        Some("hgraph"),
        json!({
            "id": qid, "type": "answer", "user": "owner", "choice": "option",
            "option": "yes", "relayed": true,
        }),
    )
    .await;
    // 2. Slack yes (no session, not relayed).
    case.answer_raw(
        "owner",
        Some("hgraph"),
        json!({
            "id": qid, "type": "answer", "user": "slack:U123", "choice": "option",
            "option": "yes",
        }),
    )
    .await;
    // 3. `accept` even with a session (no suggested option exists).
    case.answer_raw(
        "owner",
        Some("hgraph"),
        json!({
            "id": qid, "type": "answer", "user": "github:owner-login", "choice": "accept",
            "session": "ses-passkey-1",
        }),
    )
    .await;
    // 4. Forged sender (not `owner`).
    case.answer_raw(
        "operator",
        Some("hgraph"),
        json!({
            "id": qid, "type": "answer", "user": "github:owner-login", "choice": "option",
            "option": "yes", "session": "ses-passkey-1",
        }),
    )
    .await;

    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert!(run.get("answer").is_none());
    assert!(run.get("approval").is_none());
}

#[tokio::test]
async fn a_yes_for_another_commit_or_version_is_ignored() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let old_qid = run["question"]["id"].as_str().unwrap().to_owned();

    // A blocker appears, a fix lands, blocker closes -> new cut! Old question is withdrawn.
    case.open_issue(700, "Block it", &["release-blocker"]);
    case.look().await;
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(
        (qs[1].1.as_str(), qs[1].2["type"].as_str()),
        (old_qid.as_str(), Some("withdraw"))
    );

    let fix = case.fix(4, Some(700)).await;
    case.remove_issue(700);
    case.issue_event("issue-closed", 700, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["commit"], fix);
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let new_qid = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(new_qid, old_qid);

    // Late yes for the old question (old commit) does nothing.
    case.say_yes(&old_qid).await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert!(run.get("answer").is_none());

    // Even if a document had a mismatched question commit, `answer` ignores it and `go_on`
    // withdraws it.
    let other_commit = "a".repeat(40);
    case.bench
        .change("hgraph", |run| {
            run["question"]["commit"] = json!(other_commit);
        })
        .await;
    case.say_yes(&new_qid).await;
    let run = case.bench.run("hgraph").await;
    assert!(run.get("answer").is_none());
    let run = case.look().await;
    // The mismatched question was withdrawn and a fresh one asked for `fix`.
    assert_eq!(run["state"], "asked");
    assert_eq!(run["question"]["commit"], fix);
    assert_ne!(run["question"]["id"], new_qid);
}

// --- Setting changed at each point -------------------------------------------------------

#[tokio::test]
async fn setting_changed_to_none_while_asked_withdraws_and_publishes() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    case.set_approval(Some("none"));
    let run = case.look().await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "none");
    assert_eq!(step(&run, "recheck")["state"], "done");
    let why = run["question"]["withdrawn"]["reason"].as_str().unwrap();
    assert!(why.contains("none"), "{why}");

    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].1, qid);
    assert_eq!(qs[1].2["type"], "withdraw");
}

#[tokio::test]
async fn setting_changed_to_owner_before_tag_asks_and_after_tag_does_not() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "none");
    assert!(case.questions().is_empty());

    // Changed to `owner` before the tag: the question is asked!
    case.set_approval(Some("owner"));
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert!(run.get("approval").is_none());
    assert_eq!(case.questions().len(), 1);

    // Owner says yes -> back to `publishing` with `approval = owner`.
    let qid = run["question"]["id"].as_str().unwrap().to_owned();
    case.say_yes(&qid).await;
    let run = case.look().await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "owner");

    // A restart after writing `tag = open` but before the tag exists on GitHub still
    // enforces a new `approval = owner` requirement (and clears the unmade `tag` step).
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    case.all_pass().await;
    case.bench
        .change("hgraph", |run| {
            run["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "tag", "state": "open", "at": "20261224T060000Z" }));
        })
        .await;
    case.set_approval(Some("owner"));
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert!(run.get("approval").is_none());
    assert!(
        !run["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "tag")
    );
    assert_eq!(case.questions().len(), 1);

    // Once the tag is actually made on GitHub (even with `tag = open` before `done` is
    // written) or `tag = done`, changing approval does not re-ask.
    for tag_state in ["open", "done"] {
        let case = Case::new(Some("none")).await;
        case.prepare().await;
        let run = case.all_pass().await;
        let commit = run["commit"].as_str().unwrap().to_owned();
        if tag_state == "open" {
            case.bench
                .world
                .publish("hgraph", "0.9.42", &commit, case.bench.now());
        }
        case.bench
            .change("hgraph", |run| {
                run["steps"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({ "name": "tag", "state": tag_state, "at": "20261224T060000Z" }));
            })
            .await;
        case.set_approval(Some("owner"));
        let run = case.look().await;
        assert_eq!(run["state"], "publishing", "{tag_state}");
        // The unit has not recorded an open one as its own, so `approval` has to hold still.
        let kept = if tag_state == "done" { "none" } else { "" };
        let approval = run["approval"].as_str().unwrap_or_default();
        assert_eq!(approval, kept, "{tag_state}");
        let found = step(&run, "tag")["found"].as_bool();
        assert_eq!(found, (tag_state == "open").then_some(true));
        assert!(case.questions().is_empty(), "{tag_state}");
    }
}

// --- Invalidation: P1 bug, release-blocker (#4524 point A), proof replaced, review revoked

/// A P1 bug appears between the proof and the recheck (before rehearsal ends): caught by
/// recheck, nothing goes out, no question is asked, run returns to `blockers`.
#[tokio::test]
async fn a_p1_bug_between_proof_and_recheck_holds_the_release() {
    let case = Case::new(None).await;
    case.bench.world.rehearsals("hgraph", |r| {
        r.there = false;
        r.ends = None;
    });
    case.bench.world.push("hgraph", &case.first);
    case.prepare().await;
    let run = case.all_pass().await;
    // Proofs, reviews, blockers are all done; rehearsal is open.
    assert_eq!(step(&run, "blockers")["state"], "done");
    assert_eq!(step(&run, "rehearsal")["state"], "open");

    // A P1 bug appears before rehearsal finishes, then rehearsal passes.
    case.open_issue(700, "[P1] Data loss on restart", &["bug"]);
    case.bench
        .world
        .rehearsals("hgraph", |r| r.runs[0].3 = Some("success"));
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert!(run.get("approval").is_none());
    assert_eq!(step(&run, "blockers")["state"], "open");
    assert!(case.questions().is_empty());
}

const HEARD: &str = "doc.release.heard.hgraph";

/// A run that the next look of a publisher rechecks and tags.
async fn before_the_tag() -> Case {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    assert_eq!(case.all_pass().await["state"], "publishing");
    case
}

impl Case {
    /// A look of a publisher, with `meanwhile` once its recheck has read what the run waits for.
    /// When to look again.
    async fn recheck<T>(&self, meanwhile: impl AsyncFnOnce(Gate) -> T) -> (Time, T) {
        let unit = self.bench.publisher();
        let gate = self.bench.bus.gate("get:doc.release.issues.hgraph");
        let meanwhile = async {
            gate.reached().await;
            meanwhile(gate.clone()).await
        };
        tokio::join!(unit.advance_all(), meanwhile)
    }

    /// Something lands, and a blocker appears and is closed by hand: no list has it any more.
    async fn late_blocker(&self) -> String {
        let newer = self.fix(4, Some(5)).await;
        self.issue_event("issue-labelled", 700, None, &["release-blocker"])
            .await;
        self.issue_event("issue-closed", 700, None, &[]).await;
        newer
    }

    fn calls(&self) -> Vec<String> {
        self.bench.world.out("hgraph", |out| out.calls.clone())
    }

    /// The cut moved to what landed, and nothing was tagged.
    async fn held_back(&self, newer: &str, what: &str) {
        self.bench.publisher().advance_all().await;
        let run = self.bench.run("hgraph").await;
        assert_eq!(
            (&run["state"], &run["commit"]),
            (&json!("preparing"), &json!(newer)),
            "{what}"
        );
        assert!(self.calls().is_empty(), "{what}: {:?}", self.calls());
    }
}

/// The recheck before the tag takes its time. A blocker that comes and goes in it still moves the
/// cut to the landing that came meanwhile.
#[tokio::test]
async fn a_blocker_that_came_and_went_during_the_last_recheck_keeps_the_tag_back() {
    let case = before_the_tag().await;
    let meanwhile = async |gate: Gate| {
        let newer = case.late_blocker().await;
        gate.open();
        newer
    };
    let (_, newer) = case.recheck(meanwhile).await;
    case.held_back(&newer, "recheck").await;
}

/// The same where another process, as while the unit is replaced, takes what the forge said during
/// the recheck. Nothing of it is left for the one that is about to tag.
#[tokio::test]
async fn a_blocker_that_another_process_took_during_the_last_recheck_keeps_the_tag_back() {
    let case = before_the_tag().await;
    let meanwhile = async |gate: Gate| {
        let newer = case.late_blocker().await;
        // It takes them, and goes no further with the run.
        let before = case.bench.run("hgraph").await;
        let named = fs::read_to_string(case.bench.file()).unwrap();
        fs::write(case.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
        case.bench.preparer().advance_all().await;
        fs::write(case.bench.file(), named).unwrap();
        let heard = case.bench.unit().doc_get(HEARD).await.unwrap().unwrap();
        assert_eq!(heard.value["said"], json!([]));
        assert_eq!(case.bench.run("hgraph").await, before);
        gate.open();
        newer
    };
    let (_, newer) = case.recheck(meanwhile).await;
    case.held_back(&newer, "another process").await;
}

/// What is taken before the tag takes its time too, also where it is of an issue that matters to
/// no run. A blocker that comes and goes meanwhile is still there, and is not passed over.
#[tokio::test]
async fn a_blocker_that_came_while_another_issue_was_taken_keeps_the_tag_back() {
    let case = before_the_tag().await;
    let meanwhile = async |gate: Gate| {
        case.open_issue(701, "A small thing", &["bug"]);
        case.issue_event("issue-labelled", 701, None, &["bug"])
            .await;
        // It is read twice, and once more to take it off.
        let reads = [(); 3].map(|()| case.bench.bus.gate(&format!("get:{HEARD}")));
        reads[0].open();
        reads[1].open();
        gate.open();
        reads[2].reached().await;
        let newer = case.late_blocker().await;
        reads[2].open();
        newer
    };
    let (_, newer) = case.recheck(meanwhile).await;
    case.held_back(&newer, "another issue").await;
}

/// The queue was empty, and the tag is not let out yet. What is said then is before the tag.
#[tokio::test]
async fn a_blocker_that_came_after_the_last_read_keeps_the_tag_back() {
    for point in [
        "get:doc.release.waits.hgraph".to_owned(),
        format!("create:{HEARD}"),
    ] {
        let case = before_the_tag().await;
        let meanwhile = async |gate: Gate| {
            let last = case.bench.bus.gate(&point);
            gate.open();
            last.reached().await;
            let newer = case.late_blocker().await;
            last.open();
            newer
        };
        let (_, newer) = case.recheck(meanwhile).await;
        case.held_back(&newer, &point).await;
    }
}

/// Somebody edits other issues without an end. The look ends all the same, so that others have
/// their turn, and the tag waits for the next one.
#[tokio::test]
async fn issues_that_are_edited_without_an_end_do_not_hold_the_look() {
    let case = before_the_tag().await;
    let unit = case.bench.publisher();
    // The one that nothing has reached yet.
    let last = RefCell::new(Gate::default());
    let edits = async {
        loop {
            let gate = case.bench.bus.gate("get:doc.release.waits.hgraph");
            last.replace(gate.clone());
            gate.reached().await;
            case.issue_event("issue-labelled", 701, None, &["chore"])
                .await;
            gate.open();
        }
    };
    let next = tokio::select! {
        next = unit.advance_all() => next,
        () = edits => unreachable!(),
    };
    assert_eq!(next, case.bench.now() + Duration::minutes(1));
    assert!(case.calls().is_empty(), "{:?}", case.calls());
    last.borrow().open();
    unit.advance_all().await;
    assert!(case.calls()[0].starts_with("tag "), "{:?}", case.calls());
}

/// The same where each edit comes right before what was taken is written off. The look gives up
/// with nothing lost, and the next one takes it all.
#[tokio::test]
async fn issues_that_are_edited_while_they_are_taken_off_do_not_hold_the_look() {
    let case = before_the_tag().await;
    let unit = case.bench.publisher();
    let edited = RefCell::new(Vec::new());
    let edit = async || {
        case.issue_event("issue-labelled", 701, None, &["chore"])
            .await;
        edited.borrow_mut().push(case.seq.get());
    };
    let queued = async || {
        let heard = case.bench.unit().doc_get(HEARD).await.unwrap().unwrap();
        let said = heard.value["said"].as_array().unwrap().clone();
        let seqs = said.iter().map(|said| said["seq"].as_u64().unwrap());
        seqs.collect::<Vec<_>>()
    };
    edit().await;
    let point = format!("put:{HEARD}");
    // The one that nothing has reached yet.
    let last = RefCell::new(case.bench.bus.gate(&point));
    let edits = async {
        for _ in 0..20 {
            let gate = last.borrow().clone();
            gate.reached().await;
            edit().await;
            last.replace(case.bench.bus.gate(&point));
            gate.open();
        }
    };
    let next = tokio::select! {
        next = unit.advance_all() => next,
        () = edits => panic!("the look is held as long as the edits come"),
    };
    assert_eq!(next, case.bench.now() + Duration::minutes(1));
    assert!(case.calls().is_empty(), "{:?}", case.calls());
    // The first, and the one before each try.
    assert_eq!(edited.borrow().len(), 4);
    assert_eq!(queued().await, *edited.borrow());
    last.borrow().open();
    unit.advance_all().await;
    assert!(case.calls()[0].starts_with("tag "), "{:?}", case.calls());
    assert!(queued().await.is_empty());
}

/// Architect #157826 / #4524 point A: a `release-blocker` appears while `asked` (or while
/// `publishing` before `tag`), something lands, and the blocker is closed by hand -> moves the
/// cut to present `main`, proven from the start! Taking the label off instead leaves the cut.
#[tokio::test]
async fn a_blocker_after_proofs_follows_point_a_until_the_tag() {
    // 1. Appears while `asked`, closed by hand -> withdraws question & moves cut to `main`.
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    let newer = case.fix(4, Some(5)).await;
    // Even if `issue-labelled` and `issue-closed` arrive back-to-back before `look()`!
    case.issue_event("issue-labelled", 700, None, &["release-blocker"])
        .await;
    case.issue_event("issue-closed", 700, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(
        (qs[1].1.as_str(), qs[1].2["type"].as_str()),
        (qid.as_str(), Some("withdraw"))
    );

    // 2. Appears while `publishing` (before tag), closed by hand -> moves cut to `main`.
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "publishing");
    let newer = case.fix(4, Some(5)).await;
    case.open_issue(700, "Block it", &["release-blocker"]);
    case.issue_event("issue-labelled", 700, None, &["release-blocker"])
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "blockers")["state"], "open");
    case.remove_issue(700);
    case.issue_event("issue-closed", 700, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["commit"], newer);

    // 3. Label taken off (still open) while `asked` -> withdraws question, keeps same cut,
    // asks a fresh question.
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let first_qid = run["question"]["id"].as_str().unwrap().to_owned();
    case.fix(4, Some(5)).await;
    case.open_issue(700, "Maybe block", &["release-blocker"]);
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "blockers")["state"], "open");
    case.open_issue(700, "Maybe block", &[]);
    case.issue_event("issue-labelled", 700, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["commit"], case.first);
    assert_eq!(run["state"], "asked");
    assert_ne!(run["question"]["id"], first_qid);
}

/// A proof replaced, a review revoked, cut leaving `main`, or version taken while `asked`
/// withdraws the question with the reason.
#[tokio::test]
async fn proof_replaced_review_revoked_or_version_taken_withdraws_the_question() {
    // 1. Proof replaced while `asked`.
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let tests = row(&run, "linux-x86_64")["run"]
        .as_str()
        .unwrap()
        .to_owned();
    case.fleet
        .change_run(&tests, |r| {
            r["replaced"] = json!({ "by": "20261224-060000-0000ff", "override": "fresh" });
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "proof")["state"], "open");
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].2["type"], "withdraw");
    assert!(qs[1].2["reason"].as_str().unwrap().contains("linux-x86_64"));

    // 2. Review revoked while `asked`.
    let case = Case::new(Some("owner")).await;
    let unrev = case.bench.world.land("hgraph", "By hand (#4)", &[]);
    case.bench.world.merged("hgraph", &head(4));
    case.prepare().await;
    case.bench.clock.advance(Duration::minutes(15));
    case.look().await;
    let msg = case.event(receipt(4, 800, "clean"), "evt.roles.receipt.v2");
    let place = msg.place.seq;
    case.bench.preparer().receipt(&msg).await.unwrap();
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(run["commit"], unrev);
    let rule = format!("{{ identity = \"bridge.host-b\", through_seq = {place} }}");
    case.bench.revoked(&rule);
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "reviews")["state"], "open");
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].2["type"], "withdraw");

    // 3. Version taken on GitHub while `asked`.
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let at = case.bench.now();
    let old = run["since"]["commit"].as_str().unwrap();
    case.bench.world.publish("hgraph", "0.9.42", old, at);
    let run = case.look().await;
    assert_eq!(run["stop"]["step"], "recheck");
    assert_eq!(run["stop"]["command"], "hgl-ai release withdraw hgraph");
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].2["type"], "withdraw");
    assert!(qs[1].2["reason"].as_str().unwrap().contains("0.9.42"));
}

/// Operator `withdraw` while `asked` publishes `evt.release.question` (`type: "withdraw"`).
#[tokio::test]
async fn operator_withdraw_while_asked_publishes_withdrawal_once() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    let asked = Asked {
        id: &new_id(),
        repo: "hgraph",
        run: None,
        version: None,
        reason: Some("hold for next week"),
        act: Act::Withdraw,
    };
    assert_eq!(
        case.bench.preparer().act(&asked).await.unwrap(),
        Started::Yes
    );
    case.look().await;
    case.look().await;
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].1, qid);
    assert_eq!(qs[1].2["type"], "withdraw");
    assert_eq!(qs[1].2["reason"], "the run is withdrawn");
}

// --- Restarts and crash safety -----------------------------------------------------------

/// A restart after `approval` was written and before the tag keeps `publishing` and `approval`
/// with zero spurious writes and no question.
#[tokio::test]
async fn restart_after_approval_written_and_before_tag_goes_on() {
    for mode in ["none", "owner"] {
        let case = Case::new(Some(mode)).await;
        case.prepare().await;
        let run = case.all_pass().await;
        if mode == "owner" {
            let qid = run["question"]["id"].as_str().unwrap().to_owned();
            case.say_yes(&qid).await;
            case.look().await;
        }
        let run = case.bench.run("hgraph").await;
        assert_eq!(run["state"], "publishing", "{mode}");
        assert_eq!(run["approval"], mode, "{mode}");

        // Restart: bare copy + fresh `Preparer`.
        case.bench.world.bare("hgraph");
        let own_writes = || {
            let writes = case.bench.bus.writes();
            writes.iter().filter(|w| w.writer == "release").count()
        };
        let writes = own_writes();
        let qs_before = case.questions().len();
        let run = case.look().await;
        assert_eq!(run["state"], "publishing", "{mode}");
        assert_eq!(run["approval"], mode, "{mode}");
        assert_eq!(own_writes(), writes, "{mode}");
        assert_eq!(case.questions().len(), qs_before, "{mode}");
    }
}

/// Cutting off the hub after any write during ask, withdraw, or recheck and restarting leaves
/// the run consistent: question stored before asking, sent under the same thread id, withdrawn
/// once.
#[tokio::test]
async fn cut_off_at_every_write_during_ask_and_withdraw_recovers_cleanly() {
    for (target, after) in [
        (RUN, 0),
        (RUN, 1),
        (WAITS, 0),
        (WAITS, 1),
        ("evt.release.question", 0),
    ] {
        let case = Case::new(Some("owner")).await;
        case.bench.world.rehearsals("hgraph", |r| {
            r.there = false;
            r.ends = None;
        });
        case.bench.world.push("hgraph", &case.first);
        case.prepare().await;
        let run = case.all_pass().await;
        assert_eq!(step(&run, "rehearsal")["state"], "open");
        case.bench
            .world
            .rehearsals("hgraph", |r| r.runs[0].3 = Some("success"));

        // Cut off during `rehearsal -> decide` (ask path).
        case.bench.bus.cut(target, after);
        for _ in 0..4 {
            case.look().await;
        }
        let run = case.bench.run("hgraph").await;
        assert_eq!(run["state"], "asked", "{target} {after}");
        let qid = run["question"]["id"].as_str().unwrap().to_owned();
        let qs = case.questions();
        assert_eq!(qs.len(), 1, "{target} {after}: {qs:?}");
        assert_eq!(qs[0].1, qid, "{target} {after}");

        // Cut off during withdrawal (setting changed to `none`).
        case.set_approval(Some("none"));
        let cut_after = if target == RUN { 0 } else { after };
        case.bench.bus.cut(target, cut_after);
        for _ in 0..4 {
            case.look().await;
        }
        let run = case.bench.run("hgraph").await;
        assert_eq!(run["state"], "publishing", "{target} {after}");
        assert_eq!(run["approval"], "none", "{target} {after}");
        let qs = case.questions();
        assert_eq!(qs.len(), 2, "{target} {after}: {qs:?}");
        assert_eq!(qs[1].1, qid, "{target} {after}");
        assert_eq!(qs[1].2["type"], "withdraw", "{target} {after}");
    }
}

/// End-to-end through `service::start`: `evt.owner.answer` from `owner` on the hub moves the
/// run to `publishing` only with a passkey session and not relayed.
#[tokio::test]
async fn service_handles_evt_owner_answer_end_to_end() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    let hub = Arc::new(case.bench.unit());
    let list = case.bench.list.clone();
    let figures = Arc::new(Live::new(Some(case.bench.file())));
    let synced = Arc::new(Live::new(Some(case.bench.file())));
    let syncer = hgl_ai_release::sync::Syncer::new(
        hub.clone(),
        list.clone(),
        synced,
        Arc::new(case.bench.world.clone()),
        Arc::new(case.bench.world.clone()),
    );
    let preparer = hgl_ai_release::prepare::Preparer::new(
        hub.clone(),
        list,
        figures,
        Arc::new(case.bench.world.clone()),
        Arc::new(case.bench.world.clone()),
        Rules::new(Some(case.bench.file())),
    );
    let intake = case.bench.intake();
    let _running = service::start(hub, preparer, syncer, intake, Installed::new(None))
        .await
        .unwrap();

    let owner = case.bench.bus.connect("owner");
    let about = || About {
        repo: Some("hgraph".into()),
        ..About::default()
    };
    // Slack yes (no session) and relayed yes are both ignored in stream order before the
    // passkey yes arrives.
    let slack = Draft::new(
        "evt.owner.answer",
        json!({
            "id": qid, "type": "answer", "user": "slack:U1", "choice": "option", "option": "yes",
        }),
    )
    .id("ans-slack")
    .about(about());
    let relayed = Draft::new(
        "evt.owner.answer",
        json!({
            "id": qid, "type": "answer", "user": "owner", "choice": "option", "option": "yes",
            "relayed": true,
        }),
    )
    .id("ans-relayed")
    .about(about());
    let page = Draft::new(
        "evt.owner.answer",
        json!({
            "id": qid, "type": "answer", "user": "github:owner-login", "choice": "option",
            "option": "yes", "session": "ses-page-42",
        }),
    )
    .id("ans-page")
    .about(about());
    let mut watch = case.bench.unit().doc_watch(RUN).await.unwrap();
    owner.publish(slack).await.unwrap();
    owner.publish(relayed).await.unwrap();
    owner.publish(page).await.unwrap();
    loop {
        let doc = watch.next().await.unwrap().unwrap();
        if doc.value["state"] == "publishing" {
            assert_eq!(doc.value["approval"], "owner");
            assert_eq!(doc.value["answer"]["id"], "ans-page");
            assert_eq!(doc.value["answer"]["choice"], "yes");
            break;
        }
    }
}

// --- Review regressions: fresh settings, proof replacement, blockers, overrides, crash safety

struct HookGithub {
    inner: World,
    on_tags: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait]
impl Github for HookGithub {
    async fn tags(&self, repo: &str) -> anyhow::Result<Vec<String>> {
        if let Some(hook) = self.on_tags.lock().unwrap().take() {
            hook();
        }
        self.inner.tags(repo).await
    }

    async fn tagged(&self, repo: &str, tag: &str) -> anyhow::Result<Tagged> {
        self.inner.tagged(repo, tag).await
    }

    async fn on_main(&self, repo: &str, commit: &str) -> anyhow::Result<bool> {
        self.inner.on_main(repo, commit).await
    }

    async fn is_synced(&self, repo: &str, main: &str) -> anyhow::Result<bool> {
        self.inner.is_synced(repo, main).await
    }

    async fn bring_up(&self, repo: &str, main: &str, by: &str) -> anyhow::Result<String> {
        self.inner.bring_up(repo, main, by).await
    }

    async fn take_main(&self, repo: &str) -> anyhow::Result<String> {
        self.inner.take_main(repo).await
    }

    async fn branch(&self, repo: &str, branch: &str, commit: &str) -> anyhow::Result<()> {
        self.inner.branch(repo, branch, commit).await
    }

    async fn rehearsal(
        &self,
        repo: &str,
        workflow: &str,
        branch: &str,
        commit: &str,
    ) -> anyhow::Result<Option<WorkflowRun>> {
        self.inner.rehearsal(repo, workflow, branch, commit).await
    }

    async fn rehearse(&self, repo: &str, workflow: &str, branch: &str) -> anyhow::Result<()> {
        self.inner.rehearse(repo, workflow, branch).await
    }

    async fn opened(&self, repo: &str, from: Time) -> anyhow::Result<Vec<Opened>> {
        Github::opened(&self.inner, repo, from).await
    }
}

/// Changing `approval` while `recheck` is in flight takes effect before the decision is saved,
/// in both directions (`none -> owner` and `owner -> none`).
#[tokio::test]
async fn setting_changed_mid_recheck_takes_effect_immediately() {
    for (initial, changed, expected_state, expected_questions) in [
        ("none", "owner", "asked", 1usize),
        ("owner", "none", "publishing", 0usize),
    ] {
        let case = Case::new(Some(initial)).await;
        case.bench.world.rehearsals("hgraph", |r| {
            r.there = false;
            r.ends = None;
        });
        case.bench.world.push("hgraph", &case.first);
        case.prepare().await;
        let run = case.all_pass().await;
        assert_eq!(step(&run, "rehearsal")["state"], "open");
        case.bench
            .world
            .rehearsals("hgraph", |r| r.runs[0].3 = Some("success"));

        let file = case.bench.file();
        let next_settings = format!(
            "[release.prepare]\nserves = [\"hgraph\"]\n{}",
            settings_for(Some(changed))
        );
        let hooked = Arc::new(HookGithub {
            inner: case.bench.world.clone(),
            on_tags: Mutex::new(Some(Box::new(move || {
                fs::write(&file, &next_settings).unwrap();
            }))),
        });
        let preparer = Preparer::new(
            Arc::new(case.bench.unit()),
            case.bench.list.clone(),
            Arc::new(Live::new(Some(case.bench.file()))),
            Arc::new(case.bench.world.clone()),
            hooked,
            Rules::new(Some(case.bench.file())),
        );
        preparer.advance_all().await;

        let run = case.bench.run("hgraph").await;
        assert_eq!(run["state"], expected_state, "{initial} -> {changed}");
        assert_eq!(
            case.questions().len(),
            expected_questions,
            "{initial} -> {changed}"
        );
    }
}

/// Replacing a proof's build or test run with a *passing* successor before `yes` still
/// withdraws the original question and asks anew with the new proof ids.
#[tokio::test]
async fn proof_replaced_by_passing_successor_before_yes_withdraws_and_asks_anew() {
    for kind in ["build", "run"] {
        let case = Case::new(Some("owner")).await;
        case.prepare().await;
        let run = case.all_pass().await;
        assert_eq!(run["state"], "asked", "{kind}");
        let old_qid = run["question"]["id"].as_str().unwrap().to_owned();
        let old_build = row(&run, "linux-x86_64")["build"]
            .as_str()
            .unwrap()
            .to_owned();
        let old_run = row(&run, "linux-x86_64")["run"]
            .as_str()
            .unwrap()
            .to_owned();

        let (expected_build, expected_run) = if kind == "build" {
            let new_build = case.fleet.fresh(&case.bench, &old_build).await;
            case.fleet.built(&new_build, |_| {}).await;
            let new_run = case.fleet.tested(&case.bench, &new_build, |_| {}).await;
            (new_build, new_run)
        } else {
            let new_run = case.fleet.tested(&case.bench, &old_build, |_| {}).await;
            let by = json!({ "by": new_run, "override": "fresh" });
            case.fleet
                .change_run(&old_run, |r| r["replaced"] = by)
                .await;
            (old_build.clone(), new_run)
        };

        let run = case.look().await;
        assert_eq!(run["state"], "asked", "{kind}");
        let new_qid = run["question"]["id"].as_str().unwrap().to_owned();
        assert_ne!(new_qid, old_qid, "{kind}");
        assert_eq!(row(&run, "linux-x86_64")["build"], expected_build, "{kind}");
        assert_eq!(row(&run, "linux-x86_64")["run"], expected_run, "{kind}");

        let qs = case.questions();
        assert_eq!(qs.len(), 3, "{kind}: {qs:?}");
        assert_eq!(qs[1].1, old_qid);
        assert_eq!(qs[1].2["type"], "withdraw");
        assert_eq!(qs[2].1, new_qid);
        assert_eq!(qs[2].2["type"], "ask");
        let proofs = qs[2].2["release"]["proofs"].as_array().unwrap();
        let linux = proofs
            .iter()
            .find(|p| p["platform"] == "linux-x86_64")
            .unwrap();
        assert!(
            linux["text"]
                .as_str()
                .unwrap()
                .contains(&format!("build {expected_build}, run {expected_run}")),
            "{linux}"
        );
    }
}

/// Blocker events between looks: (1) a `bug` retitled P1 and closed by hand between looks,
/// and (2) a previously closed blocker reopened and closed again between looks, both move
/// the cut to present `main` (#4524 point A).
#[tokio::test]
async fn blocker_retitled_p1_or_reopened_and_closed_between_looks_moves_cut() {
    // 1. An open `bug` is retitled P1 and closed by hand between looks while `asked`.
    let case = Case::new(Some("owner")).await;
    case.open_issue(710, "Minor glitch", &["bug"]);
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let newer = case.fix(4, None).await;
    case.open_issue(710, "[P1] Crash on startup", &["bug"]);
    case.issue_event("issue-edited", 710, Some("[P1] Crash on startup"), &[])
        .await;
    case.remove_issue(710);
    case.issue_event("issue-closed", 710, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);

    // 2. A blocker that was closed earlier (no landings then, so its cause was cleared) is
    //    reopened and closed again between looks after a newer landing.
    let case = Case::new(Some("owner")).await;
    case.open_issue(711, "Initial blocker", &["release-blocker"]);
    case.prepare().await;
    let _ = case.all_pass().await;
    // Close #711 while nothing has landed -> cut stays and blocker cause is cleared.
    case.remove_issue(711);
    case.issue_event("issue-closed", 711, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(run["commit"], case.first);

    // Now land PR #4, reopen #711, and close it again between looks.
    let newer = case.fix(4, None).await;
    case.open_issue(711, "Initial blocker", &["release-blocker"]);
    case.issue_event("issue-opened", 711, Some("Initial blocker"), &[])
        .await;
    case.remove_issue(711);
    case.issue_event("issue-closed", 711, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// Under `override publish` with `blockers` set aside, a new `release-blocker` or P1 bug
/// appearing while `asked` (or after `yes` before `tag`) withdraws/drops the old question
/// and asks anew naming the new blocker/P1, persisting `missing` in `doc.release.run`.
#[tokio::test]
async fn override_publish_reasks_when_bugs_or_blockers_change_before_tag() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "blockers", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["The proof on windows-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;

    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();

    // A new `release-blocker` appears while `asked`: old question is withdrawn and a new one
    // names the blocker both on the card and in `doc.release.run.missing`.
    case.open_issue(720, "Hold the release", &["release-blocker"]);
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    assert!(
        run["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().is_some_and(|s| s.contains("hgraph#720"))),
        "{run}"
    );
    let qs = case.questions();
    assert_eq!(qs.len(), 3, "{qs:?}");
    assert_eq!(qs[1].1, qid1);
    assert_eq!(qs[1].2["type"], "withdraw");
    assert_eq!(qs[2].1, qid2);
    assert!(
        qs[2].2["release"]["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().is_some_and(|s| s.contains("hgraph#720")))
    );

    // Owner approves `qid2`, then a new P1 bug appears before `tag`: the old `yes` does not
    // stand and a fresh question is asked naming the P1 bug.
    case.say_yes(&qid2).await;
    let run = case.look().await;
    assert_eq!(run["state"], "publishing");

    case.open_issue(721, "[P1] Memory corruption", &["bug"]);
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid3 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid3, qid2);
    let qs = case.questions();
    assert_eq!(qs.len(), 4);
    assert_eq!(
        qs[3].2["release"]["known_bugs"],
        json!([{ "repo": "hgraph", "issue": 721, "title": "[P1] Memory corruption" }])
    );
}

/// Removing the landing row for a previously reviewed change while `asked` withdraws the
/// question and reopens `reviews`.
#[tokio::test]
async fn removing_landing_row_while_asked_withdraws_and_reopens_reviews() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    let key = "doc.release.landing.hgraph.3";
    let doc = case.bench.unit().doc_get(key).await.unwrap().unwrap();
    case.bench
        .unit()
        .doc_delete(key, doc.revision)
        .await
        .unwrap();

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "reviews")["state"], "open");
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].1, qid);
    assert_eq!(qs[1].2["type"], "withdraw");
}

/// A partial override waiving only `proof` does not skip `reviews`, `sync`, or `rehearsal`,
/// names each missing item, and repairs a reopened non-waived step instead of looping.
#[tokio::test]
async fn partial_override_does_not_skip_unwaived_steps_and_repairs_reopened_steps() {
    let case = Case::new(Some("none")).await;
    case.bench.world.rehearsals("hgraph", |r| {
        r.there = false;
        r.ends = None;
    });
    case.bench.world.push("hgraph", &case.first);
    case.prepare().await;
    let override_id = new_id();
    // Set aside ONLY `proof` (with a failed windows proof); leave `reviews`, `blockers`,
    // `sync`, and `rehearsal` NOT done and NOT waived.
    case.bench
        .change("hgraph", |run| {
            run["proofs"] = json!([
                {
                    "platform": "windows-x86_64",
                    "state": "failed",
                    "status": "windows",
                }
            ]);
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
            ]);
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;

    // Must run reviews, blockers, sync, and start rehearsal — NOT jump to `asked`/`publishing`.
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "proof")["state"], "set_aside");
    assert_eq!(step(&run, "reviews")["state"], "done");
    assert_eq!(step(&run, "blockers")["state"], "done");
    assert_eq!(step(&run, "sync")["state"], "done");
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    assert!(case.questions().is_empty());

    // Once rehearsal finishes, `decide` asks and names the failed proof in `missing`.
    case.bench
        .world
        .rehearsals("hgraph", |r| r.runs[0].3 = Some("success"));
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert!(
        run["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().is_some_and(|s| s.contains("windows-x86_64"))),
        "{run}"
    );

    // If a non-waived step (`blockers`) fails during recheck, it reopens and `prove` repairs
    // it without clobbering `proof = set_aside` or looping back to recheck.
    case.open_issue(730, "Late blocker", &["release-blocker"]);
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "proof")["state"], "set_aside");
    assert_eq!(step(&run, "blockers")["state"], "open");
    case.remove_issue(730);
    case.issue_event("issue-closed", 730, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(step(&run, "proof")["state"], "set_aside");
    assert_eq!(step(&run, "blockers")["state"], "done");
}

/// `withdraw` on an `asked` run followed immediately by `prepare` (even after a hub cut or
/// restart without `advance_all` in between) flushes `evt.release.question` `type: "withdraw"`
/// before replacing the run.
#[tokio::test]
async fn withdraw_followed_immediately_by_prepare_flushes_question_withdrawal() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    // Cut `waits` during `act(Withdraw)` so `act` cannot flush the withdrawal itself;
    // then immediately call `prepare` (simulating a restart + new prepare before `drive`).
    case.bench.bus.cut(WAITS, 0);
    let asked = Asked {
        id: "w-fast",
        repo: "hgraph",
        run: None,
        version: None,
        reason: Some("hold off"),
        act: Act::Withdraw,
    };
    assert_eq!(
        case.bench.preparer().act(&asked).await.unwrap(),
        Started::Yes
    );
    assert_eq!(case.questions().len(), 1, "withdrawal was cut off in act");

    // `prepare` must flush the withdrawal BEFORE clearing waits and creating the new run.
    let next = case.bench.prepare("hgraph", "ask-2").await;
    assert_eq!(next["id"], "ask-2");
    let qs = case.questions();
    assert_eq!(qs.len(), 2, "{qs:?}");
    assert_eq!(qs[1].1, qid);
    assert_eq!(qs[1].2["type"], "withdraw");
}

/// A `Wrong` error during recheck persists `stop` and `question.withdrawn` atomically in one
/// write, so a hub cut cannot leave `asked` with a withdrawn question and no stop.
#[tokio::test]
async fn wrong_stop_persists_withdrawal_and_stop_atomically() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    // Version 0.9.42 is taken on GitHub -> `Wrong` stop.
    let other = case.bench.world.land("hgraph", "Other (#4)", &[]);
    case.bench
        .world
        .publish("hgraph", "0.9.42", &other, case.bench.now());

    // Cut the `waits` write (after `run` is saved with stop + withdrawn): the run MUST already
    // have its `stop` persisted and a subsequent `look()` flushes the withdrawal without ever
    // issuing a second question.
    case.bench.bus.cut(WAITS, 0);
    case.look().await;
    let run = case.bench.run("hgraph").await;
    assert_eq!(run["stop"]["step"], "recheck");
    assert!(run["question"]["withdrawn"].is_object());
    assert_eq!(case.questions().len(), 1);

    case.look().await;
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].1, qid);
    assert_eq!(qs[1].2["type"], "withdraw");
}

/// The question card uses the freshly rechecked proof rows (updated status URL, dropped gate
/// platform) and restores `reviews` after a transient error before asking.
#[tokio::test]
async fn question_card_uses_rechecked_proof_urls_and_current_gate_platforms() {
    let case = Case::new(Some("owner")).await;
    case.bench.settings(
        "status_by = [\"windows-check\"]\n\
         [release.prepare.gate]\nhgraph = [\"linux-x86_64\", \"linux-arm64\"]\n\
         [release.prepare.approval]\nhgraph = \"owner\"\n",
    );
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();
    assert!(
        case.questions()[0].2["release"]["proofs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["platform"] == "linux-arm64")
    );

    // Remove `linux-arm64` from the gate and change the `windows` status URL while `asked`.
    case.set_approval(Some("owner"));
    let updated_status = json!({
        "context": "windows",
        "state": "success",
        "by": "windows-check",
        "at": "20261224T060500Z",
        "text": "",
        "url": "https://builds.example/updated-2",
    });
    case.bench
        .board
        .lock()
        .unwrap()
        .statuses
        .insert(case.first.clone(), vec![updated_status]);
    // Also simulate `reviews` left open by a transient read failure on an earlier attempt.
    case.bench
        .change("hgraph", |run| {
            for s in run["steps"].as_array_mut().unwrap() {
                if s["name"] == "reviews" {
                    s["state"] = json!("open");
                    s["tries"] = json!(1);
                }
            }
        })
        .await;

    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(step(&run, "reviews")["state"], "done");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    let qs = case.questions();
    assert_eq!(qs.len(), 3);
    assert_eq!(qs[1].1, qid1);
    assert_eq!(qs[1].2["type"], "withdraw");
    let proofs = qs[2].2["release"]["proofs"].as_array().unwrap();
    assert!(!proofs.iter().any(|p| p["platform"] == "linux-arm64"));
    let win = proofs
        .iter()
        .find(|p| p["platform"] == "windows-x86_64")
        .unwrap();
    assert_eq!(win["url"], "https://builds.example/updated-2");
    let rev = proofs.iter().find(|p| p["name"] == "reviews").unwrap();
    assert_eq!(rev["state"], "passed");
}

/// `status` hides ready-to-publish during a transient `recheck` retry, describes waivers for
/// overrides, and offers `hgl-ai release withdraw` which succeeds on pre-tag `publishing`.
#[tokio::test]
async fn status_hides_ready_during_recheck_retry_describes_waivers_and_allows_pre_tag_withdraw() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "publishing");

    // Pre-tag `publishing` shows `withdraw` as its command, and `withdraw` succeeds.
    let (_, text) = case.status().await;
    assert!(text.contains("stop at tag: Every check held at "), "{text}");
    assert!(text.contains("hgl-ai release withdraw hgraph"), "{text}");

    // During a transient `recheck` retry (`recheck` is `open`), `status` does NOT claim ready.
    case.bench
        .change("hgraph", |run| {
            for s in run["steps"].as_array_mut().unwrap() {
                if s["name"] == "recheck" {
                    s["state"] = json!("open");
                    s["tries"] = json!(1);
                    s["until"] = json!("20261224T070000Z");
                }
            }
        })
        .await;
    let (_, retrying) = case.status().await;
    assert!(!retrying.contains("ready to publish"), "{retrying}");
    assert!(retrying.contains("at step recheck, tries: 1"), "{retrying}");

    // Withdraw succeeds on pre-tag `publishing` (no `tag` step).
    let asked = Asked {
        id: "w-pretag",
        repo: "hgraph",
        run: None,
        version: None,
        reason: Some("released by hand"),
        act: Act::Withdraw,
    };
    assert_eq!(
        case.bench.preparer().act(&asked).await.unwrap(),
        Started::Yes
    );
    assert_eq!(case.bench.run("hgraph").await["state"], "withdrawn");

    // An override run that passed with waivers describes waived items, not "Every check held".
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                { "name": "blockers", "state": "done", "at": "20261224T060000Z" },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["The proof on windows-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    let qid = run["question"]["id"].as_str().unwrap().to_owned();
    case.say_yes(&qid).await;
    let run = case.look().await;
    assert_eq!(run["state"], "publishing");
    let (_, waived_text) = case.status().await;
    assert!(!waived_text.contains("Every check held"), "{waived_text}");
    assert!(
        waived_text.contains("passed with waived items"),
        "{waived_text}"
    );
    assert!(
        waived_text.contains("hgl-ai release withdraw hgraph"),
        "{waived_text}"
    );
}

// --- Round 2 review regressions ----------------------------------------------------------

/// If the post-publish `waits` write (`sent = true`) is cut off after `evt.release.question`
/// was published, comparing against the saved body still detects a card change — both when
/// the owner answers `yes` to the old card and when no answer arrived yet.
#[tokio::test]
async fn changed_card_is_detected_even_when_post_publish_waits_write_was_cut() {
    for answered in [true, false] {
        let case = Case::new(Some("none")).await;
        case.prepare().await;
        let override_id = new_id();
        case.bench
            .change("hgraph", |run| {
                run["steps"] = json!([
                    { "name": "version", "state": "done", "at": "20261224T060000Z" },
                    { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                    {
                        "name": "proof", "state": "set_aside",
                        "at": "20261224T060000Z", "override": override_id,
                    },
                    { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                    {
                        "name": "blockers", "state": "set_aside",
                        "at": "20261224T060000Z", "override": override_id,
                    },
                    { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                    { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
                ]);
                run["missing"] = json!(["The proof on windows-x86_64 failed."]);
                run["override"] = json!(override_id);
            })
            .await;

        // Write 0 on WAITS is pre-publish (`sent = false, body = Some(...)`), write 1 is
        // post-publish (`sent = true`). Cut write 1 so publication succeeded with `sent = false`.
        case.bench.bus.cut(WAITS, 1);
        let run = case.look().await;
        assert_eq!(run["state"], "asked", "{answered}");
        let qid1 = run["question"]["id"].as_str().unwrap().to_owned();
        assert_eq!(case.questions().len(), 1, "{answered}");
        let waits_doc = case.bench.unit().doc_get(WAITS).await.unwrap().unwrap();
        assert_eq!(waits_doc.value["question"]["sent"], false, "{answered}");

        if answered {
            case.say_yes(&qid1).await;
        }
        // A new `release-blocker` appears before the next look.
        case.open_issue(740, "Hold everything", &["release-blocker"]);
        let run = case.look().await;
        assert_eq!(run["state"], "asked", "{answered}");
        let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
        assert_ne!(qid2, qid1, "{answered}");
        assert!(run.get("answer").is_none(), "{answered}");
        let qs = case.questions();
        if answered {
            assert_eq!(qs.len(), 2, "{qs:?}");
            assert_eq!(qs[1].1, qid2);
            assert!(
                qs[1].2["release"]["missing"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m.as_str().is_some_and(|s| s.contains("hgraph#740")))
            );
        } else {
            assert_eq!(qs.len(), 3, "{qs:?}");
            assert_eq!(qs[1].1, qid1);
            assert_eq!(qs[1].2["type"], "withdraw");
            assert_eq!(qs[2].1, qid2);
            assert_eq!(qs[2].2["type"], "ask");
            assert!(
                qs[2].2["release"]["missing"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m.as_str().is_some_and(|s| s.contains("hgraph#740")))
            );
        }
    }
}

/// Under a `blockers` waiver (`override publish`), a new `release-blocker` closed by hand
/// after a newer landing still moves the cut to present `main` (hgl-ai#4524, point A).
#[tokio::test]
async fn blocker_closed_by_hand_under_blockers_waiver_moves_cut() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "blockers", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["The proof on windows-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid = run["question"]["id"].as_str().unwrap().to_owned();

    let newer = case.fix(4, None).await;
    case.open_issue(741, "Late regression", &["release-blocker"]);
    case.issue_event("issue-labelled", 741, None, &["release-blocker"])
        .await;
    case.remove_issue(741);
    case.issue_event("issue-closed", 741, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
    assert!(run.get("override").is_none());
    let qs = case.questions();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[1].1, qid);
    assert_eq!(qs[1].2["type"], "withdraw");
}

/// A blocker closed *before* the current run began (seen by the service before `prepare`)
/// and later reopened with a bare `issue-opened` (no title, already closed on the forge when
/// handled) and hand-closed between looks still moves the cut to present `main`.
#[tokio::test]
async fn blocker_closed_before_run_began_and_reopened_with_bare_event_moves_cut() {
    let case = Case::new(Some("owner")).await;
    // Before any run exists: #712 was labelled `release-blocker` and closed.
    case.issue_event("issue-labelled", 712, None, &["release-blocker"])
        .await;
    case.issue_event("issue-closed", 712, None, &[]).await;

    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");

    let newer = case.fix(4, None).await;
    // Bare `issue-opened` (no title, no labels, and NOT in `board.open` because already closed).
    let mut bare = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    bare["env"]["about"] = json!({ "repo": "hgraph" });
    bare["body"] = json!({ "kind": "issue-opened", "number": 712 });
    let msg = case.event(bare, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();
    case.issue_event("issue-closed", 712, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// Waived `proof` names every required missing platform (not only stored rows), and waived
/// `reviews` names each unreviewed landing specifically.
#[tokio::test]
async fn waived_proof_and_reviews_name_every_missing_platform_and_landing() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    // Delete PR #3's landing row so it is unreviewed.
    let key = "doc.release.landing.hgraph.3";
    let doc = case.bench.unit().doc_get(key).await.unwrap().unwrap();
    case.bench
        .unit()
        .doc_delete(key, doc.revision)
        .await
        .unwrap();

    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["proofs"] = json!([
                { "platform": "windows-x86_64", "state": "failed", "status": "windows" }
            ]);
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                {
                    "name": "reviews", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "blockers", "state": "done", "at": "20261224T060000Z" },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;

    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let missing: Vec<&str> = run["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for needle in ["linux-x86_64", "macos-arm64", "windows-x86_64", "hgraph#3"] {
        assert!(
            missing.iter().any(|m| m.contains(needle)),
            "missing {needle} in {missing:?}"
        );
    }
    let qs = case.questions();
    assert_eq!(qs.len(), 1);
    let proofs = qs[0].2["release"]["proofs"].as_array().unwrap();
    for platform in ["linux-x86_64", "macos-arm64", "windows-x86_64"] {
        assert!(
            proofs.iter().any(|p| p["platform"] == platform),
            "missing {platform} on card: {proofs:?}"
        );
    }
}

/// A `reviews = set_aside` waiver is preserved even when a previously counted receipt is
/// revoked.
#[tokio::test]
async fn reviews_set_aside_is_preserved_when_receipt_is_revoked() {
    let case = Case::new(Some("none")).await;
    let _unrev = case.bench.world.land("hgraph", "By hand (#4)", &[]);
    case.bench.world.merged("hgraph", &head(4));
    case.prepare().await;
    case.bench.clock.advance(Duration::minutes(15));
    case.look().await;
    let msg = case.event(receipt(4, 800, "clean"), "evt.roles.receipt.v2");
    let place = msg.place.seq;
    case.bench.preparer().receipt(&msg).await.unwrap();
    let run = case.all_pass().await;
    assert_eq!(run["state"], "publishing");

    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["state"] = json!("preparing");
            run.as_object_mut().unwrap().remove("approval");
            run["steps"]
                .as_array_mut()
                .unwrap()
                .retain(|s| s["name"] != "recheck" && s["name"] != "reviews");
            run["steps"].as_array_mut().unwrap().push(json!({
                "name": "reviews", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            }));
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;
    let rule = format!("{{ identity = \"bridge.host-b\", through_seq = {place} }}");
    case.bench.revoked(&rule);

    // `reviews` must remain `set_aside` (never overwritten to `open`), and the override
    // question goes out naming `hgraph#4`.
    let run = case.look().await;
    assert_eq!(step(&run, "reviews")["state"], "set_aside");
    assert_eq!(run["state"], "asked");
    assert!(
        run["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().is_some_and(|s| s.contains("hgraph#4"))),
        "{run}"
    );
}

/// `status` does not announce ready-to-publish while `reviews` is `open` retrying a transient
/// read during a `publishing` recheck (even though `recheck` is still `done`).
#[tokio::test]
async fn status_hides_ready_when_reviews_is_open_retrying_on_publishing_run() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "publishing");
    assert_eq!(step(&run, "recheck")["state"], "done");

    case.bench
        .change("hgraph", |run| {
            for s in run["steps"].as_array_mut().unwrap() {
                if s["name"] == "reviews" {
                    s["state"] = json!("open");
                    s["tries"] = json!(1);
                    s["until"] = json!("20261224T070000Z");
                }
            }
        })
        .await;
    let (_, text) = case.status().await;
    assert!(!text.contains("ready to publish"), "{text}");
    assert!(text.contains("at step reviews, tries: 1"), "{text}");
}

/// `override publish` cannot waive `sync`: the cut must be on GitHub's `main` before asking
/// or publishing.
#[tokio::test]
async fn sync_cannot_be_waived_by_override_publish() {
    let case = Case::new(Some("none")).await;
    case.bench.world.lags("hgraph", true);
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                { "name": "blockers", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "sync", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                {
                    "name": "rehearsal", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
            ]);
            run["missing"] = json!(["The proof on windows-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;

    // Cut is NOT on GitHub's `main`: must reopen `sync` and NOT ask or publish.
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(step(&run, "sync")["state"], "open");
    assert!(case.questions().is_empty());

    // Once the cut is on GitHub's `main`, `sync` finishes and the override question goes out.
    case.bench.world.lags("hgraph", false);
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(step(&run, "sync")["state"], "done");
    assert_eq!(case.questions().len(), 1);
}

// --- Round 3 review regressions ----------------------------------------------------------

/// A previously unseen issue reopened with a bare `issue-opened` (already closed on the live
/// forge when handled) and then `issue-closed` after a newer landing moves the cut safely,
/// while an unseen `issue-opened` that stays open does not falsely block the release.
#[tokio::test]
async fn unseen_blocker_bare_reopen_and_hand_close_moves_cut() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");

    // Unseen non-blocker issue #751 opened and left open: must NOT block or reopen.
    let mut open_only = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    open_only["env"]["about"] = json!({ "repo": "hgraph" });
    open_only["body"] = json!({ "kind": "issue-opened", "number": 751 });
    let msg = case.event(open_only, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();
    let run = case.look().await;
    assert_eq!(run["state"], "asked");

    // Unseen issue #750 reopened with bare `issue-opened` (already closed on the forge) and
    // followed by `issue-closed` after a newer landing: safe hold moves cut to present `main`.
    let newer = case.fix(4, None).await;
    let mut bare = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    bare["env"]["about"] = json!({ "repo": "hgraph" });
    bare["body"] = json!({ "kind": "issue-opened", "number": 750 });
    let msg = case.event(bare, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();
    case.issue_event("issue-closed", 750, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// Under a `proof` waiver (`set_aside`), previously passing build/run proofs and commit
/// statuses are still rejudged: replacing a passing Linux run or failing a passing Windows
/// status updates the card and invalidates any prior `yes` or open question.
#[tokio::test]
async fn proof_waiver_rejudges_previously_passing_proofs_and_statuses() {
    // 1. Failed Windows waived while Linux and macOS passed; replacing Linux's run before `yes`
    //    is acted on invalidates the old `yes` and asks anew with the replacement run id.
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let linux_build = row(&run, "linux-x86_64")["build"]
        .as_str()
        .unwrap()
        .to_owned();
    let old_linux_run = row(&run, "linux-x86_64")["run"]
        .as_str()
        .unwrap()
        .to_owned();
    let override_id = new_id();
    case.windows(&case.first, "failure", "windows-check");
    case.bench
        .change("hgraph", |run| {
            run["state"] = json!("preparing");
            run.as_object_mut().unwrap().remove("approval");
            for p in run["proofs"].as_array_mut().unwrap() {
                if p["platform"] == "windows-x86_64" {
                    p["state"] = json!("failed");
                }
            }
            let steps = run["steps"].as_array_mut().unwrap();
            steps.retain(|s| s["name"] != "recheck" && s["name"] != "proof");
            steps.push(json!({
                "name": "proof", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            }));
            run["missing"] = json!(["The proof on windows-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();

    // Owner says yes to `qid1`, while Linux's test run is replaced by a passing successor.
    case.say_yes(&qid1).await;
    let new_linux_run = case.fleet.tested(&case.bench, &linux_build, |_| {}).await;
    let by = json!({ "by": new_linux_run, "override": "fresh" });
    case.fleet
        .change_run(&old_linux_run, |r| r["replaced"] = by)
        .await;

    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    assert!(run.get("answer").is_none());
    assert_eq!(row(&run, "linux-x86_64")["run"], new_linux_run);

    // 2. Failed Linux waived while Windows commit status passed; Windows turning to `failure`
    //    withdraws the old question and names Windows as failed on the new card.
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let linux_run = row(&run, "linux-x86_64")["run"]
        .as_str()
        .unwrap()
        .to_owned();
    case.fleet
        .change_run(&linux_run, |r| r["status"] = json!("fail"))
        .await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["state"] = json!("preparing");
            run.as_object_mut().unwrap().remove("approval");
            for p in run["proofs"].as_array_mut().unwrap() {
                if p["platform"] == "linux-x86_64" {
                    p["state"] = json!("failed");
                }
            }
            let steps = run["steps"].as_array_mut().unwrap();
            steps.retain(|s| s["name"] != "recheck" && s["name"] != "proof");
            steps.push(json!({
                "name": "proof", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            }));
            run["missing"] = json!(["The proof on linux-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();

    case.windows(&case.first, "failure", "windows-check");
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    assert!(
        run["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().is_some_and(|s| s.contains("windows-x86_64"))),
        "{run}"
    );
}

/// Adding a required platform to `gate.hgraph` while `recheck` is in flight forces a re-run
/// against the new gate and reopens `proof` instead of entering `publishing` with old rows.
#[tokio::test]
async fn gate_change_mid_recheck_rechecks_new_requirements() {
    let case = Case::new(Some("none")).await;
    case.bench.world.rehearsals("hgraph", |r| {
        r.there = false;
        r.ends = None;
    });
    case.bench.world.push("hgraph", &case.first);
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    case.bench
        .world
        .rehearsals("hgraph", |r| r.runs[0].3 = Some("success"));

    let file = case.bench.file();
    let updated = "[release.prepare]\nserves = [\"hgraph\"]\n\
         status_by = [\"windows-check\"]\n\
         [release.prepare.gate]\nhgraph = [\"linux-x86_64\", \"linux-arm64\"]\n\
         [release.prepare.approval]\nhgraph = \"none\"\n"
        .to_owned();
    let hooked = Arc::new(HookGithub {
        inner: case.bench.world.clone(),
        on_tags: Mutex::new(Some(Box::new(move || {
            fs::write(&file, &updated).unwrap();
        }))),
    });
    let preparer = Preparer::new(
        Arc::new(case.bench.unit()),
        case.bench.list.clone(),
        Arc::new(Live::new(Some(case.bench.file()))),
        Arc::new(case.bench.world.clone()),
        hooked,
        Rules::new(Some(case.bench.file())),
    );
    preparer.advance_all().await;

    let run = case.bench.run("hgraph").await;
    assert_eq!(run["state"], "preparing");
    assert!(run.get("approval").is_none());
    assert_eq!(step(&run, "proof")["state"], "open");
    assert!(
        run["proofs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["platform"] == "linux-arm64"),
        "{run}"
    );
}

/// If the live blocker lookup fails or is refused when an issue acquires `bug` while its title
/// is unknown, the unresolved issue is preserved so a subsequent hand close still moves the cut.
#[tokio::test]
async fn blocker_lookup_failure_on_bug_label_preserves_issue_until_close() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");

    // Simulate the forge read failing when `issue-labelled` (`bug`) arrives for #752.
    let newer = case.fix(4, None).await;
    case.bench.board.lock().unwrap().no_label = vec!["bug".into()];
    case.issue_event("issue-labelled", 752, None, &["bug"])
        .await;
    case.bench.board.lock().unwrap().no_label.clear();
    case.issue_event("issue-closed", 752, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// A landing row that cannot be read while `reviews` is `set_aside` stops the run at `recheck`,
/// without overwriting `reviews = set_aside`.
#[tokio::test]
async fn an_unreadable_review_under_a_reviews_waiver_stops_at_recheck_and_keeps_the_waiver() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let _ = case.all_pass().await;

    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["state"] = json!("preparing");
            run.as_object_mut().unwrap().remove("approval");
            let steps = run["steps"].as_array_mut().unwrap();
            steps.retain(|s| s["name"] != "recheck" && s["name"] != "reviews");
            steps.push(json!({
                "name": "reviews", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            }));
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;
    // Corrupt PR #3's landing row so `reviews::review` fails.
    let key = "doc.release.landing.hgraph.3";
    let doc = case.bench.unit().doc_get(key).await.unwrap().unwrap();
    case.bench
        .unit()
        .doc_update(key, json!({ "landed": "corrupt" }), doc.revision)
        .await
        .unwrap();

    // Waiting does not mend it, so the run stops at once, and the waiver stays as it is.
    let run = case.look().await;
    assert_eq!(step(&run, "reviews")["state"], "set_aside");
    assert_eq!(step(&run, "recheck")["state"], "stopped");
    let reason = run["stop"]["reason"].as_str().unwrap();
    assert!(reason.contains("review-renew hgraph 3 --at"), "{reason}");
}

/// An unreadable persistent issue-history document (`doc.release.issues.hgraph`) is never
/// silently treated as empty or overwritten, and stops the run cleanly.
#[tokio::test]
async fn unreadable_issue_history_is_not_overwritten_and_stops_run() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let _ = case.all_pass().await;

    let key = "doc.release.issues.hgraph";
    let corrupt = json!({ "blockers": "not-a-set" });
    case.bench
        .unit()
        .doc_create(key, corrupt.clone())
        .await
        .unwrap();

    // An incoming issue event must not overwrite the corrupt document, when it comes or once a
    // look takes it.
    let mut ev = example("forge/evt.forge.issue.v1.examples/ok/labelled.json");
    ev["env"]["about"] = json!({ "repo": "hgraph" });
    ev["body"]["number"] = json!(760);
    ev["body"]["names"] = json!(["bug"]);
    let msg = case.event(ev, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();

    // Recheck stops the run cleanly instead of advancing without its issue history.
    let run = case.look().await;
    let still = case.bench.unit().doc_get(key).await.unwrap().unwrap();
    assert_eq!(still.value, corrupt);
    assert_eq!(run["stop"]["step"], "recheck");
    assert!(
        run["stop"]["reason"]
            .as_str()
            .unwrap()
            .contains("cannot be read"),
        "{run}"
    );
}

// --- Round 4 review regressions ----------------------------------------------------------

/// A tracked issue (such as `run.issue`, a version issue kept on the run) that acquires `bug`
/// with an unknown title still runs the live lookup and moves the cut if it is a P1 closed by
/// hand after a newer landing.
#[tokio::test]
async fn tracked_run_issue_acquiring_bug_and_closing_moves_cut() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let _ = case.all_pass().await;
    case.bench
        .change("hgraph", |run| run["issue"] = json!(770))
        .await;

    let newer = case.fix(4, None).await;
    case.open_issue(770, "[P1] Version issue became blocker", &["bug"]);
    case.issue_event("issue-labelled", 770, None, &["bug"])
        .await;
    case.remove_issue(770);
    case.issue_event("issue-closed", 770, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// A bare reopen of a previously unseen blocker followed by label removal and immediate hand
/// closure before the next look still counts as closed and moves the cut (#4524 point A).
#[tokio::test]
async fn unseen_bare_reopen_unlabelled_then_closed_before_look_moves_cut() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");

    let newer = case.fix(4, None).await;
    let mut bare = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    bare["env"]["about"] = json!({ "repo": "hgraph" });
    bare["body"] = json!({ "kind": "issue-opened", "number": 771 });
    let msg = case.event(bare, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();
    // Label removed, then closed by hand before the next look.
    case.issue_event("issue-labelled", 771, None, &[]).await;
    case.issue_event("issue-closed", 771, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// Unresolved potential blockers survive a cut change until a look resolves them, so closing
/// one after another cause moved the cut still moves the cut again.
#[tokio::test]
async fn unverified_blocker_survives_cut_change_until_resolved() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let _ = case.all_pass().await;

    // Lookup fails when #772 acquires `bug`.
    case.bench.board.lock().unwrap().no_label = vec!["bug".into()];
    case.issue_event("issue-labelled", 772, None, &["bug"])
        .await;

    // Another blocker #773 closes after PR #4 and moves the cut to PR #4.
    let mid = case.fix(4, None).await;
    case.issue_event("issue-labelled", 773, None, &["release-blocker"])
        .await;
    case.issue_event("issue-closed", 773, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["commit"], mid);

    // Now PR #5 lands and #772 closes before any successful blocker read resolved it.
    let newest = case.fix(5, None).await;
    case.bench.board.lock().unwrap().no_label.clear();
    case.issue_event("issue-closed", 772, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["commit"], newest);
}

/// Under a `proof` waiver, if a status read is transiently refused and later recovers reporting
/// `failure`, the waived status is re-evaluated, the stale unreadable warning is removed, and
/// a fresh question names the failure.
#[tokio::test]
async fn waived_status_recovers_after_transient_refusal_and_updates_card() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let linux_run = row(&run, "linux-x86_64")["run"]
        .as_str()
        .unwrap()
        .to_owned();
    case.fleet
        .change_run(&linux_run, |r| r["status"] = json!("fail"))
        .await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["state"] = json!("preparing");
            run.as_object_mut().unwrap().remove("approval");
            let steps = run["steps"].as_array_mut().unwrap();
            steps.retain(|s| s["name"] != "recheck" && s["name"] != "proof");
            steps.push(json!({
                "name": "proof", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            }));
            run["missing"] = json!(["The proof on linux-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();

    // Transiently refuse commit status reads -> card marks Windows `missing` + unreadable note.
    case.bench.board.lock().unwrap().no_statuses = true;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    let has_unread = run["missing"].as_array().unwrap().iter().any(|m| {
        m.as_str()
            .is_some_and(|s| s.contains("commit statuses of the cut are not known"))
    });
    assert!(has_unread, "{run}");

    // Status read recovers and now reports `failure` -> stale unreadable warning is removed
    // and the new question names the `windows-x86_64` failure.
    case.bench.board.lock().unwrap().no_statuses = false;
    case.windows(&case.first, "failure", "windows-check");
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid3 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid3, qid2);
    let missing: Vec<&str> = run["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        !missing
            .iter()
            .any(|m| m.contains("commit statuses of the cut are not known")),
        "{missing:?}"
    );
    assert!(
        missing.contains(&"The proof on windows-x86_64 is failed."),
        "{missing:?}"
    );
    assert_eq!(row(&run, "windows-x86_64")["state"], "failed");
}

// --- Round 5 review regressions ----------------------------------------------------------

/// A tracked issue (such as `run.issue`, a version issue kept on the run) with no prior
/// blocker history that receives a bare `issue-opened` after closure and `issue-closed`
/// after a newer landing moves the cut safely, just like an unseen issue.
#[tokio::test]
async fn tracked_bare_reopen_and_hand_close_moves_cut() {
    let case = Case::new(Some("owner")).await;
    case.prepare().await;
    let _ = case.all_pass().await;
    case.bench
        .change("hgraph", |run| run["issue"] = json!(780))
        .await;

    let newer = case.fix(4, None).await;
    let mut bare = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    bare["env"]["about"] = json!({ "repo": "hgraph" });
    bare["body"] = json!({ "kind": "issue-opened", "number": 780 });
    let msg = case.event(bare, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();
    case.issue_event("issue-closed", 780, None, &[]).await;

    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

/// Under a `blockers` waiver while the `release-blocker` list is refused, a new
/// `issue-labelled` (`release-blocker`) event still invalidates any prior `yes` or open
/// question and names the blocker on the new card.
#[tokio::test]
async fn waived_blockers_with_refused_list_reasks_on_new_blocker_event() {
    let case = Case::new(Some("none")).await;
    case.bench.board.lock().unwrap().no_label = vec!["release-blocker".into()];
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "blockers", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();

    // Owner says `yes` to `qid1`, while a new `release-blocker` #781 arrives during the
    // ongoing list refusal: old `yes` must NOT advance; a fresh question names `hgraph#781`.
    case.say_yes(&qid1).await;
    case.issue_event("issue-labelled", 781, None, &["release-blocker"])
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    assert!(run.get("answer").is_none());
    let has_781 = run["missing"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m.as_str().is_some_and(|s| s.contains("hgraph#781")));
    assert!(has_781, "{run}");
}

/// Under a `blockers` waiver, once both open-issue lists succeed and positively show an
/// unverified issue open as a P2 non-blocker, its unverified mark is cleared so a later
/// hand close after a landing keeps the cut (#4524 point A).
#[tokio::test]
async fn waived_blockers_look_clears_unverified_open_nonblocker() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "blockers", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");

    // Refuse the `bug` lookup when #782 acquires `bug`, putting it in `unverified_blockers`.
    case.bench.board.lock().unwrap().no_label = vec!["bug".into()];
    case.issue_event("issue-labelled", 782, None, &["bug"])
        .await;
    // Now both lists succeed with #782 open as a P2 non-blocker -> clears unverified mark.
    case.bench.board.lock().unwrap().no_label.clear();
    case.open_issue(782, "[P2] Minor cosmetic issue", &["bug"]);
    let run = case.look().await;
    assert_eq!(run["state"], "asked");

    // Land PR #4 and close P2 #782 by hand -> cut must stay at `case.first`.
    let _newer = case.fix(4, None).await;
    case.remove_issue(782);
    case.issue_event("issue-closed", 782, None, &[]).await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(run["commit"], case.first);
}

/// Under a `proof` waiver with historical override text ("The proof on windows-x86_64
/// failed."), once Windows subsequently passes while another proof remains failed, the
/// fresh card and `doc.release.run.missing` no longer claim Windows failed.
#[tokio::test]
async fn waived_proof_passing_clears_historical_override_failure_wording() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let run = case.all_pass().await;
    let linux_run = row(&run, "linux-x86_64")["run"]
        .as_str()
        .unwrap()
        .to_owned();
    case.fleet
        .change_run(&linux_run, |r| r["status"] = json!("fail"))
        .await;
    case.windows(&case.first, "failure", "windows-check");
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["state"] = json!("preparing");
            run.as_object_mut().unwrap().remove("approval");
            let steps = run["steps"].as_array_mut().unwrap();
            steps.retain(|s| s["name"] != "recheck" && s["name"] != "proof");
            steps.push(json!({
                "name": "proof", "state": "set_aside",
                "at": "20261224T060000Z", "override": override_id,
            }));
            run["missing"] = json!(["The proof on windows-x86_64 failed."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid1 = run["question"]["id"].as_str().unwrap().to_owned();

    // Windows now passes while Linux remains failed.
    case.windows(&case.first, "success", "windows-check");
    let run = case.look().await;
    assert_eq!(run["state"], "asked");
    let qid2 = run["question"]["id"].as_str().unwrap().to_owned();
    assert_ne!(qid2, qid1);
    assert_eq!(row(&run, "windows-x86_64")["state"], "passed");
    let missing: Vec<&str> = run["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        !missing.iter().any(|m| m.contains("windows-x86_64")),
        "{missing:?}"
    );
    assert!(
        missing.contains(&"The proof on linux-x86_64 is failed."),
        "{missing:?}"
    );

    // Once Linux passes too, the waiver alone still requires the owner's yes.
    let run = case.all_pass().await;
    assert_eq!(run["state"], "asked");
    assert_eq!(row(&run, "linux-x86_64")["state"], "passed");
    assert_ne!(run["question"]["id"], qid2);
    let qs = case.questions();
    let release = &qs.last().unwrap().2["release"];
    assert_eq!(release["override"], override_id);
    assert_eq!(
        release["missing"],
        json!(["Proofs were set aside by override."])
    );
    assert_eq!(run["missing"], release["missing"]);
}

/// Under a `blockers` waiver while `release-blocker` is refused and `bug` is readable, an
/// unverified issue seen only in `open_other` (a P2 `bug` that also carries `release-blocker`)
/// must NOT be cleared from `unverified_blockers` until both lists are readable; closing it
/// by hand after a landing still moves the cut (#4524 point A).
#[tokio::test]
async fn waived_blockers_retains_unverified_open_other_while_blocker_list_refused() {
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    let override_id = new_id();
    case.bench
        .change("hgraph", |run| {
            run["steps"] = json!([
                { "name": "version", "state": "done", "at": "20261224T060000Z" },
                { "name": "needs", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "proof", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "reviews", "state": "done", "at": "20261224T060000Z" },
                {
                    "name": "blockers", "state": "set_aside",
                    "at": "20261224T060000Z", "override": override_id,
                },
                { "name": "sync", "state": "done", "at": "20261224T060000Z" },
                { "name": "rehearsal", "state": "done", "at": "20261224T060000Z" },
            ]);
            run["missing"] = json!(["Checks were set aside by override."]);
            run["override"] = json!(override_id);
        })
        .await;
    let run = case.look().await;
    assert_eq!(run["state"], "asked");

    // Keep `release-blocker` refused while `bug` stays readable. Issue #783 carries both
    // `bug` and `release-blocker` with a P2 title, and arrives as a bare reopen.
    case.bench.board.lock().unwrap().no_label = vec!["release-blocker".into()];
    case.open_issue(
        783,
        "[P2] Minor cosmetic issue",
        &["bug", "release-blocker"],
    );
    let mut bare = example("forge/evt.forge.issue.v1.examples/ok/opened.json");
    bare["env"]["about"] = json!({ "repo": "hgraph" });
    bare["body"] = json!({ "kind": "issue-opened", "number": 783 });
    let msg = case.event(bare, "evt.forge.issue.v1");
    case.bench.preparer().issue("hgraph", &msg).await.unwrap();

    // Waived look sees #783 in `open_other` while `release-blocker` is still refused ->
    // MUST retain #783 in `unverified_blockers`.
    let run = case.look().await;
    assert_eq!(run["state"], "asked");

    // Land PR #4, hand-close #783, restore `release-blocker` list, and look again ->
    // #783 promotes on close and moves the cut to PR #4.
    let newer = case.fix(4, None).await;
    case.remove_issue(783);
    case.issue_event("issue-closed", 783, None, &[]).await;
    case.bench.board.lock().unwrap().no_label.clear();
    let run = case.look().await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(run["commit"], newer);
}

#[tokio::test]
async fn publish_through_the_service_asks_once_even_after_redelivery() {
    use hgl_ai_release::way;
    let case = Case::new(Some("none")).await;
    case.windows(&case.first, "failure", "windows-check");
    case.prepare().await;
    let order = way::parse(&[
        "publish",
        "hgraph",
        &case.first,
        "--reason",
        "missing",
        "--id",
        "publish-1",
    ])
    .unwrap();
    let operator = case.bench.bus.connect("operator");
    let service = case.bench.start().await;
    way::send(&operator, &order).await.unwrap();
    way::send(&operator, &order).await.unwrap();
    service.stop().await.unwrap();
    let asked = case.look().await;
    assert_eq!(asked["state"], "asked", "{asked}");
    assert_eq!(case.questions().len(), 1);
    assert_eq!(asked["override"], "publish-1");
    let record = case
        .bench
        .unit()
        .doc_get("doc.release.override.publish-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.value["set_aside"], json!(["proof"]));
}

#[tokio::test]
async fn interrupted_publish_recognizes_its_write_after_restart() {
    use hgl_ai_release::prepare::Waiver;
    for (key, after) in [(RUN, 0), ("doc.release.waiver.publish-1", 1)] {
        let case = Case::new(Some("none")).await;
        case.prepare().await;
        case.bench.bus.cut(key, after);
        let request = Waiver::Publish(&case.first);
        let send = async || {
            case.bench
                .preparer()
                .waive("publish-1", "hgraph", request)
                .await
        };
        assert!(send().await.is_err());
        send().await.unwrap().unwrap();
        let asked = case.look().await;
        assert_eq!(asked["state"], "asked", "{asked}");
        send().await.unwrap().unwrap();
        assert_eq!(case.look().await, asked);
        assert_eq!(case.questions().len(), 1);
    }
}

#[tokio::test]
async fn reopening_the_only_waived_step_preserves_the_interrupted_request() {
    use hgl_ai_release::prepare::Waiver;
    let case = Case::new(Some("none")).await;
    case.prepare().await;
    case.open_issue(792, "Holds the release", &["release-blocker"]);
    let run = case.all_pass().await;
    assert_eq!(step(&run, "blockers")["state"], "open");
    let send = async || {
        case.bench
            .preparer()
            .waive("allow", "hgraph", Waiver::Publish(&case.first))
            .await
    };
    case.bench.bus.cut("doc.release.waiver.allow", 1);
    assert!(send().await.is_err());
    let asked = case.look().await;
    assert_eq!(asked["state"], "asked", "{asked}");
    let newer = case.fix(4, None).await;
    case.remove_issue(792);
    case.issue_event("issue-closed", 792, None, &[]).await;
    let next = case.look().await;
    assert_eq!(next["commit"], newer, "{next}");
    assert!(next.get("override").is_none());
    assert_eq!(send().await.unwrap().unwrap().set_aside, ["blockers"]);
    assert_eq!(case.bench.run("hgraph").await, next);
}

#[tokio::test]
async fn waived_blocker_notes_do_not_stall_or_alert_while_waiting_for_sync() {
    use hgl_ai_release::prepare::Waiver;
    let case = Case::new(Some("none")).await;
    case.bench.world.lags("hgraph", true);
    case.prepare().await;
    case.bench.board.lock().unwrap().no_label = vec!["release-blocker".into()];
    case.all_pass().await;
    assert!(case.status().await.1.contains("stop at blockers"));
    case.bench
        .preparer()
        .waive("allow", "hgraph", Waiver::Publish(&case.first))
        .await
        .unwrap()
        .unwrap();
    case.bench.pass(1);
    let run = case.look().await;
    assert_eq!(step(&run, "sync")["state"], "open");
    let text = case.status().await.1;
    assert!(!text.contains("stop at blockers"), "{text}");
    assert!(
        !case
            .bench
            .causes()
            .contains(&"setting release-blocker".to_owned())
    );
}
