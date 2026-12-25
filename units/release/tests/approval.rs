//! The setting `approval`, the recheck, and the question to the owner where one is needed
//! (hgl-ai#4354; the design on hgl-ai#4341, sections 3, 6 and 7). Time is the scripted
//! clock's, and nothing here sleeps or starts a program.

use std::{cell::Cell, fs, sync::Arc};

use chrono::Duration;
use futures::StreamExt as _;
use hgl_ai_kit::{
    Draft, Hub, Message, Running,
    hub::{About, new_id},
    way::Level,
};
use hgl_ai_release::{
    figures::Live,
    installed::Installed,
    prepare::{Act, Asked, Started},
    revoked::Rules,
    schema, service, status,
};
use serde_json::{Value, json};

#[path = "support/fleet.rs"]
mod fleet;
#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use fleet::{Fleet, event, example, head, landed, receipt};
use world::{Bench, step};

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
        let old = bench.world.land("hgraph", "Old (#2)", &[]);
        let at = bench.now() - Duration::days(1);
        bench.world.publish("hgraph", "0.9.41", &old, at);
        let first = bench.world.land("hgraph", "Keep the order (#3)", &[]);
        bench.world.rehearsed("hgraph");
        let forge = bench.adaptor(None).await;
        let (fleet, builder) = Fleet::start(&bench).await;
        let coordinator = bench.coordinator().await;
        let case = Self {
            bench,
            fleet,
            seq: Cell::new(1),
            first: first.clone(),
            _services: [forge, builder, coordinator],
        };
        case.landed(3, &first, None).await;
        case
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
        let row = json!({
            "context": "windows",
            "state": state,
            "by": by,
            "at": "20261224T055500Z",
            "text": "",
            "url": "https://builds.example/1",
        });
        self.bench
            .board
            .lock()
            .unwrap()
            .statuses
            .insert(commit.to_owned(), vec![row]);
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
        let commit = run["commit"].as_str().unwrap().to_owned();
        self.windows(&commit, "success", "windows-check");
        for proof in run["proofs"].as_array().into_iter().flatten() {
            if let Some(id) = proof["build"].as_str() {
                self.fleet.pass(&self.bench, id).await;
            }
        }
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
        let mut env = json!({
            "id": new_id(),
            "kind": "evt.owner.answer",
            "v": 1,
            "time": "20261224T060000Z",
            "sender": sender,
        });
        if let Some(repo) = repo {
            env["about"] = json!({ "repo": repo });
        }
        let whole = json!({ "env": env, "body": body });
        let msg = self.event(whole, "evt.owner.answer.v1");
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

/// Row 4: `override publish` with something missing -> one question naming each missing thing,
/// whatever the setting (`none` or `owner`), including when P1 bugs cannot be read.
#[tokio::test]
async fn row_4_override_publish_asks_with_missing_whatever_the_setting() {
    for (mode, bugs_readable) in [("none", true), ("owner", true), ("none", false)] {
        let case = Case::new(Some(mode)).await;
        case.open_issue(701, "[P1] Slow startup", &["bug"]);
        if !bugs_readable {
            case.bench.board.lock().unwrap().no_label = vec!["bug".into()];
        }
        case.prepare().await;
        // Simulate R10 (`override publish`) setting `proof` and `blockers` aside with `missing`.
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
                    {
                        "name": "blockers", "state": "set_aside",
                        "at": "20261224T060000Z", "override": override_id,
                    },
                ]);
                run["missing"] = json!(["The proof on windows-x86_64 failed."]);
                run["override"] = json!(override_id);
            })
            .await;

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
                .any(|m| m == "The proof on windows-x86_64 failed."),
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

    // Once `tag` step is present, changing approval does not re-ask.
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
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "none");
    assert!(case.questions().is_empty());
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
    case.bench
        .world
        .publish("hgraph", "0.9.42", &case.first, at);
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
    let _running = service::start(hub, preparer, syncer, Installed::new(None))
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
