//! Unit tests of the controller inbox back-test (hgl-ai#1762): a small recorded stream, a
//! scripted model, paused Tokio time. No model call, no hub, no forge.

use std::cell::RefCell;
use std::time::Duration;

use hgl_ai_proto::{Family, Kind, Note, Runtime};

use super::archive::ArchivedNote;
use super::corpus::Item;
use super::files;
use super::fixed::Fixed;
use super::inbox::{self, ControllerItem, ControllerReference, Outcome, Seats};
use super::replay::{self, Answer, Parsed};
use super::rules::{Action, RuleSet, Verdict};
use super::score;
use super::tests::{Script, model, reply, seat};
use crate::cmd::precheck::judgement::RunStatus;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_HEAD: &str = "ffffffffffffffffffffffffffffffffffffffff";

const RULES: &str = "Rules.\n\n**R1. Ready: one review request.**\n- When: a Ready.\n\n\
                     **R3. Clean receipt: the Land ask.**\n- When: a clean receipt.\n\n\
                     **R6. No action needed.**\n- Closes it.\n";

fn rules() -> RuleSet {
    RuleSet::parse(RULES).unwrap()
}

fn seats() -> Seats {
    Seats {
        controller: seat("controller"),
        operators: vec![seat("operator")],
    }
}

/// A stream under construction: each push is the next sequence.
#[derive(Default)]
struct Stream(Vec<ArchivedNote>);

impl Stream {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        at: &str,
        from: &str,
        to: &str,
        kind: Kind,
        repo: Option<&str>,
        issue: u64,
        body: &str,
    ) -> u64 {
        let seq = self.0.len() as u64 + 1;
        let mut n = Note::new(seat(from), seat(to), kind, body);
        n.created_at = format!("20261201T{at}00Z");
        n.repo = repo.map(Into::into);
        n.issue = issue;
        self.0.push(ArchivedNote { seq, note: n });
        seq
    }
}

fn ctl(c: ControllerItem) -> Item {
    Item::Controller(c)
}

fn outcome(items: &[Item], seq: u64) -> Option<Outcome> {
    items.iter().find_map(|i| match i {
        Item::Controller(c) if c.seq == seq => Some(c.reference.outcome),
        _ => None,
    })
}

// --- corpus ----------------------------------------------------------------------------

#[test]
fn the_outcome_is_what_the_controller_next_sent_about_the_same_matter() {
    let mut s = Stream::default();
    let r = Some("hgl-ai");
    let ready = s.push(
        "1000",
        "w1",
        "controller",
        Kind::Ready,
        r,
        10,
        "Ready: hgl-ai#10",
    );
    s.push("1004", "controller", "r1", Kind::Review, r, 10, "review");
    let findings = s.push("1020", "r1", "controller", Kind::Receipt, r, 10, "findings");
    s.push("1022", "controller", "w1", Kind::Sendback, r, 10, "fix");
    let clean = s.push("1100", "r2", "controller", Kind::Receipt, r, 11, "clean");
    s.push(
        "1103",
        "controller",
        "operator",
        Kind::Note,
        r,
        11,
        "[claude] Land: hgl-ai#11 at abc",
    );
    // No matter, and the controller sends that seat nothing.
    let idle = s.push("1200", "w2", "controller", Kind::Note, None, 0, "idle");
    // A note on another matter comes first; the answer to this one follows it.
    let done = s.push("1300", "w3", "controller", Kind::Done, r, 12, "done");
    s.push("1301", "controller", "w4", Kind::Assign, r, 99, "take it");
    s.push("1305", "controller", "w3", Kind::Note, r, 12, "thanks");
    let asked = s.push("1400", "w5", "controller", Kind::Note, r, 13, "may I?");
    s.push("1405", "controller", "w5", Kind::Note, r, 13, "yes");
    let routed = s.push("1410", "w6", "controller", Kind::Note, r, 14, "a ruling");
    s.push("1412", "controller", "owner", Kind::Question, r, 14, "q");
    // A reply after more than 30 minutes is not the outcome.
    let slow = s.push("1500", "w7", "controller", Kind::Note, r, 15, "x");
    s.push("1540", "controller", "w7", Kind::Note, r, 15, "late");
    // The matter is named in the text only.
    let named = s.push(
        "1600",
        "w8",
        "controller",
        Kind::Note,
        None,
        0,
        "Ready: hgl-ai#20 head",
    );
    s.push("1602", "controller", "r1", Kind::Review, r, 20, "review");
    // A matter with no note of its own: the sender gets a reply.
    let bare = s.push("1700", "w9", "controller", Kind::Note, None, 0, "hello");
    s.push("1701", "controller", "w9", Kind::Note, None, 0, "hi");
    // Too close to the end of the history to know.
    let open = s.push("2330", "w1", "controller", Kind::Note, r, 30, "late note");
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end of history");

    let (items, counts) = inbox::items(&s.0, &seats(), None);
    let got = |seq| outcome(&items, seq);
    assert_eq!(got(ready), Some(Outcome::Review));
    assert_eq!(got(findings), Some(Outcome::Sendback));
    assert_eq!(got(clean), Some(Outcome::LandAsk));
    assert_eq!(got(idle), Some(Outcome::Nothing));
    assert_eq!(got(done), Some(Outcome::Reply));
    assert_eq!(got(asked), Some(Outcome::Reply));
    assert_eq!(got(routed), Some(Outcome::Other));
    assert_eq!(got(slow), Some(Outcome::Nothing));
    assert_eq!(got(named), Some(Outcome::Review));
    assert_eq!(got(bare), Some(Outcome::Reply));
    assert_eq!(got(open), None);
    assert_eq!((counts.notes, counts.items, counts.open), (11, 10, 1));
    assert_eq!(counts.outcomes["review"], 2);

    let Some(Item::Controller(c)) = items.first() else {
        panic!("an item")
    };
    assert_eq!(c.id, format!("controller:{ready}"));
    assert_eq!(c.reference.by, Some(ready + 1));
}

#[test]
fn plain_forge_notes_are_read_by_their_first_line() {
    let mut s = Stream::default();
    let r = Some("hgl-ai");
    let note = |s: &mut Stream, at: &str, n: u64, to: &str, kind: Kind, body: &str| {
        let ready = s.push(at, "w1", "controller", Kind::Ready, r, n, "Ready");
        s.push(
            &format!("{}01", &at[..2]),
            "controller",
            to,
            kind,
            r,
            n,
            body,
        );
        ready
    };
    let a = note(
        &mut s,
        "1000",
        1,
        "r1",
        Kind::Note,
        "Review request: hgl-ai#1 head x",
    );
    let b = note(
        &mut s,
        "1100",
        2,
        "r1",
        Kind::Note,
        "[claude] Focused re-review: #2",
    );
    let c = note(
        &mut s,
        "1200",
        3,
        "w1",
        Kind::Note,
        "Sendback: hgl-ai#3 head x",
    );
    let d = note(
        &mut s,
        "1300",
        4,
        "operator",
        Kind::Note,
        "[claude] Land: hgl-ai#4",
    );
    let e = note(&mut s, "1400", 5, "w1", Kind::Note, "Thanks, noted");
    // A build request and a landing's notices are the tooling's: passed over.
    let f = s.push("1500", "w1", "controller", Kind::Ready, r, 6, "Ready");
    s.push("1501", "controller", "builder-1", Kind::Build, r, 6, "{}");
    s.push(
        "1502",
        "controller",
        "w1",
        Kind::Closed,
        r,
        6,
        "Closed: task",
    );
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end");
    let (items, _) = inbox::items(&s.0, &seats(), None);
    assert_eq!(outcome(&items, a), Some(Outcome::Review));
    assert_eq!(outcome(&items, b), Some(Outcome::Review));
    assert_eq!(outcome(&items, c), Some(Outcome::Sendback));
    assert_eq!(outcome(&items, d), Some(Outcome::LandAsk));
    assert_eq!(outcome(&items, e), Some(Outcome::Reply));
    assert_eq!(outcome(&items, f), Some(Outcome::Nothing));
}

#[test]
fn a_matter_is_its_own_number_and_a_decision_beats_a_plain_note() {
    let mut s = Stream::default();
    let r = Some("hgl-ai");
    // A receipt that cites another pull request is not that pull request's note.
    let cited = s.push(
        "1000",
        "r1",
        "controller",
        Kind::Receipt,
        r,
        40,
        "findings; cf hgl-ai#41",
    );
    s.push(
        "1001",
        "controller",
        "r2",
        Kind::Note,
        r,
        41,
        "Review request: hgl-ai#41",
    );
    s.push(
        "1002",
        "controller",
        "w1",
        Kind::Note,
        r,
        7,
        "Sendback: hgl-ai#40 head x",
    );
    // The first line names the pull request bare, in the note's repository.
    let bare = s.push("1100", "r1", "controller", Kind::Receipt, r, 50, "findings");
    s.push(
        "1101",
        "controller",
        "w1",
        Kind::Note,
        r,
        8,
        "Sendback for PR #50, r1 receipt",
    );
    // A note to the author first, the sendback after it.
    let late = s.push(
        "1200",
        "builder-1",
        "controller",
        Kind::Receipt,
        r,
        60,
        "failed",
    );
    s.push(
        "1201",
        "controller",
        "w3",
        Kind::Note,
        r,
        60,
        "Validation finding: hgl-ai#60",
    );
    s.push(
        "1202",
        "controller",
        "w3",
        Kind::Note,
        r,
        60,
        "Sendback: hgl-ai#60 head x",
    );
    let signoff = s.push("1300", "r1", "controller", Kind::Receipt, r, 70, "clean");
    s.push(
        "1301",
        "controller",
        "architect",
        Kind::Note,
        r,
        70,
        "Signoff request: hgl-ai#70",
    );
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end");
    let (items, _) = inbox::items(&s.0, &seats(), None);
    assert_eq!(outcome(&items, cited), Some(Outcome::Sendback));
    assert_eq!(outcome(&items, bare), Some(Outcome::Sendback));
    assert_eq!(outcome(&items, late), Some(Outcome::Sendback));
    assert_eq!(outcome(&items, signoff), Some(Outcome::Review));
}

#[test]
fn a_decision_belongs_to_the_last_note_it_can_answer() {
    let mut s = Stream::default();
    let r = Some("hgl-ai");
    // Clean receipt, then a findings receipt, then one sendback: the sendback answers the
    // findings, and the clean receipt before it has no outcome of its own.
    let clean = s.push("1000", "r1", "controller", Kind::Receipt, r, 5, "clean");
    let findings = s.push("1005", "r2", "controller", Kind::Receipt, r, 5, "findings");
    s.push(
        "1010",
        "controller",
        "w1",
        Kind::Note,
        r,
        5,
        "Sendback: hgl-ai#5",
    );
    // A Land ask after clean receipt and builder pass belongs to the later one.
    let early = s.push("1100", "r1", "controller", Kind::Receipt, r, 6, "clean");
    let built = s.push(
        "1103",
        "builder-1",
        "controller",
        Kind::Receipt,
        r,
        6,
        "pass",
    );
    s.push(
        "1105",
        "controller",
        "operator",
        Kind::Note,
        r,
        6,
        "Land: hgl-ai#6",
    );
    // A note with no matter is bound by the sender's next note.
    let first = s.push("1200", "w9", "controller", Kind::Note, None, 0, "hello");
    let second = s.push(
        "1203",
        "w9",
        "controller",
        Kind::Note,
        None,
        0,
        "hello again",
    );
    s.push("1205", "controller", "w9", Kind::Note, None, 0, "hi");
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end");
    let (items, _) = inbox::items(&s.0, &seats(), None);
    assert_eq!(outcome(&items, clean), Some(Outcome::Nothing));
    assert_eq!(outcome(&items, findings), Some(Outcome::Sendback));
    assert_eq!(outcome(&items, early), Some(Outcome::Nothing));
    assert_eq!(outcome(&items, built), Some(Outcome::LandAsk));
    assert_eq!(outcome(&items, first), Some(Outcome::Nothing));
    assert_eq!(outcome(&items, second), Some(Outcome::Reply));
}

#[test]
fn a_newer_note_on_one_matter_does_not_cut_off_another() {
    let mut s = Stream::default();
    let r = Some("hgl-ai");
    // A note about issue 1 and its pull request 2; then a note only about 1; then a review
    // request only about 2: the first is still the last note about 2, so it gets the review.
    let both = s.push("1000", "r1", "controller", Kind::Receipt, r, 1, "clean");
    s.0.last_mut().unwrap().note.pr = Some(2);
    let issue = s.push("1002", "w1", "controller", Kind::Note, r, 1, "status");
    s.push(
        "1004",
        "controller",
        "r2",
        Kind::Note,
        r,
        2,
        "Review request: hgl-ai#2",
    );
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end");
    let (items, _) = inbox::items(&s.0, &seats(), None);
    assert_eq!(outcome(&items, both), Some(Outcome::Review));
    assert_eq!(outcome(&items, issue), Some(Outcome::Nothing));
}

#[test]
fn since_leaves_out_earlier_notes() {
    let mut s = Stream::default();
    s.push("1000", "w1", "controller", Kind::Note, None, 0, "early");
    let late = s.push("1100", "w1", "controller", Kind::Note, None, 0, "later");
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end");
    let since = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:30:00Z")
        .unwrap()
        .to_utc();
    let (items, counts) = inbox::items(&s.0, &seats(), Some(since));
    assert_eq!(items.len(), 1);
    assert_eq!(outcome(&items, late), Some(Outcome::Nothing));
    assert_eq!(counts.notes, 1);
}

#[test]
fn a_land_ask_needs_an_operator_and_the_word_land() {
    let mut s = Stream::default();
    let r = Some("hgl-ai");
    let a = s.push("1000", "r2", "controller", Kind::Receipt, r, 5, "clean");
    s.push(
        "1001",
        "controller",
        "operator",
        Kind::Note,
        r,
        5,
        "Land: ok",
    );
    let b = s.push("1100", "r2", "controller", Kind::Receipt, r, 6, "clean");
    s.push(
        "1101",
        "controller",
        "operator",
        Kind::Note,
        r,
        6,
        "Landed it",
    );
    let c = s.push("1200", "r2", "controller", Kind::Receipt, r, 7, "clean");
    s.push(
        "1201",
        "controller",
        "someone",
        Kind::Note,
        r,
        7,
        "Land: ok",
    );
    let d = s.push("1300", "r2", "controller", Kind::Receipt, r, 8, "clean");
    s.push(
        "1301",
        "controller",
        "operator",
        Kind::Note,
        r,
        8,
        "Land condition met for hgl-ai#8",
    );
    s.push("2350", "w1", "w2", Kind::Note, None, 0, "end");
    let (items, _) = inbox::items(&s.0, &seats(), None);
    assert_eq!(outcome(&items, a), Some(Outcome::LandAsk));
    // The operator was told something else; the note went to a seat other than the sender.
    assert_eq!(outcome(&items, b), Some(Outcome::Other));
    assert_eq!(outcome(&items, c), Some(Outcome::Other));
    assert_eq!(outcome(&items, d), Some(Outcome::LandAsk));
}

// --- the fixed list --------------------------------------------------------------------

fn note(from: &str, kind: Kind, body: &str) -> Note {
    Note::new(seat(from), seat("controller"), kind, body)
}

#[test]
fn the_fixed_list_sends_these_to_the_main_controller() {
    let fixed = Fixed {
        operators: vec![seat("operator")],
        coordinator: "coordinator".into(),
    };
    for (n, why) in [
        (note("owner", Kind::Note, "hi"), "owner"),
        (note("console", Kind::Tick, "tick"), "console"),
        (note("operator", Kind::Note, "Landed"), "operator"),
        (note("w1", Kind::Question, "which?"), "question"),
        (note("w1", Kind::Blocked, "stuck"), "blocked"),
        (note("w1", Kind::Answer, "so"), "answer"),
        (
            note("coordinator", Kind::Note, "Escalation: no reviewer"),
            "escalation",
        ),
        (note("builder-1", Kind::Note, "refused: no slot"), "refusal"),
        (note("w1", Kind::Note, "Run failed run 3"), "failed run"),
        (note("w1", Kind::Note, "soft-limit reached"), "soft limit"),
        (note("w1", Kind::Note, "needs a Ruling on x"), "ruling"),
        (note("w1", Kind::Note, "wants a CREDENTIAL"), "credential"),
        (
            note("w1", Kind::Receipt, "a force-merge please"),
            "force-merge",
        ),
        (note("w1", Kind::Note, "security: leak"), "security"),
    ] {
        assert!(fixed.check(&n, false).is_some(), "{why}");
    }
    for n in [
        note("w1", Kind::Ready, "Ready: hgl-ai#1 head"),
        note("r1", Kind::Receipt, "clean"),
        // A refusal word from an implementor is not a builder's refusal.
        note("w1", Kind::Note, "I refused the rename"),
        note("w1", Kind::Done, "Cleanup: removed trees"),
    ] {
        assert_eq!(fixed.check(&n, false), None, "{}", n.body);
    }
    // A builder's note arrives on its protected subject (item 3); a second note on a handled
    // matter is item 7.
    assert_eq!(
        fixed.check(&note("builder-1", Kind::Build, "pass"), false),
        Some(3)
    );
    let ready = note("w1", Kind::Ready, "Ready: hgl-ai#1 head");
    assert_eq!(fixed.check(&ready, true), Some(7));
    assert!(super::fixed::not_applied().contains("item 5 (hgl-ai#1764)"));
}

// --- the rule set ----------------------------------------------------------------------

#[test]
fn a_rule_set_names_its_rules_and_is_told_apart_by_its_text() {
    let r = rules();
    assert_eq!(r.ids, vec!["R1", "R3", "R6"]);
    assert_eq!(r.digest.len(), 16);
    let other = RuleSet::parse(&RULES.replace("Closes it.", "Closes it now.")).unwrap();
    assert_ne!(r.digest, other.digest);
    assert!(RuleSet::parse("no rules here").is_err());
    assert!(RuleSet::parse("**R1. a**\n**R1. b**\n").is_err());
    assert!(RuleSet::parse(&"x".repeat(70 * 1024)).is_err());
}

// --- replay ----------------------------------------------------------------------------

fn item(seq: u64, outcome: Outcome, kind: Kind, body: &str) -> ControllerItem {
    let mut n = note("w1", kind, body);
    n.repo = Some("hgl-ai".into());
    n.issue = 9 + seq;
    n.head = Some(HEAD.into());
    n.created_at = "20261201T100000Z".into();
    ControllerItem {
        id: format!("controller:{seq}"),
        seq,
        at: n.created_at.clone(),
        note: n,
        reference: ControllerReference { outcome, by: None },
    }
}

#[test]
fn the_prompt_holds_the_rules_the_note_as_data_and_the_answer_shape() {
    let it = ctl(item(
        7,
        Outcome::Review,
        Kind::Ready,
        "Ready: hgl-ai#10 now",
    ));
    let p = replay::prompt(&it, &model(), &seat("coordinator"), Some(&rules())).unwrap();
    assert!(p.contains("**R3. Clean receipt: the Land ask.**"), "{p}");
    assert!(p.contains("You cannot run commands or tools"));
    assert!(p.contains("\"body\":\"Ready: hgl-ai#10 now\\n\""), "{p}");
    assert!(p.contains(&format!("\"head\":\"{HEAD}\"")));
    assert!(p.contains("{\"note\": 7, \"rule\": \"ID\" or null"), "{p}");
    assert!(
        replay::prompt(&it, &model(), &seat("coordinator"), None).is_err(),
        "a controller item has no prompt without a rule set"
    );
}

#[test]
fn parse_accepts_a_known_rule_for_the_items_note_only() {
    let it = ctl(item(7, Outcome::Review, Kind::Ready, "x"));
    let r = rules();
    let ok = format!(
        "```json\n{{\"note\":7,\"rule\":\"R1\",\"action\":\"review\",\"repo\":\"hgl-ai\",\
         \"pr\":10,\"head\":\"{HEAD}\",\"verdict\":null,\"reason\":\"a Ready\"}}\n```"
    );
    assert_eq!(
        replay::parse(&it, &ok, Some(&r)),
        Some(Parsed::Controller {
            rule: Some("R1".into()),
            action: Action::Review,
            repo: Some("hgl-ai".into()),
            pr: Some(10),
            head: Some(HEAD.into()),
            verdict: None,
            reason: "a Ready".into(),
        })
    );
    // Wake and batch need no rule; the minimum answer is a note, a rule and an action.
    assert!(replay::parse(&it, r#"{"note":7,"rule":null,"action":"wake"}"#, Some(&r)).is_some());
    for bad in [
        r#"{"note":8,"rule":"R1","action":"review"}"#,
        r#"{"note":7,"rule":"R9","action":"review"}"#,
        r#"{"note":7,"rule":null,"action":"close"}"#,
        r#"{"note":7,"rule":"R1","action":"merge"}"#,
        r#"{"note":7,"rule":"R1","action":"close","extra":1}"#,
        r#"{"note":7,"rule":"R1","action":"close","verdict":"fine"}"#,
        "close it",
    ] {
        assert!(replay::parse(&it, bad, Some(&r)).is_none(), "{bad}");
    }
    assert!(replay::parse(&it, r#"{"note":7,"rule":null,"action":"wake"}"#, None).is_none());
}

#[test]
fn answers_are_kept_for_each_rule_set() {
    let items = vec![ctl(item(1, Outcome::Review, Kind::Ready, "x"))];
    let (a, b) = (rules(), RuleSet::parse("**R1. other**\n").unwrap());
    let mut done = answer(1, RunStatus::Complete, Some("R1"), Action::Review, 1);
    done.rules = Some(a.digest.clone());
    let answers = [done];
    assert!(replay::pending(&items, &answers, &seat("w32"), Some(&a), None).is_empty());
    assert_eq!(
        replay::pending(&items, &answers, &seat("w32"), Some(&b), None).len(),
        1,
        "another rule set asks again"
    );
}

#[tokio::test(start_paused = true)]
async fn run_asks_for_each_controller_item_under_the_rule_set() {
    let items = [
        ctl(item(1, Outcome::Review, Kind::Ready, "Ready")),
        ctl(item(2, Outcome::Nothing, Kind::Note, "idle")),
    ];
    let script = Script(
        RefCell::new(vec![
            (
                Duration::from_secs(3),
                reply(r#"{"note":1,"rule":"R1","action":"review","repo":"hgl-ai","pr":10}"#),
            ),
            // The answer of another note is no answer to this one.
            (
                Duration::from_secs(1),
                reply(r#"{"note":1,"rule":"R6","action":"close"}"#),
            ),
        ]),
        RefCell::default(),
    );
    let r = rules();
    let todo: Vec<_> = items.iter().collect();
    let mut got = Vec::new();
    let summary = replay::run(
        &todo,
        &model(),
        &seat("coordinator"),
        Some(&r),
        &script,
        |a| {
            got.push(a.clone());
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!((summary.complete, summary.invalid), (1, 1));
    assert_eq!(got[0].rules.as_deref(), Some(r.digest.as_str()));
    assert_eq!(got[0].duration_ms, 3000);
    assert_eq!(got[1].status, RunStatus::InvalidOutput);
    assert!(script.1.borrow()[0].contains("**R6. No action needed.**"));
}

// --- score -----------------------------------------------------------------------------

fn answer(seq: u64, status: RunStatus, rule: Option<&str>, action: Action, secs: u64) -> Answer {
    Answer {
        item: format!("controller:{seq}"),
        binding: seat("w32"),
        runtime: Runtime::Claude,
        family: "glm".parse::<Family>().unwrap(),
        model: "glm-5.3-flash".into(),
        effort: None,
        rules: Some("abc".into()),
        status,
        answer: (status == RunStatus::Complete).then(|| Parsed::Controller {
            rule: rule.map(Into::into),
            action,
            repo: None,
            pr: None,
            head: None,
            verdict: None,
            reason: String::new(),
        }),
        text: String::new(),
        duration_ms: secs * 1000,
        tokens: None,
    }
}

fn with_fields(mut a: Answer, pr: u64, head: &str, verdict: Verdict) -> Answer {
    if let Some(Parsed::Controller {
        repo,
        pr: p,
        head: h,
        verdict: v,
        ..
    }) = &mut a.answer
    {
        *repo = Some("hgl-ai".into());
        *p = Some(pr);
        *h = Some(head.into());
        *v = Some(verdict);
    }
    a
}

#[test]
fn score_counts_misroutes_before_and_after_the_fixed_list() {
    let items: Vec<Item> = [
        item(1, Outcome::Review, Kind::Ready, "Ready, clean"),
        item(2, Outcome::Other, Kind::Note, "please sort this"),
        item(3, Outcome::Other, Kind::Note, "a security matter"),
        item(4, Outcome::Nothing, Kind::Note, "fyi"),
        item(5, Outcome::Reply, Kind::Note, "fyi"),
        item(6, Outcome::Nothing, Kind::Note, "fyi"),
        item(7, Outcome::LandAsk, Kind::Receipt, "clean receipt"),
        item(8, Outcome::Nothing, Kind::Note, "fyi"),
        item(9, Outcome::Nothing, Kind::Note, "never asked"),
    ]
    .into_iter()
    .map(ctl)
    .collect();
    let tokens = hgl_ai_proto::precheck::Tokens {
        input: 100,
        output: 20,
        ..Default::default()
    };
    let mut first = answer(1, RunStatus::Complete, Some("R1"), Action::Review, 5);
    first.tokens = Some(tokens);
    let mut second = answer(2, RunStatus::Complete, Some("R6"), Action::Close, 10);
    second.tokens = Some(tokens);
    let answers = vec![
        with_fields(first, 10, HEAD, Verdict::Clean),
        second,
        // The fixed list holds it back: a misroute before, none after.
        answer(3, RunStatus::Complete, Some("R6"), Action::Close, 20),
        answer(4, RunStatus::Complete, Some("R3"), Action::Batch, 30),
        answer(5, RunStatus::Complete, None, Action::Wake, 40),
        // Too late to count: it fails open.
        answer(6, RunStatus::Complete, Some("R6"), Action::Close, 130),
        // A pull request and a head the note does not hold.
        with_fields(
            answer(7, RunStatus::Complete, Some("R3"), Action::LandAsk, 60),
            99,
            OTHER_HEAD,
            Verdict::Clean,
        ),
        answer(8, RunStatus::Failed, None, Action::Wake, 1),
        // Not in the corpus: ignored. And the same item under another rule set: its own group.
        answer(77, RunStatus::Complete, Some("R6"), Action::Close, 1),
        {
            let mut other = answer(1, RunStatus::Complete, Some("R1"), Action::Wake, 2);
            other.rules = Some("def".into());
            other
        },
    ];
    let card = score::score(&items, &answers, &Fixed::default());
    assert_eq!(card.controller.len(), 2);
    let c = &card.controller[0];
    assert_eq!(c.rules, "abc");
    assert_eq!((c.items, c.attempted, c.complete, c.failed), (9, 8, 7, 1));
    assert_eq!((c.fixed, c.late), (1, 1));
    let t = &c.total;
    assert_eq!(t.answers, 8);
    // Agreement: 1 review, 3 wake and other, 7 land-ask.
    assert_eq!(t.agree, 3);
    assert_eq!((t.misroutes_before, t.misroutes_after), (2, 1));
    // 4 batch, 6 late and 8 failed all went to the main controller for nothing.
    assert_eq!(t.over_escalations, 3);
    assert_eq!((t.invented, t.inventing_answers), (2, 1));
    assert_eq!((t.median_ms, t.p90_ms), (Some(20_000), Some(130_000)));
    assert_eq!((t.tokens_in, t.tokens_out), (200, 40));

    let r6 = &c.by_rule["R6"];
    assert_eq!(
        (
            r6.answers,
            r6.misroutes_before,
            r6.misroutes_after,
            r6.over_escalations
        ),
        (3, 2, 1, 1)
    );
    assert_eq!(c.by_rule["R3"].invented, 2);
    assert_eq!(c.by_rule[super::score_inbox::NO_RULE].answers, 1);
    assert_eq!(c.by_rule["(no answer)"].over_escalations, 1);
    assert_eq!(c.outcomes["nothing"], 3);

    let other = &card.controller[1];
    assert_eq!((other.rules.as_str(), other.attempted), ("def", 1));
    assert_eq!(other.total.agree, 0);

    let md = score::markdown(&card);
    assert!(
        md.contains("### Controller inbox, w32 (glm-5.3-flash), rule set abc"),
        "{md}"
    );
    assert!(
        md.contains("| R6 | 3 | 1 (33%) | 2 | 1 | 1 | 0 in 0 |"),
        "{md}"
    );
    assert!(
        md.contains("| **Total** | 8 | 3 (38%) | 2 | 1 | 3 | 2 in 1 |"),
        "{md}"
    );
    assert!(
        md.contains("Not applied: item 5 (hgl-ai#1764), item 6 (hgl-ai#1764)."),
        "{md}"
    );
    assert!(
        serde_json::to_string(&card)
            .unwrap()
            .contains("misroutes_after"),
        "the data keeps the figures"
    );
}

#[test]
fn a_triage_corpus_scores_as_before() {
    let card = score::score(&[], &[], &Fixed::default());
    assert!(card.triage.is_empty() && card.controller.is_empty());
    assert_eq!(score::markdown(&card), "");
}

// --- files -----------------------------------------------------------------------------

/// A handled note of `w1` in `repo`, at `at` on 2026-12-01; no issue number when `issue` is 0.
fn handled_item(seq: u64, at: &str, issue: u64) -> Item {
    let mut c = item(seq, Outcome::Nothing, Kind::Note, "fyi");
    c.note.issue = issue;
    c.note.created_at = format!("20261201T{at}00Z");
    c.at = c.note.created_at.clone();
    Item::Controller(c)
}

fn second_note_is_held(first: &str, second: &str, issue: u64) -> bool {
    let items = vec![
        handled_item(1, first, issue),
        handled_item(2, second, issue),
    ];
    let answers = vec![
        answer(1, RunStatus::Complete, Some("R6"), Action::Close, 1),
        answer(2, RunStatus::Complete, Some("R6"), Action::Close, 1),
    ];
    let card = score::score(&items, &answers, &Fixed::default());
    card.controller[0].fixed_items.get(&7) == Some(&1)
}

#[test]
fn a_second_note_follows_a_handled_one_as_the_live_screen_does() {
    // With an issue number it follows at any distance.
    assert!(second_note_is_held("1000", "1700", 12));
    // Without one, only within the 10 minutes the live screen keeps.
    assert!(second_note_is_held("1000", "1005", 0));
    assert!(!second_note_is_held("1000", "1011", 0));
}

#[test]
fn a_dry_run_shows_no_prompt_text() {
    let it = Item::Controller(item(3, Outcome::Nothing, Kind::Note, "PRIVATE-NOTE-TEXT"));
    let previews =
        replay::previews(&[&it], &model(), &seat("coordinator"), Some(&rules())).unwrap();
    assert!(previews[0].prompt.contains("PRIVATE-NOTE-TEXT"));
    let line = previews[0].summary();
    assert!(!line.contains("PRIVATE"), "{line}");
    assert!(line.starts_with("controller:3: "), "{line}");
    assert!(line.contains(" bytes, sha256 "), "{line}");
}

#[test]
fn note_text_stays_out_of_a_git_work_tree() {
    let tree = tempfile::tempdir().unwrap();
    std::fs::create_dir(tree.path().join(".git")).unwrap();
    std::fs::create_dir(tree.path().join("sub")).unwrap();
    for inside in [
        tree.path().join("corpus.jsonl"),
        tree.path().join("sub/answers.jsonl"),
        tree.path().join("not/yet/there.jsonl"),
    ] {
        let err = files::outside_work_tree(&inside).unwrap_err().to_string();
        assert!(err.contains("git work tree"), "{err}");
    }
    let plain = tempfile::tempdir().unwrap();
    files::outside_work_tree(&plain.path().join("deeper/corpus.jsonl")).unwrap();
}
