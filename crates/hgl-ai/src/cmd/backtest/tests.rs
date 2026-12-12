//! Unit tests: a scripted model, a fake hub history and a fake forge; paused Tokio time.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Duration;

use hgl_ai_config::Resolved;
use hgl_ai_gh::forge::IssueSummary;
use hgl_ai_proto::precheck::RunId;
use hgl_ai_proto::{Family, Kind, Note, Runtime, Seat, TaskClass};

use super::archive::{self, ArchivedNote, ArchivedTurn, History};
use super::corpus::{self, Issues, Item, TriageInput, TriageItem, TriageReference};
use super::files::{self, AnswerLog};
use super::fixed::Fixed;
use super::replay::{self, Answer, Ask, Parsed};
use super::score;
use crate::cmd::precheck::judgement::{Model, Reply, RunStatus};

pub(super) fn seat(s: &str) -> Seat {
    Seat::new(s).unwrap()
}

fn note(
    seq: u64,
    kind: Kind,
    to: &str,
    repo: &str,
    issue: u64,
    class: Option<TaskClass>,
) -> ArchivedNote {
    let mut n = Note::new(seat("triage"), seat(to), kind, "body");
    n.created_at = format!("2026120{}T100000Z", 1 + seq % 5);
    n.repo = Some(repo.into());
    n.issue = issue;
    n.class = class;
    ArchivedNote { seq, note: n }
}

pub(super) fn model() -> Model {
    Model {
        seat: seat("w32"),
        binding: Resolved {
            runtime: Runtime::Claude,
            profile: None,
            family: "glm".parse::<Family>().unwrap(),
            model: "glm-5.3-flash".into(),
            effort: None,
        },
    }
}

fn item(issue: u64, class: TaskClass, final_class: TaskClass) -> Item {
    Item::Triage(TriageItem {
        id: format!("triage:hgl-ai#{issue}"),
        at: "2026-12-01T10:00:00Z".into(),
        input: TriageInput {
            repo: "hgl-ai".into(),
            issue,
            title: format!("Issue {issue}"),
            body: "Rename `foo` in crates/a/src/lib.rs; see #7.".into(),
            author: Some("someone".into()),
            filed_at: Some("2026-12-01T09:00:00Z".into()),
        },
        reference: TriageReference {
            class,
            final_class,
            seat: seat("w1"),
            by: seat("triage"),
            seq: issue,
        },
    })
}

// --- files -----------------------------------------------------------------------------

#[test]
fn answer_log_drops_a_torn_last_line_and_cuts_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("answers.jsonl");
    let a = answer(
        "triage:hgl-ai#1",
        RunStatus::Complete,
        Some(TaskClass::Simple),
        10,
    );
    let mut text = serde_json::to_vec(&a).unwrap();
    text.push(b'\n');
    text.extend_from_slice(br#"{"item":"triage:hgl-ai#2","binding""#);
    std::fs::write(&path, &text).unwrap();

    assert_eq!(AnswerLog::read(&path).unwrap(), vec![a.clone()]);
    let mut log = AnswerLog::open(&path).unwrap();
    assert_eq!(log.answers(), std::slice::from_ref(&a));
    let b = answer("triage:hgl-ai#2", RunStatus::Failed, None, 5);
    log.append(&b).unwrap();
    drop(log);
    assert_eq!(AnswerLog::read(&path).unwrap(), vec![a, b]);
}

#[test]
fn a_second_writer_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("answers.jsonl");
    let _first = AnswerLog::open(&path).unwrap();
    let err = AnswerLog::open(&path).err().expect("second writer refused");
    assert!(err.to_string().contains("in use"), "{err}");
}

#[test]
fn lines_round_trip_and_replace_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corpus.jsonl");
    let items = vec![item(1, TaskClass::Simple, TaskClass::Simple)];
    files::write_lines(&path, &items).unwrap();
    files::write_lines(&path, &items).unwrap();
    assert_eq!(files::read_lines::<Item>(&path).unwrap(), items);
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(names.len(), 1, "no temporary file is left");
}

// --- archive ---------------------------------------------------------------------------

struct FakeHub {
    notes: Vec<ArchivedNote>,
    turns: Vec<ArchivedTurn>,
    asked: RefCell<Vec<(&'static str, u64)>>,
}

impl History for FakeHub {
    async fn notes_after(&self, after: u64) -> anyhow::Result<Vec<ArchivedNote>> {
        self.asked.borrow_mut().push(("notes", after));
        Ok(self
            .notes
            .iter()
            .filter(|n| n.seq > after)
            .cloned()
            .collect())
    }
    async fn turns_after(&self, after: u64) -> anyhow::Result<Vec<ArchivedTurn>> {
        self.asked.borrow_mut().push(("turns", after));
        Ok(self
            .turns
            .iter()
            .filter(|t| t.seq > after)
            .cloned()
            .collect())
    }
}

#[tokio::test]
async fn archive_keeps_what_the_hub_expired_and_adds_only_new() {
    let dir = tempfile::tempdir().unwrap();
    let mut hub = FakeHub {
        notes: (1..=3)
            .map(|s| note(s, Kind::Assign, "w1", "hgl-ai", s, Some(TaskClass::Simple)))
            .collect(),
        turns: Vec::new(),
        asked: RefCell::default(),
    };
    let counts = archive::update(&hub, dir.path()).await.unwrap();
    assert_eq!((counts.notes, counts.notes_new), (3, 3));

    // The hub expired 1 and 2 and gained 4: the archive keeps all four, once each.
    hub.notes = vec![
        note(3, Kind::Assign, "w1", "hgl-ai", 3, Some(TaskClass::Simple)),
        note(4, Kind::Assign, "w1", "hgl-ai", 4, Some(TaskClass::Complex)),
    ];
    hub.asked.borrow_mut().clear();
    let counts = archive::update(&hub, dir.path()).await.unwrap();
    assert_eq!((counts.notes, counts.notes_new), (4, 1));
    assert_eq!(*hub.asked.borrow(), vec![("notes", 3), ("turns", 0)]);
    let seqs: Vec<_> = archive::load_notes(dir.path())
        .unwrap()
        .iter()
        .map(|n| n.seq)
        .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
}

#[test]
fn corpus_needs_an_archive() {
    let dir = tempfile::tempdir().unwrap();
    assert!(archive::load_notes(dir.path()).is_err());
}

// --- corpus ----------------------------------------------------------------------------

#[test]
fn triage_takes_the_first_classed_assign_and_raises_the_final_class() {
    let mut landed = note(7, Kind::Landed, "w1", "hgl-ai", 10, None);
    landed.note.pr = Some(20);
    let notes = vec![
        note(1, Kind::Assign, "w1", "hgl-ai", 10, Some(TaskClass::Simple)),
        note(2, Kind::Assign, "w2", "hgl-ai", 11, None),
        note(
            3,
            Kind::Assign,
            "w2",
            "hgl-ai",
            12,
            Some(TaskClass::Standard),
        ),
        // ROLE-15: the sendback names PR 20, the task of issue 10.
        note(
            4,
            Kind::Sendback,
            "w3",
            "hgl-ai",
            20,
            Some(TaskClass::Standard),
        ),
        // A later assign of 12 at a lower class does not lower it.
        note(5, Kind::Assign, "w4", "HGL-AI", 12, Some(TaskClass::Simple)),
        // A sendback with no earlier assign is no triage decision.
        note(
            6,
            Kind::Sendback,
            "w3",
            "hgl-ai",
            30,
            Some(TaskClass::Complex),
        ),
        landed,
    ];
    let got = corpus::triage_decisions(&notes, None);
    let summary: Vec<_> = got
        .iter()
        .map(|(r, n, _, d)| {
            (
                r.as_str(),
                *n,
                d.class,
                d.final_class,
                d.seat.as_str(),
                d.seq,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "hgl-ai",
                10,
                TaskClass::Simple,
                TaskClass::Standard,
                "w1",
                1
            ),
            (
                "hgl-ai",
                12,
                TaskClass::Standard,
                TaskClass::Standard,
                "w2",
                3
            ),
        ]
    );
    let since = chrono::DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
        .unwrap()
        .to_utc();
    let later: Vec<_> = corpus::triage_decisions(&notes, Some(since))
        .into_iter()
        .map(|d| d.1)
        .collect();
    assert_eq!(later, vec![12]);
}

struct FakeForge(BTreeMap<u64, IssueSummary>);

impl Issues for FakeForge {
    async fn issue(&self, _repo: &str, number: u64) -> anyhow::Result<Option<IssueSummary>> {
        Ok(self.0.get(&number).cloned())
    }
}

fn summary(number: u64, pr: bool, body: &str) -> IssueSummary {
    IssueSummary {
        number,
        title: Some(format!("Title {number}")),
        state: "closed".into(),
        is_pull_request: pr,
        labels: vec!["tier-2".into()],
        body: Some(body.into()),
        author: Some("hhenson".into()),
        created_at: Some("2026-12-01T08:00:00Z".into()),
    }
}

#[tokio::test]
async fn triage_corpus_reads_each_issue_and_skips_the_missing_and_pull_requests() {
    let notes = vec![
        note(1, Kind::Assign, "w1", "hgl-ai", 1, Some(TaskClass::Simple)),
        note(2, Kind::Assign, "w1", "hgl-ai", 2, Some(TaskClass::Simple)),
        note(3, Kind::Assign, "w1", "hgl-ai", 3, Some(TaskClass::Complex)),
    ];
    let long = "é".repeat(corpus::MAX_BODY);
    let forge = FakeForge(BTreeMap::from([
        (1, summary(1, false, &long)),
        (3, summary(3, true, "")),
    ]));
    let (items, counts) = corpus::triage(&notes, None, &forge).await.unwrap();
    assert_eq!(
        (
            counts.decisions,
            counts.items,
            counts.missing,
            counts.pull_requests
        ),
        (3, 1, 1, 1)
    );
    let Item::Triage(t) = &items[0] else {
        panic!("a triage item")
    };
    assert_eq!(t.id, "triage:hgl-ai#1");
    assert_eq!(t.input.title, "Title 1");
    assert!(t.input.body.len() <= corpus::MAX_BODY && t.input.body.len() > corpus::MAX_BODY - 2);
    assert_eq!(t.input.author.as_deref(), Some("hhenson"));
    let line = serde_json::to_string(&items[0]).unwrap();
    assert!(
        !line.contains("tier-2"),
        "labels set after filing stay out of the input"
    );
}

// --- replay ----------------------------------------------------------------------------

/// Answers in order; each call advances paused time by its delay.
pub(super) struct Script(
    pub(super) RefCell<Vec<(Duration, anyhow::Result<Reply>)>>,
    pub(super) RefCell<Vec<String>>,
);

impl Ask for Script {
    async fn ask(&self, id: &RunId, prompt: &str) -> anyhow::Result<Reply> {
        assert!(id.valid());
        self.1.borrow_mut().push(prompt.to_owned());
        let (delay, reply) = self.0.borrow_mut().remove(0);
        tokio::time::advance(delay).await;
        reply
    }
}

pub(super) fn reply(text: &str) -> anyhow::Result<Reply> {
    Ok(Reply {
        status: RunStatus::Complete,
        text: text.into(),
        tokens: None,
    })
}

#[tokio::test(start_paused = true)]
async fn run_records_each_answer_with_its_status_and_turn_time() {
    let items: Vec<_> = (1..=4)
        .map(|n| item(n, TaskClass::Simple, TaskClass::Simple))
        .collect();
    let script = Script(
        RefCell::new(vec![
            (
                Duration::from_secs(30),
                reply(
                    "```json\n{\"repo\":\"hgl-ai\",\"issue\":1,\"class\":\"standard\",\"reason\":\"r\"}\n```",
                ),
            ),
            // The wrong issue is not an answer for this item.
            (
                Duration::from_secs(5),
                reply(r#"{"repo":"hgl-ai","issue":9,"class":"simple","reason":"r"}"#),
            ),
            (Duration::from_secs(1), Err(anyhow::anyhow!("hub down"))),
            (
                Duration::from_secs(2),
                Ok(Reply {
                    status: RunStatus::TimedOut,
                    text: String::new(),
                    tokens: None,
                }),
            ),
        ]),
        RefCell::default(),
    );
    let m = model();
    let todo: Vec<_> = items.iter().collect();
    let mut got = Vec::new();
    let summary = replay::run(&todo, &m, &seat("coordinator"), None, &script, |a| {
        got.push(a.clone());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        (
            summary.replayed,
            summary.complete,
            summary.invalid,
            summary.failed,
            summary.timed_out
        ),
        (4, 1, 1, 1, 1)
    );
    assert_eq!(
        got[0].answer,
        Some(Parsed::Triage {
            class: TaskClass::Standard,
            reason: "r".into()
        })
    );
    assert_eq!(got[0].duration_ms, 30_000);
    assert_eq!(got[0].binding.as_str(), "w32");
    assert_eq!(got[0].model, "glm-5.3-flash");
    let statuses: Vec<_> = got.iter().map(|a| a.status).collect();
    assert_eq!(
        statuses,
        vec![
            RunStatus::Complete,
            RunStatus::InvalidOutput,
            RunStatus::Failed,
            RunStatus::TimedOut
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_record_error_stops_the_run() {
    let items = [
        item(1, TaskClass::Simple, TaskClass::Simple),
        item(2, TaskClass::Simple, TaskClass::Simple),
    ];
    let script = Script(
        RefCell::new(vec![
            (Duration::ZERO, reply("{}")),
            (Duration::ZERO, reply("{}")),
        ]),
        RefCell::default(),
    );
    let todo: Vec<_> = items.iter().collect();
    let err = replay::run(&todo, &model(), &seat("coordinator"), None, &script, |_| {
        Err(anyhow::anyhow!("disk full"))
    })
    .await;
    assert!(err.is_err());
    assert_eq!(
        script.1.borrow().len(),
        1,
        "no model call after a lost answer"
    );
}

#[test]
fn pending_skips_answered_items_and_duplicates_and_honours_the_limit() {
    let items = vec![
        item(1, TaskClass::Simple, TaskClass::Simple),
        item(2, TaskClass::Simple, TaskClass::Simple),
        item(2, TaskClass::Simple, TaskClass::Simple),
        item(3, TaskClass::Simple, TaskClass::Simple),
        item(4, TaskClass::Simple, TaskClass::Simple),
    ];
    let mut other = answer("triage:hgl-ai#2", RunStatus::Complete, None, 1);
    other.binding = seat("w7");
    let answers = vec![answer("triage:hgl-ai#1", RunStatus::Failed, None, 1), other];
    let ids: Vec<_> = replay::pending(&items, &answers, &seat("w32"), None, Some(2))
        .iter()
        .map(|i| i.id().to_owned())
        .collect();
    assert_eq!(ids, vec!["triage:hgl-ai#2", "triage:hgl-ai#3"]);
}

#[test]
fn the_prompt_keeps_the_live_shape_and_asks_for_json_only() {
    assert!(replay::skill_triage().starts_with("**Triage.**"));
    assert!(replay::class_rules().contains("**complex**"));
    let p = replay::prompt(
        &item(5, TaskClass::Simple, TaskClass::Simple),
        &model(),
        &seat("coordinator"),
        None,
    )
    .unwrap();
    assert!(p.starts_with("You are seat `triage` (triage) on host `replay`, running claude with glm model `glm-5.3-flash`."), "{p}");
    assert!(p.contains("--- Note 1 of 1: note from coordinator to triage, hgl-ai#5"));
    assert!(p.contains("[coordinator] Intake (ROLE-3)\n- hgl-ai#5: Issue 5"));
    assert!(p.contains(replay::skill_triage()));
    assert!(p.contains(replay::class_rules()));
    assert!(p.contains("You cannot run commands or tools"));
    assert!(p.contains(r#""repo": "hgl-ai", "issue": 5, "class""#));
    assert!(
        p.contains("crates/a/src/lib.rs"),
        "the issue body is in the prompt"
    );
}

#[test]
fn parse_requires_the_items_identity_and_a_known_class() {
    let it = item(5, TaskClass::Simple, TaskClass::Simple);
    let ok = r#"{"repo":"HGL-AI","issue":5,"class":"complex","reason":"x"}"#;
    assert!(replay::parse(&it, ok, None).is_some());
    for bad in [
        r#"{"repo":"hgl-ai","issue":5,"class":"huge","reason":"x"}"#,
        r#"{"repo":"other","issue":5,"class":"simple","reason":"x"}"#,
        r#"{"repo":"hgl-ai","issue":5,"class":"simple","reason":"x","extra":1}"#,
        "Class: simple",
    ] {
        assert!(replay::parse(&it, bad, None).is_none(), "{bad}");
    }
}

// --- score -----------------------------------------------------------------------------

fn answer(item: &str, status: RunStatus, class: Option<TaskClass>, secs: u64) -> Answer {
    Answer {
        item: item.into(),
        binding: seat("w32"),
        runtime: Runtime::Claude,
        family: "glm".parse::<Family>().unwrap(),
        model: "glm-5.3-flash".into(),
        effort: None,
        rules: None,
        status,
        answer: class.map(|class| Parsed::Triage {
            class,
            reason: String::new(),
        }),
        text: String::new(),
        duration_ms: secs * 1000,
        tokens: None,
    }
}

#[test]
fn score_counts_agreement_confusion_times_and_invented_facts() {
    let items = vec![
        item(1, TaskClass::Simple, TaskClass::Simple),
        item(2, TaskClass::Standard, TaskClass::Complex),
        item(3, TaskClass::Complex, TaskClass::Complex),
        item(4, TaskClass::Simple, TaskClass::Simple),
    ];
    let mut first = answer("triage:hgl-ai#1", RunStatus::Failed, None, 99);
    first.binding = seat("w32");
    let mut inventing = answer(
        "triage:hgl-ai#1",
        RunStatus::Complete,
        Some(TaskClass::Simple),
        10,
    );
    inventing.text =
        "Like #7 and #1234 at 3f9e2a1c in crates/a/src/lib.rs and crates/b/src/x.rs".into();
    let answers = vec![
        first, // superseded by the later answer for the same item
        inventing,
        answer(
            "triage:hgl-ai#2",
            RunStatus::Complete,
            Some(TaskClass::Complex),
            20,
        ),
        answer("triage:hgl-ai#3", RunStatus::InvalidOutput, None, 30),
        answer(
            "triage:unknown#9",
            RunStatus::Complete,
            Some(TaskClass::Simple),
            1,
        ),
    ];
    let card = score::score(&items, &answers, &Fixed::default());
    assert_eq!(card.triage.len(), 1);
    let t = &card.triage[0];
    assert_eq!((t.items, t.attempted, t.complete, t.invalid), (4, 3, 2, 1));
    assert_eq!((t.agree, t.agree_final), (1, 2));
    assert_eq!(t.confusion, [[1, 0, 0, 0], [0, 0, 1, 0], [0, 0, 0, 1]]);
    assert_eq!((t.median_ms, t.p90_ms), (Some(20_000), Some(30_000)));
    // #1234, the SHA and crates/b/src/x.rs; #7 and crates/a/src/lib.rs are in the input.
    assert_eq!((t.invented, t.inventing_answers), (3, 1));
    let md = score::markdown(&card);
    assert!(md.contains("| w32 | glm-5.3-flash | 3 of 4 | 1 (33%) | 2 (67%) | 1 | 0 | 0 | 20 | 30 | 3 in 1 answers |"), "{md}");
    assert!(md.contains("| standard | 0 | 0 | 1 | 0 |"), "{md}");
}

#[test]
fn percentile_is_nearest_rank() {
    assert_eq!(score::percentile(&[], 50), None);
    assert_eq!(score::percentile(&[5], 90), Some(5));
    let v: Vec<u64> = (1..=10).collect();
    assert_eq!(score::percentile(&v, 50), Some(5));
    assert_eq!(score::percentile(&v, 90), Some(9));
}

#[test]
fn invented_ignores_plain_words_and_numbers() {
    assert_eq!(score::invented("a decaf deadbeef 1234567 simple", ""), 0);
    assert_eq!(score::invented("see issues/12", "https://f/issues/12"), 0);
}
