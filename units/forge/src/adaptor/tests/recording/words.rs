//! Each decision and each answer of the owner is on its issue (#3968).
use super::binding::skip::{
    fault::{FailReads, Late},
    stall::Stall,
};
use super::*;
use crate::http::{Method, Reply};
use hgl_ai_kit::{About, Answer, Clock, Draft, Handled, Level, Message, Place, Running};
use std::collections::VecDeque;
use std::sync::{Mutex as StdMutex, atomic::Ordering};
use tokio::task::JoinHandle;

const API: &str = "https://forge.example/api/v1";
const LINK: &str = "[thread c-39680001](<https://console.example/#thread/c-39680001>)";
const WRITER: u64 = 7;

#[derive(Default)]
struct Forge {
    /// Each comment: its issue, its author and its text.
    comments: Vec<(u64, u64, String)>,
    /// The answers to the next writes. None: it is done, and the answer is lost.
    answers: VecDeque<Option<u16>>,
    /// The next comment gets no answer and arrives only with [`Forge::arrive`].
    delay: bool,
    in_flight: Option<(u64, u64, String)>,
    posts: usize,
    /// An issue that the forge does not have.
    gone: u64,
    /// The issue of each read.
    reads: Vec<u64>,
}

impl Forge {
    fn arrive(&mut self) {
        self.comments.extend(self.in_flight.take());
    }
}

fn start(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>) -> Arc<Ingress> {
    let state = state.clone();
    let script = Scripted::handler(API, move |req| {
        let mut f = state.lock().unwrap();
        let path = req.url.strip_prefix(API).unwrap();
        let path = path.strip_prefix("/repos/Owner/demo/issues/").unwrap();
        let (issue, rest) = path.split_once('/').unwrap();
        let issue: u64 = issue.parse().unwrap();
        if req.method == Method::Get {
            f.reads.push(issue);
        }
        if f.gone == issue {
            return Ok(Reply::new(404, ""));
        }
        if req.method == Method::Get {
            assert_eq!(rest, "comments?limit=50");
            let rows = f.comments.iter().enumerate().filter(|(_, c)| c.0 == issue);
            let rows: Vec<_> = rows
                .map(|(i, c)| json!({"id":i + 1,"user":{"id":c.1},"body":c.2}))
                .collect();
            let reply = Reply::new(200, json!(rows).to_string());
            return Ok(reply.with_header("x-total-count", rows.len().to_string()));
        }
        assert_eq!((req.method, rest), (Method::Post, "comments"));
        f.posts += 1;
        let answer = f.answers.pop_front();
        if let Some(Some(status)) = answer {
            return Ok(Reply::new(status, "{}"));
        }
        let text = req.body.unwrap()["body"].as_str().unwrap().to_owned();
        if std::mem::take(&mut f.delay) {
            f.in_flight = Some((issue, WRITER, text));
            return Err(crate::resp("POST", "lost reply"));
        }
        f.comments.push((issue, WRITER, text));
        match answer {
            Some(_) => Err(crate::resp("POST", "lost reply")),
            None => Ok(Reply::new(201, "{}")),
        }
    });
    let mut repo = provider(Arc::new(script));
    repo.repo = "demo".into();
    let mut ingress = fixture(Arc::new(bus.connect(ROLE)), repo);
    Arc::get_mut(&mut ingress).unwrap().rows = binding::rows(&["demo"]);
    ingress
}

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    state: Arc<StdMutex<Forge>>,
    ingress: Arc<Ingress>,
    work: Option<JoinHandle<()>>,
    events: u64,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A decision without an issue, a message and a line of the owner's own.
fn decision(id: &str) -> Value {
    json!({"id":id,"thread":"c-39680001","what":"decided","line":"Every two weeks.","by":"deputy"})
}

fn with(mut body: Value, more: Value) -> Value {
    let more = more.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(more);
    body
}

fn on(issue: u64) -> Option<About> {
    Some(About {
        repo: Some("demo".into()),
        issue: Some(issue),
        ..Default::default()
    })
}

fn draft(kind: &str, id: &str, body: Value, about: Option<About>) -> Draft {
    let draft = Draft::new(kind, body).id(id);
    match about {
        Some(about) => draft.about(about),
        None => draft,
    }
}

impl Rig {
    fn new() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::default();
        let ingress = start(&bus, &state);
        let mut rig = Self {
            bus,
            clock,
            state,
            ingress,
            work: None,
            events: 0,
        };
        rig.go();
        rig
    }

    fn go(&mut self) {
        self.work = Some(tokio::spawn(decisions::work(self.ingress.clone())));
    }

    fn stop(&mut self) {
        if let Some(work) = self.work.take() {
            work.abort();
        }
    }

    async fn restart(&mut self) {
        self.stop();
        self.ingress = start(&self.bus, &self.state);
        decisions::load(&self.ingress).await.unwrap();
        self.go();
        self.idle().await;
    }

    /// The program stops, and its next start has a hub whose reads can fail. The worker
    /// does not run yet.
    fn faulty(&mut self) -> Arc<FailReads> {
        self.stop();
        self.ingress = start(&self.bus, &self.state);
        let faults = Arc::new(FailReads::new(self.ingress.hub.clone()));
        Arc::get_mut(&mut self.ingress).unwrap().hub = faults.clone();
        faults
    }

    async fn idle(&self) {
        self.ingress.decisions.idle(self.clock.now()).await;
    }

    async fn later(&self) {
        let wait = DecidedFigures::default().retry_s.into();
        self.clock.advance(chrono::Duration::seconds(wait));
        self.idle().await;
    }

    async fn put(&self, unit: &str, name: &str, value: Value) {
        self.bus
            .connect(unit)
            .doc_create(name, value)
            .await
            .unwrap();
    }

    async fn rule(&self, issue: u64) {
        let rules = json!({"deputy":{"decisions_issue":{"repo":"demo","issue":issue}}});
        self.put("rules", "doc.rules.rules", rules).await;
    }

    /// The rule names another issue now.
    async fn new_rule(&self, issue: u64) {
        self.new_rule_in("demo", issue).await;
    }

    async fn new_rule_in(&self, repo: &str, issue: u64) {
        let hub = self.bus.connect("rules");
        let doc = hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
        let rules = json!({"deputy":{"decisions_issue":{"repo":repo,"issue":issue}}});
        hub.doc_update(&doc.name, rules, doc.revision)
            .await
            .unwrap();
    }

    fn message(&mut self, draft: Draft) -> Message {
        self.events += 1;
        let (mut env, body) = draft.stamp("owner", &self.clock);
        env.time = serde_json::from_value(json!("2026-12-23T16:00:00Z")).unwrap();
        Message {
            env,
            body,
            place: Place::new("EVT", self.events),
        }
    }

    async fn give(&self, m: &Message) -> Handled {
        let done = decisions::handle(&self.ingress, self.ingress.hub.as_ref(), m).await;
        self.idle().await;
        done
    }

    async fn decide(&mut self, event: &str, body: Value) -> Message {
        let m = self.message(draft(decisions::DECIDED, event, body, None));
        assert_eq!(self.give(&m).await, Handled::Done);
        m
    }

    fn forge<T>(&self, f: impl FnOnce(&mut Forge) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// The comments on this issue.
    fn at(&self, issue: u64) -> Vec<String> {
        self.forge(|f| {
            let own = f.comments.iter().filter(|c| c.0 == issue);
            own.map(|c| c.2.clone()).collect()
        })
    }

    fn all(&self) -> usize {
        self.forge(|f| f.comments.len())
    }

    /// What the health check says is owed.
    fn owed(&self) -> Option<String> {
        let check = self.ingress.decisions.check();
        assert_eq!(check.level == Level::Ok, !check.detail.contains("owed"));
        (check.level != Level::Ok).then_some(check.detail)
    }
}

#[track_caller]
fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part:?} is not in\n{text}");
    }
}

/// The integration test gives the same text to a real forge: it notifies nobody there and
/// refers to nothing.
#[tokio::test(start_paused = true)]
async fn a_decision_is_one_comment_that_shows_whose_words_it_holds() {
    let mut rig = Rig::new();
    let thread = json!({"id":"c-39680001","title":"Does @writer fix #3?"});
    rig.put("owner", "doc.owner.thread.c-39680001", thread)
        .await;
    let text = "Yes, @writer.\n```\ncloses #3\n```\nFixes #3";
    let more = json!({"issue":"demo#12","line":"@writer closes #3",
        "message":{"id":"m-1","text":text,"at":"20261223T155800Z","handle":"owner-a"}});
    let m = rig.decide("e-1", with(decision("dec-1"), more)).await;
    let shown = include_str!("../../../../tests/fixtures/decision.md");
    let marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-1"));
    assert_eq!(rig.at(12), [format!("{}\n\n{marker}", shown.trim_end())]);
    assert_eq!(rig.ingress.find.take_heard(), [("demo".to_owned(), 12)]);
    // The same event again, here and after a stop.
    assert_eq!(rig.give(&m).await, Handled::Done);
    rig.restart().await;
    assert_eq!(rig.give(&m).await, Handled::Done);
    assert_eq!(rig.all(), 1);
    assert_eq!(rig.owed(), None);
}

#[tokio::test(start_paused = true)]
async fn a_line_of_the_owners_own_is_not_marked_as_unconfirmed() {
    let mut rig = Rig::new();
    let more = json!({"issue":"demo#12","by":"owner",
        "replaces":{"thread":"q-0badc0de","id":"dec-0"}});
    rig.decide("e-1", with(decision("dec-1"), more)).await;
    let text = rig.at(12).remove(0);
    let replaced = "It replaces the decision `dec-0` of thread q-0badc0de.";
    let own = "The decision in one line, in the owner's words:";
    has(
        &text,
        &[own, replaced, "The event has no message of the owner."],
    );
    assert!(!text.contains("confirmed"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn an_answer_shows_the_question_the_option_and_the_owners_words() {
    let mut rig = Rig::new();
    let thread = json!({"id":"q-0123abcd","title":"The cadence","question":"How often, @writer?",
        "seat":"impl-demo#12","options":[{"label":"a","line":"Weekly"},{"label":"b","line":"Fixes #3"}]});
    rig.put("owner", "doc.owner.thread.q-0123abcd", thread)
        .await;
    let answer = |more: Value| with(json!({"id":"q-0123abcd","type":"answer"}), more);
    for (event, body, parts) in [
        (
            "e-1",
            answer(
                json!({"choice":"option","option":"b","note":"not on Fridays","handle":"owner-a"}),
            ),
            &[
                "**Answer of the owner (owner-a)**, 2026-12-23 16:00 UTC",
                "in [thread q-0123abcd](<https://console.example/#thread/q-0123abcd>).",
                "> ```text\n> The cadence\n> ```",
                "The question, as impl-demo#12 asked it:\n\n> ```text\n> How often, @writer?\n> ```",
                "The owner took option `b`.",
                "in the asker's words:\n\n> ```text\n> Fixes #3\n> ```",
                "own words, the note:\n\n> ```text\n> not on Fridays\n> ```",
            ][..],
        ),
        (
            "e-2",
            answer(json!({"choice":"other","text":"Neither.","relayed":true})),
            &[
                "The operator relayed it.",
                "none of the options",
                "own words, the answer:\n\n> ```text\n> Neither.\n> ```",
            ][..],
        ),
        (
            "e-3",
            answer(json!({"choice":"accept","option":"a"})),
            &["accepted the suggestion, option `a`", "> Weekly\n"][..],
        ),
        (
            "e-4",
            answer(json!({"choice":"reject"})),
            &["The owner rejected it."][..],
        ),
    ] {
        let m = rig.message(draft(decisions::ANSWER, event, body, on(12)));
        assert_eq!(rig.give(&m).await, Handled::Done);
        has(&rig.at(12).pop().unwrap(), parts);
    }
    assert_eq!(rig.all(), 4);
}

#[tokio::test(start_paused = true)]
async fn one_that_states_no_issue_goes_where_the_rules_say_and_is_owed_without_them() {
    let mut rig = Rig::new();
    rig.decide("e-1", decision("dec-1")).await;
    let body = json!({"id":"q-0123abcd","type":"answer","choice":"reject"});
    let m = rig.message(draft(decisions::ANSWER, "e-2", body, None));
    assert_eq!(rig.give(&m).await, Handled::Done);
    assert_eq!(rig.all(), 0);
    let owed = rig.owed().unwrap();
    has(
        &owed,
        &["decision (event e-1)", "deputy.decisions_issue", "1 more"],
    );
    rig.restart().await;
    assert!(rig.owed().is_some());
    rig.rule(30).await;
    rig.later().await;
    let texts = rig.at(30);
    assert_eq!((texts.len(), rig.all()), (2, 2));
    has(&texts[0], &["`dec-1`", "as the rules say"]);
    has(&texts[1], &["**Answer of the owner**"]);
    assert_eq!(rig.owed(), None);
}

#[tokio::test(start_paused = true)]
async fn a_rule_that_names_a_missing_issue_can_be_put_right() {
    let mut rig = Rig::new();
    rig.forge(|f| f.gone = 31);
    rig.rule(31).await;
    rig.decide("e-1", decision("dec-1")).await;
    has(&rig.owed().unwrap(), &["demo#31 could not be read"]);
    rig.new_rule(30).await;
    rig.later().await;
    assert_eq!((rig.at(30).len(), rig.owed()), (1, None));
}

#[tokio::test(start_paused = true)]
async fn a_correction_of_the_issue_is_on_both_and_a_strike_names_the_decision() {
    let mut rig = Rig::new();
    let body = with(decision("dec-1"), json!({"issue":"demo#12"}));
    rig.decide("e-1", body.clone()).await;
    let line = json!({"what":"corrected","line":"Every three weeks.","by":"owner"});
    rig.decide("e-2", with(body.clone(), line)).await;
    assert_eq!((rig.at(12).len(), rig.all()), (2, 2));
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    rig.decide("e-3", with(body.clone(), moved)).await;
    let (old, new) = (rig.at(12), rig.at(13));
    assert_eq!((old.len(), new.len()), (3, 1));
    assert_eq!(old[2], new[0]);
    let told = "It was recorded on demo#12. It is now about demo#13.";
    has(
        &new[0],
        &["**Correction of the owner's decision `dec-1`**", told],
    );
    let struck = json!({"what":"struck","issue":"demo#13"});
    rig.decide("e-4", with(body, struck)).await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (3, 2));
    has(
        &rig.at(13)[1],
        &[
            "struck the decision `dec-1`",
            "as it was",
            "> Every two weeks.",
        ],
    );
}

#[tokio::test(start_paused = true)]
async fn a_correction_that_gives_the_first_issue_is_also_where_the_rules_put_it() {
    let mut rig = Rig::new();
    rig.rule(30).await;
    rig.decide("e-1", decision("dec-1")).await;
    let given = json!({"what":"corrected","issue":"demo#13"});
    rig.decide("e-2", with(decision("dec-1"), given)).await;
    assert_eq!((rig.at(30).len(), rig.at(13).len()), (2, 1));
    // Another decision was never there.
    let other = json!({"what":"corrected","issue":"demo#13"});
    rig.decide("e-3", with(decision("dec-2"), other)).await;
    assert_eq!((rig.at(30).len(), rig.at(13).len()), (2, 2));
}

#[tokio::test(start_paused = true)]
async fn a_correction_reaches_its_issue_though_the_wrong_one_cannot_be_written() {
    // One that the forge does not have, and one in a repository with no row.
    for wrong in ["demo#31", "other#12"] {
        let mut rig = Rig::new();
        rig.forge(|f| f.gone = 31);
        let moved = json!({"what":"corrected","issue":"demo#13","was_issue":wrong});
        rig.decide("e-1", with(decision("dec-1"), moved)).await;
        assert_eq!((rig.at(13).len(), rig.all()), (1, 1), "{wrong}");
        has(&rig.owed().unwrap(), &["event e-1", wrong]);
        // The issue that has it is free for the next one, also after a restart.
        let next = |id| with(decision(id), json!({"issue":"demo#13"}));
        rig.decide("e-2", next("dec-2")).await;
        assert_eq!(rig.at(13).len(), 2, "{wrong}");
        rig.restart().await;
        rig.decide("e-3", next("dec-3")).await;
        rig.later().await;
        assert_eq!((rig.at(13).len(), rig.all()), (3, 3), "{wrong}");
        has(&rig.owed().unwrap(), &["event e-1", "0 more"]);
    }
}

#[tokio::test(start_paused = true)]
async fn one_that_waits_on_one_of_its_issues_is_tried_once_in_each_pause() {
    let mut rig = Rig::new();
    rig.forge(|f| f.gone = 31);
    rig.decide("e-1", with(decision("dec-1"), json!({"issue":"demo#31"})))
        .await;
    for (event, id, issue) in [("e-2", "dec-2", "demo#13"), ("e-3", "dec-3", "demo#14")] {
        let moved = json!({"what":"corrected","issue":issue,"was_issue":"demo#31"});
        rig.decide(event, with(decision(id), moved)).await;
    }
    assert_eq!((rig.at(13).len(), rig.at(14).len()), (1, 1));
    for _ in 0..3 {
        rig.forge(|f| f.reads.clear());
        rig.later().await;
        let mut reads = rig.forge(|f| f.reads.clone());
        reads.sort_unstable();
        assert_eq!(reads, [13, 14, 31]);
    }
    has(&rig.owed().unwrap(), &["event e-1", "2 more"]);
    rig.forge(|f| f.gone = 0);
    rig.later().await;
    let texts = rig.at(31);
    assert_eq!((texts.len(), rig.all(), rig.owed()), (3, 5, None));
    for (text, id) in texts.iter().zip(["`dec-1`", "`dec-2`", "`dec-3`"]) {
        has(text, &[id]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_correction_holds_also_after_the_events_stream_was_made_again() {
    let mut rig = Rig::new();
    rig.events = 900;
    rig.decide("e-1", with(decision("dec-1"), json!({"issue":"demo#12"})))
        .await;
    // Its places count from the start again.
    rig.bus.remake_stream("EVT");
    rig.events = 0;
    let moved = json!({"what":"corrected","issue":"demo#13"});
    rig.decide("e-2", with(decision("dec-1"), moved)).await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (2, 1));
    let struck = json!({"what":"struck","issue":"demo#13"});
    rig.decide("e-3", with(decision("dec-1"), struck)).await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (2, 2));
    for text in rig.at(13) {
        assert!(!text.contains("newest word"), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_corrected_and_struck_where_it_is() {
    // What unit `owner` derives from the answer's message `m-1`.
    const EVENT: &str = "cc9a4257b4dc5860c6017359f2a025ee";
    const MADE: &str = "d-03613808ad97";
    let corrected = json!({"what":"corrected","issue":"demo#13"});
    for (more, there) in [(corrected, 13), (json!({"what":"struck"}), 31)] {
        let mut rig = Rig::new();
        rig.rule(30).await;
        // Another decision rests on the same message.
        let row = |id: &str, by: &str| json!({"id":id,"at":"20261223T155800Z","line":"Rejected.","by":by,"message":"m-1"});
        let rows = [row("d-ffffffffffff", "deputy"), row(MADE, "owner")];
        let thread = json!({"id":"q-0123abcd","title":"The cadence","decisions":rows});
        rig.put("owner", "doc.owner.thread.q-0123abcd", thread)
            .await;
        let body = json!({"id":"q-0123abcd","type":"answer","choice":"reject"});
        let m = rig.message(draft(decisions::ANSWER, EVENT, body, None));
        assert_eq!(rig.give(&m).await, Handled::Done);
        has(&rig.at(30)[0], &[&format!("It is the decision `{MADE}`.")]);
        rig.new_rule(31).await;
        let later = with(decision(MADE), json!({"thread":"q-0123abcd"}));
        rig.decide("e-2", with(later, more)).await;
        assert_eq!((rig.at(30).len(), rig.at(there).len()), (2, 1));
        assert_eq!((rig.all(), rig.owed()), (3, None));
        has(&rig.at(30)[1], &[&format!("decision `{MADE}`**")]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_correction_of_the_line_does_not_say_that_the_issue_changed() {
    let mut rig = Rig::new();
    rig.rule(30).await;
    rig.decide("e-1", decision("dec-1")).await;
    rig.new_rule(31).await;
    let line = json!({"what":"corrected","line":"Every three weeks."});
    rig.decide("e-2", with(decision("dec-1"), line)).await;
    assert_eq!((rig.at(30).len(), rig.at(31).len()), (2, 1));
    let text = rig.at(31).remove(0);
    let now = "It states no issue, so it is now recorded on demo#31, as the rules say.";
    has(&text, &["It was recorded on demo#30.", now]);
    assert!(!text.contains("now about"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_later_one_does_not_pass_a_correction_on_the_old_issue() {
    let mut rig = Rig::new();
    rig.rule(30).await;
    rig.decide("e-1", decision("dec-1")).await;
    // The event does not say that the decision is on demo#30.
    rig.forge(|f| f.gone = 30);
    let given = json!({"what":"corrected","issue":"demo#13"});
    rig.decide("e-2", with(decision("dec-1"), given)).await;
    rig.forge(|f| f.gone = 0);
    rig.decide("e-3", with(decision("dec-3"), json!({"issue":"demo#30"})))
        .await;
    assert_eq!((rig.at(30).len(), rig.at(13).len()), (1, 1));
    rig.later().await;
    let texts = rig.at(30);
    assert_eq!((texts.len(), rig.owed()), (3, None));
    has(&texts[1], &["Correction", "`dec-1`"]);
    has(&texts[2], &["`dec-3`"]);
}

/// The document that says where the decision has its last comment.
fn place_of(id: &str) -> String {
    let decision = crate::fact::digest(&("c-39680001", id));
    format!("doc.forge.decided.{decision}")
}

#[tokio::test(start_paused = true)]
async fn a_later_one_does_not_pass_a_correction_while_the_hub_cannot_be_read() {
    // Each document that the first try of the correction reads.
    let recorded = format!("doc.forge.recorded.{}", crate::fact::digest(&"e-2"));
    for name in [place_of("dec-1"), recorded, "doc.rules.rules".to_owned()] {
        let mut rig = Rig::new();
        rig.rule(30).await;
        rig.decide("e-1", decision("dec-1")).await;
        let doc = rig.ingress.hub.doc_get(&place_of("dec-1")).await;
        assert!(doc.unwrap().is_some());
        let faults = rig.faulty();
        // The event does not say that the decision is on demo#30.
        let given = json!({"what":"corrected","issue":"demo#13"});
        let given = with(decision("dec-1"), given);
        let given = rig.message(draft(decisions::DECIDED, "e-2", given, None));
        let next = with(decision("dec-3"), json!({"issue":"demo#30"}));
        let next = rig.message(draft(decisions::DECIDED, "e-3", next, None));
        for m in [&given, &next] {
            let done = decisions::handle(&rig.ingress, rig.ingress.hub.as_ref(), m).await;
            assert_eq!(done, Handled::Done);
        }
        faults.reads.lock().unwrap().push_back(name.clone());
        rig.go();
        rig.idle().await;
        assert!(faults.reads.lock().unwrap().is_empty(), "{name}");
        assert_eq!((rig.at(30).len(), rig.at(13).len()), (1, 0), "{name}");
        rig.later().await;
        let texts = rig.at(30);
        assert_eq!((texts.len(), rig.owed()), (3, None), "{name}");
        has(&texts[1], &["Correction", "`dec-1`"]);
        has(&texts[2], &["`dec-3`"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_correction_holds_the_issue_that_an_earlier_one_gets_only_later() {
    let mut rig = Rig::new();
    let faults = rig.faulty();
    rig.go();
    // Without the rule nothing says that the decision goes to demo#30.
    rig.decide("e-1", decision("dec-1")).await;
    let given = json!({"what":"corrected","issue":"demo#13"});
    rig.decide("e-2", with(decision("dec-1"), given)).await;
    rig.rule(30).await;
    rig.decide("e-3", with(decision("dec-3"), json!({"issue":"demo#30"})))
        .await;
    assert_eq!(rig.all(), 0);
    // The first is written, and then the correction's own document cannot be read.
    let recorded = format!("doc.forge.recorded.{}", crate::fact::digest(&"e-2"));
    faults.reads.lock().unwrap().push_back(recorded);
    rig.later().await;
    assert!(faults.reads.lock().unwrap().is_empty());
    assert_eq!((rig.at(30).len(), rig.all()), (1, 1));
    rig.later().await;
    let texts = rig.at(30);
    assert_eq!((texts.len(), rig.at(13).len(), rig.owed()), (3, 1, None));
    has(&texts[1], &["Correction", "`dec-1`"]);
    has(&texts[2], &["`dec-3`"]);
}

#[tokio::test(start_paused = true)]
async fn each_issue_has_its_own_order() {
    let mut rig = Rig::new();
    rig.forge(|f| f.answers = [Some(403)].into());
    for (event, id, issue) in [
        ("e-1", "dec-1", "demo#12"),
        ("e-2", "dec-2", "demo#12"),
        ("e-3", "dec-3", "demo#13"),
    ] {
        rig.decide(event, with(decision(id), json!({"issue":issue})))
            .await;
    }
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (0, 1));
    has(
        &rig.owed().unwrap(),
        &["on demo#12 (event e-1)", "HTTP 403", "1 more"],
    );
    rig.later().await;
    let texts = rig.at(12);
    assert_eq!(texts.len(), 2);
    has(&texts[0], &["`dec-1`"]);
    has(&texts[1], &["`dec-2`"]);
    assert_eq!(rig.owed(), None);
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_or_a_stop_makes_no_second_comment() {
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    let body = with(decision("dec-1"), moved);
    // Of the forge, on the first issue and on the second.
    for answers in [vec![None], vec![Some(403)]] {
        for restart in [false, true] {
            let mut rig = Rig::new();
            rig.forge(|f| f.answers = answers.clone().into());
            rig.decide("e-1", body.clone()).await;
            assert!(rig.owed().is_some());
            // The comment can be there without an answer, so the copy of the issues looks.
            let heard = rig.ingress.find.take_heard();
            assert_eq!(heard, [12, 13].map(|n| ("demo".to_owned(), n)));
            if restart {
                rig.restart().await;
            } else {
                rig.later().await;
            }
            assert_eq!((rig.at(12).len(), rig.at(13).len()), (1, 1));
            assert_eq!(rig.owed(), None);
        }
    }
    // Of the hub, at each write of the event's document after it is saved.
    for after in [1, 2] {
        let mut rig = Rig::new();
        let doc = format!("doc.forge.recorded.{}", crate::fact::digest(&"e-1"));
        rig.bus.cut(&doc, after);
        rig.decide("e-1", body.clone()).await;
        assert!(rig.owed().is_some());
        rig.restart().await;
        assert_eq!((rig.at(12).len(), rig.at(13).len()), (1, 1), "{after}");
    }
}

/// The second event is an answer that makes no known decision.
fn on_twelve(rig: &mut Rig, kind: &str) -> Message {
    if kind == decisions::DECIDED {
        let body = with(decision("dec-1"), json!({"issue":"demo#12"}));
        return rig.message(draft(kind, "e-1", body, None));
    }
    let body = json!({"id":"q-0123abcd","type":"answer","choice":"reject"});
    rig.message(draft(kind, "e-1", body, on(12)))
}

#[tokio::test(start_paused = true)]
async fn a_delayed_comment_commit_survives_retry_and_restart_without_a_second_post() {
    for kind in [decisions::DECIDED, decisions::ANSWER] {
        for restart in [false, true] {
            let mut rig = Rig::new();
            rig.forge(|f| f.delay = true);
            let m = on_twelve(&mut rig, kind);
            assert_eq!(rig.give(&m).await, Handled::Done);
            // Another one on the issue keeps its place behind it.
            let next = with(decision("dec-2"), json!({"issue":"demo#12"}));
            rig.decide("e-2", next).await;
            rig.later().await;
            if restart {
                rig.restart().await;
            }
            assert_eq!(rig.forge(|f| f.posts), 1, "{kind}");
            has(&rig.owed().unwrap(), &["(event e-1)", "does not say yet"]);
            rig.forge(Forge::arrive);
            rig.later().await;
            assert_eq!((rig.forge(|f| f.posts), rig.owed()), (2, None), "{kind}");
            let texts = rig.at(12);
            assert_eq!(texts.len(), 2, "{kind}");
            has(&texts[0], &[&crate::fact::digest(&"e-1")]);
            has(&texts[1], &["`dec-2`"]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_comment_that_never_arrived_is_sent_again_after_settlement() {
    for kind in [decisions::DECIDED, decisions::ANSWER] {
        let mut rig = Rig::new();
        rig.forge(|f| f.delay = true);
        let m = on_twelve(&mut rig, kind);
        rig.give(&m).await;
        let settle = i64::from(WriteFigures::default().settle_s);
        rig.clock.advance(chrono::Duration::seconds(settle - 1));
        rig.restart().await;
        assert_eq!(rig.forge(|f| f.posts), 1, "{kind}");
        rig.later().await;
        assert_eq!(rig.forge(|f| f.posts), 2, "{kind}");
        assert_eq!((rig.at(12).len(), rig.owed()), (1, None), "{kind}");
    }
}

/// The answer of its own issue is lost, and the other one refuses it until later.
#[tokio::test(start_paused = true)]
async fn a_comment_that_was_seen_once_is_not_sent_again_without_its_marker() {
    let mut rig = Rig::new();
    rig.forge(|f| f.answers = [None, Some(403), Some(403)].into());
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    rig.decide("e-1", with(decision("dec-1"), moved)).await;
    rig.later().await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (0, 1));
    rig.forge(|f| f.comments[0].2 = "Edited.".into());
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    rig.idle().await;
    assert_eq!((rig.at(12).len(), rig.owed()), (1, None));
    assert_eq!(rig.at(13), ["Edited."]);
}

/// The hub does not save that the forge took it, and the other issue cannot be read yet.
#[tokio::test(start_paused = true)]
async fn an_accepted_comment_whose_save_fails_is_not_sent_again_without_its_marker() {
    let mut rig = Rig::new();
    let marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-1"));
    let key = crate::fact::digest(&("demo", 12, &marker));
    let key = format!("doc.forge.comment.{key}");
    rig.bus.cut(&key, 1);
    rig.forge(|f| f.gone = 13);
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    rig.decide("e-1", with(decision("dec-1"), moved)).await;
    let hub = rig.ingress.hub.clone();
    let saved = async || hub.doc_get(&key).await.unwrap().unwrap().value["answered"] == true;
    assert_eq!((rig.at(12).len(), saved().await), (1, false));
    rig.forge(|f| f.comments[0].2 = "Edited.".into());
    // The next try saves it.
    rig.later().await;
    assert_eq!((rig.forge(|f| f.posts), saved().await), (1, true));
    // And one after the time in which a lost one can arrive sends nothing either.
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    rig.idle().await;
    assert_eq!(rig.forge(|f| f.posts), 1);
    has(&rig.owed().unwrap(), &["event e-1"]);
    rig.forge(|f| f.gone = 0);
    rig.later().await;
    assert_eq!(rig.at(12), ["Edited."]);
    assert_eq!((rig.at(13).len(), rig.owed()), (1, None));
}

/// The stop comes while the request is out, so when it went is not saved.
#[tokio::test(start_paused = true)]
async fn a_stop_before_the_time_of_a_send_is_saved_counts_from_the_next_start() {
    let mut rig = Rig::new();
    let marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-1"));
    let key = crate::fact::digest(&("demo", 12, &marker));
    rig.bus.cut(&format!("doc.forge.comment.{key}"), 1);
    rig.forge(|f| f.delay = true);
    let m = on_twelve(&mut rig, decisions::ANSWER);
    rig.give(&m).await;
    let settle = i64::from(WriteFigures::default().settle_s);
    rig.clock.advance(chrono::Duration::seconds(settle));
    rig.restart().await;
    rig.clock.advance(chrono::Duration::seconds(settle - 1));
    rig.idle().await;
    assert_eq!(rig.forge(|f| f.posts), 1);
    rig.later().await;
    assert_eq!((rig.forge(|f| f.posts), rig.at(12).len()), (2, 1));
}

#[tokio::test(start_paused = true)]
async fn only_the_adaptors_own_comment_counts_as_written() {
    let mut rig = Rig::new();
    let marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-1"));
    rig.forge(|f| f.comments = vec![(12, 8, marker)]);
    rig.decide("e-1", with(decision("dec-1"), json!({"issue":"demo#12"})))
        .await;
    assert_eq!(rig.at(12).len(), 2);
}

/// `req.forge.write` posts such texts by the same account, with a last line of its own.
#[tokio::test(start_paused = true)]
async fn a_text_of_another_that_holds_the_marker_does_not_count_as_written() {
    let mut rig = Rig::new();
    let marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-1"));
    let texts = [
        format!("It says {marker} there.\n\n<!-- hgl-ai-key:a -->\n"),
        format!("The whole comment:\n\n{marker}\n\n<!-- hgl-ai-key:b -->\n"),
        format!("> {marker}"),
    ];
    rig.forge(|f| {
        f.comments = texts.map(|text| (12, WRITER, text)).into();
        f.answers = [None].into();
    });
    rig.decide("e-1", with(decision("dec-1"), json!({"issue":"demo#12"})))
        .await;
    assert_eq!(rig.at(12).len(), 4);
    has(&rig.at(12)[3], &["`dec-1`"]);
    // The answer was lost, and its own comment is found.
    assert!(rig.owed().is_some());
    rig.later().await;
    assert_eq!((rig.at(12).len(), rig.owed()), (4, None));
}

#[tokio::test(start_paused = true)]
async fn an_existing_comment_with_the_old_url_is_neither_edited_nor_reposted() {
    let mut rig = Rig::new();
    let d_marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-1"));
    let a_marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"e-2"));
    let old_decision = format!(
        "**Decision of the owner `dec-1`**, 2026-12-23 16:00 UTC, in \
         [thread c-39680001](<https://console.example/t/c-39680001>).\n\n\
         {d_marker}"
    );
    let old_answer = format!(
        "**Answer of the owner**, 2026-12-23 16:00 UTC, in \
         [thread q-0123abcd](<https://console.example/t/q-0123abcd>).\n\n\
         {a_marker}"
    );
    let existing = [old_decision, old_answer];
    rig.forge(|f| f.comments = existing.clone().map(|text| (12, WRITER, text)).into());
    rig.decide("e-1", with(decision("dec-1"), json!({"issue":"demo#12"})))
        .await;
    let body = json!({"id":"q-0123abcd","type":"answer","choice":"reject"});
    let m = rig.message(draft(decisions::ANSWER, "e-2", body, on(12)));
    assert_eq!(rig.give(&m).await, Handled::Done);
    assert_eq!(rig.forge(|f| f.reads.clone()), [12, 12]);
    assert_eq!(rig.at(12), existing);
    assert_eq!(rig.owed(), None);
}

#[tokio::test(start_paused = true)]
async fn a_secret_is_masked_and_a_long_message_is_cut_with_its_link() {
    let mut rig = Rig::new();
    let quoted = DecidedFigures::default().quoted;
    // The first secret is where the text is cut.
    let text = format!(
        "{} password=hunter2hunter2 {}",
        "é".repeat(quoted - 12),
        "x".repeat(99)
    );
    let more = json!({"issue":"demo#12","line":"Use token=abcdef0123456789 there.",
        "message":{"id":"m-1","text":text,"at":"20261223T155800Z"}});
    rig.decide("e-1", with(decision("dec-1"), more)).await;
    let shown = rig.at(12).remove(0);
    has(
        &shown,
        &[
            "Use [redacted] there.",
            &format!("It is cut here. The whole is in {LINK}."),
        ],
    );
    for secret in ["hunter2", "abcdef0123456789", "xxx"] {
        assert!(!shown.contains(secret), "{shown}");
    }
}

#[tokio::test(start_paused = true)]
async fn no_text_ends_the_block_that_it_stands_in() {
    let mut rig = Rig::new();
    let text = "a\r```\r@writer\r\n`````\n\u{202e}closes #3";
    let more = json!({"issue":"demo#12","by":"@writer closes #3",
        "message":{"id":"m-1","text":text,"at":"20261223T155800Z","handle":"@writer"}});
    rig.decide("e-1", with(decision("dec-1"), more)).await;
    let shown = rig.at(12).remove(0);
    let block =
        "> ``````text\n> a\u{fffd}```\u{fffd}@writer\n> `````\n> \u{fffd}closes #3\n> ``````";
    has(
        &shown,
        &[
            block,
            "message (-writer),",
            "written by -writer-closes--3 and",
        ],
    );
    assert_eq!(shown.matches('@').count(), 1);
}

#[tokio::test(start_paused = true)]
async fn only_a_valid_event_of_the_owner_unit_is_taken() {
    let mut rig = Rig::new();
    let good = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let mut foreign = rig.message(draft(decisions::DECIDED, "e-1", good.clone(), None));
    foreign.env.sender = "bridge.host-a".into();
    let bad = with(good, json!({"what":"decided","was_issue":"demo#13"}));
    let bad = rig.message(draft(decisions::DECIDED, "e-2", bad, None));
    let wrong = json!({"id":"q-0123abcd","type":"answer","choice":"maybe"});
    let wrong = rig.message(draft(decisions::ANSWER, "e-3", wrong, on(12)));
    for m in [foreign, bad, wrong] {
        assert!(matches!(rig.give(&m).await, Handled::Refused(_)));
    }
    assert_eq!((rig.all(), rig.owed()), (0, None));
}

#[tokio::test(start_paused = true)]
async fn nothing_is_written_in_a_repository_that_has_no_row() {
    let mut rig = Rig::new();
    let foreign = json!({"issue":"other#12"});
    rig.decide("e-1", with(decision("dec-1"), foreign)).await;
    has(&rig.owed().unwrap(), &["other#12", "[[forge.ready]]"]);
    assert_eq!(rig.all(), 0);
}

#[tokio::test(start_paused = true)]
async fn in_a_followed_repository_nothing_is_written_and_nothing_is_owed() {
    let mut rig = Rig::new();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    let service = Arc::get_mut(&mut rig.ingress).unwrap();
    service.rows = binding::following(&["demo"]);
    rig.go();
    rig.rule(30).await;
    let stated = json!({"issue":"demo#12"});
    rig.decide("e-1", with(decision("dec-1"), stated)).await;
    // This one would go to the rules' issue.
    rig.decide("e-2", decision("dec-2")).await;
    assert_eq!((rig.all(), rig.owed()), (0, None));
    // It is over, also once the repository is served.
    rig.restart().await;
    assert_eq!((rig.all(), rig.owed()), (0, None));
}

#[tokio::test(start_paused = true)]
async fn a_comment_does_not_say_that_a_followed_issue_has_the_decision() {
    let mut rig = Rig::new();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    let service = Arc::get_mut(&mut rig.ingress).unwrap();
    let other = followed::Followed::of(&["other"]);
    service.rows = binding::rows(&["demo"]).following(other);
    rig.go();
    rig.rule(30).await;
    rig.decide("e-1", decision("dec-1")).await;
    // The rules put it on a followed issue now.
    rig.new_rule_in("other", 5).await;
    let corrected = json!({"what":"corrected"});
    rig.decide("e-2", with(decision("dec-1"), corrected)).await;
    assert_eq!((rig.at(30).len(), rig.all(), rig.owed()), (2, 2, None));
    let unwritten = "other#5, in a repository that v3 only follows, so it is not recorded there.";
    let ruled = format!("It states no issue. The rules now put it on {unwritten}");
    has(&rig.at(30)[1], &["It was recorded on demo#30.", &ruled]);
    // A correction states that issue, and the next one takes it away again.
    let there = json!({"what":"corrected","issue":"other#5","was_issue":"demo#30"});
    rig.decide("e-3", with(decision("dec-1"), there)).await;
    assert_eq!((rig.at(30).len(), rig.all(), rig.owed()), (3, 3, None));
    let moved = format!("It was recorded on demo#30. It is now about {unwritten}");
    has(&rig.at(30)[2], &[&moved]);
    let back = json!({"what":"corrected","issue":"demo#31","was_issue":"other#5"});
    rig.decide("e-4", with(decision("dec-1"), back)).await;
    assert_eq!((rig.at(30).len(), rig.at(31).len()), (4, 1));
    let text = rig.at(31).remove(0);
    has(
        &text,
        &["It was recorded on demo#30. It is now about demo#31."],
    );
    assert!(!text.contains("other#5"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn what_came_while_the_adaptor_was_away_is_written_in_order() {
    let mut rig = Rig::new();
    rig.stop();
    let owner = rig.bus.connect("owner");
    // No consumer gives these, as if it had passed their places already (#3469).
    let answer = json!({"id":"q-0123abcd","type":"answer","choice":"reject"});
    let first = draft(decisions::ANSWER, "e-1", answer, on(12));
    let body = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let second = draft(decisions::DECIDED, "e-2", body, None);
    for event in [first, second] {
        owner.publish(event).await.unwrap();
    }
    for _ in 0..2 {
        rig.restart().await;
        let texts = rig.at(12);
        assert_eq!(texts.len(), 2);
        has(&texts[0], &["**Answer of the owner**"]);
        has(&texts[1], &["`dec-1`"]);
    }
}

#[test]
fn a_figure_that_makes_no_sense_is_refused() {
    let url = |url: &str| DecidedFigures {
        console_url: Some(url.into()),
        ..Default::default()
    };
    let good = url("https://console.example/").valid().unwrap();
    assert_eq!(good.console_url.as_deref(), Some("https://console.example"));
    // Raising most_quoted explicitly allows a larger quoted limit.
    let raised = DecidedFigures {
        quoted: 50_000,
        most_quoted: 50_000,
        ..Default::default()
    };
    assert!(raised.valid().is_ok());
    for bad in [
        url("console"),
        url("https://user:word@console.example"),
        url("https://console.example/?a=b"),
        DecidedFigures {
            retry_s: 0,
            ..Default::default()
        },
        DecidedFigures {
            quoted: 0,
            ..Default::default()
        },
        DecidedFigures {
            quoted: 50_000,
            ..Default::default()
        },
        DecidedFigures {
            most_quoted: 0,
            ..Default::default()
        },
        DecidedFigures {
            short: 0,
            ..Default::default()
        },
    ] {
        assert!(bad.valid().is_err());
    }
    // Without the address a comment has no link, and the health check says so.
    let check = decisions::Decisions::new(DecidedFigures::default(), None).check();
    assert_eq!(check.level, Level::Warn);
}

#[tokio::test(start_paused = true)]
async fn short_setting_bounds_titles_options_and_names() {
    let mut rig = Rig::new();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    let figures = DecidedFigures {
        short: 12,
        console_url: Some("https://console.example".into()),
        ..Default::default()
    };
    Arc::get_mut(&mut rig.ingress).unwrap().decisions = decisions::Decisions::new(figures, None);
    rig.go();
    let thread = json!({
        "id": "q-0123abcd",
        "title": "A thread title longer than twelve chars",
        "question": "Which option?",
        "seat": "impl-very-long-seat-name",
        "options": [{"label": "a", "line": "An option line longer than twelve chars"}]
    });
    rig.put("owner", "doc.owner.thread.q-0123abcd", thread)
        .await;
    let body = json!({
        "id": "q-0123abcd",
        "type": "answer",
        "choice": "option",
        "option": "a",
        "handle": "owner-with-a-very-long-handle"
    });
    let m = rig.message(draft(decisions::ANSWER, "e-1", body, on(12)));
    assert_eq!(rig.give(&m).await, Handled::Done);
    let shown = rig.at(12).remove(0);
    has(
        &shown,
        &[
            "**Answer of the owner (owner-with-a)**",
            "> ```text\n> A thread tit\n> ```",
            "The question, as impl-very-lo asked it:",
            "> ```text\n> An option li\n> ```",
        ],
    );
    assert!(!shown.contains("longer than twelve"), "{shown}");
}

#[tokio::test(start_paused = true)]
async fn short_setting_preserves_exact_option_decision_and_thread_identifiers() {
    const EVENT: &str = "cc9a4257b4dc5860c6017359f2a025ee";
    const MADE: &str = "d-03613808ad97";
    let mut rig = Rig::new();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    let figures = DecidedFigures {
        short: 1,
        console_url: Some("https://console.example".into()),
        ..Default::default()
    };
    Arc::get_mut(&mut rig.ingress).unwrap().decisions = decisions::Decisions::new(figures, None);
    rig.go();
    let thread = json!({
        "id": "q-0123abcd",
        "title": "Choice",
        "question": "Pick one",
        "seat": "impl-demo#12",
        "decisions": [{
            "id": MADE,
            "at": "20261223T155800Z",
            "line": "Second option",
            "by": "owner",
            "message": "m-1"
        }],
        "options": [
            {"label": "a", "line": "First option"},
            {"label": "approve", "line": "Second option"}
        ]
    });
    rig.put("owner", "doc.owner.thread.q-0123abcd", thread)
        .await;
    let body = json!({
        "id": "q-0123abcd",
        "type": "answer",
        "choice": "option",
        "option": "approve",
        "handle": "owner"
    });
    let m = rig.message(draft(decisions::ANSWER, EVENT, body, on(12)));
    assert_eq!(rig.give(&m).await, Handled::Done);
    let shown = rig.at(12).remove(0);
    has(
        &shown,
        &[
            &format!("It is the decision `{MADE}`."),
            "The owner took option `approve`.",
            "> ```text\n> S\n> ```",
        ],
    );
    assert!(!shown.contains("option `a`"), "{shown}");

    let body = with(
        decision("dec-42"),
        json!({
            "issue": "demo#13",
            "replaces": {"id": "dec-10", "thread": "q-0123abcd"}
        }),
    );
    rig.decide("e-2", body).await;
    let shown = rig.at(13).remove(0);
    has(
        &shown,
        &[
            "**Decision of the owner `dec-42`**",
            "It replaces the decision `dec-10` of thread q-0123abcd.",
        ],
    );
}

async fn ask(bus: &MemoryHub, way: &str) -> Value {
    ask_for(bus, way, "blocked").await
}

async fn ask_for(bus: &MemoryHub, way: &str, id: &str) -> Value {
    let operator = bus.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let body = json!({"way":way,"item":{"id":id},"reason":"nobody needs it there"});
    let request = Draft::new("req.forge.override", body);
    let Answer::Reply(reply) = operator.request(request, until).await.unwrap() else {
        panic!("missing {way} reply")
    };
    reply.body["state"].clone()
}

async fn serve(ingress: &Arc<Ingress>) -> Running {
    let hub = ingress.hub.clone();
    let now = hub.clock().now();
    Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .consume(&[decisions::DECIDED, decisions::ANSWER])
        .start(read::Reader(ingress.clone()))
        .await
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_skip_ends_one_that_is_owed_and_an_unskip_writes_it() {
    let mut rig = Rig::new();
    rig.stop();
    rig.bus.only("req.forge.*", &["operator"]);
    let mut running = serve(&rig.ingress).await;
    // Both would go to the rules' issue.
    let owner = rig.bus.connect("owner");
    for (event, id) in [("blocked", "dec-1"), ("behind", "dec-2")] {
        let event = draft(decisions::DECIDED, event, decision(id), None);
        owner.publish(event).await.unwrap();
    }
    running.wait(|s| s.handled.len() == 2).await;
    rig.go();
    rig.idle().await;
    has(&rig.owed().unwrap(), &["event blocked"]);
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    rig.rule(30).await;
    rig.later().await;
    let texts = rig.at(30);
    assert_eq!(texts.len(), 1);
    has(&texts[0], &["`dec-2`"]);
    assert_eq!(rig.owed(), None);
    // Without the forge it stays skipped, and can be asked for again.
    rig.forge(|f| f.answers = [Some(403)].into());
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!(rig.at(30).len(), 1);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    has(&rig.at(30)[1], &["`dec-1`"]);
    rig.restart().await;
    assert_eq!(rig.at(30).len(), 2);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_skip_ends_one_whose_last_place_cannot_be_read() {
    let mut rig = Rig::new();
    rig.stop();
    rig.bus.only("req.forge.*", &["operator"]);
    // Only this document fails, and each time.
    rig.ingress = start(&rig.bus, &rig.state);
    let mut faults = FailReads::new(rig.ingress.hub.clone());
    faults.invalid = Some(place_of("dec-1").leak());
    Arc::get_mut(&mut rig.ingress).unwrap().hub = Arc::new(faults);
    let mut running = serve(&rig.ingress).await;
    let owner = rig.bus.connect("owner");
    for (event, id, issue) in [
        ("blocked", "dec-1", "demo#12"),
        ("next", "dec-2", "demo#13"),
    ] {
        let body = with(decision(id), json!({"issue":issue}));
        let event = draft(decisions::DECIDED, event, body, None);
        owner.publish(event).await.unwrap();
    }
    running.wait(|s| s.handled.len() == 2).await;
    rig.go();
    rig.idle().await;
    // Nothing says that it does not go to demo#13 too.
    assert_eq!(rig.all(), 0);
    has(&rig.owed().unwrap(), &["event blocked", "1 more"]);
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    rig.later().await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (0, 1));
    assert_eq!(rig.owed(), None);
    running.stop().await.unwrap();
}

/// The decision `blocked`, of the rules' issue demo#30, is skipped. Its correction `e-2` to
/// demo#13 found no comment of it, and then could not read its own document.
async fn skipped_and_corrected() -> (Rig, Arc<FailReads>, Running) {
    let mut rig = Rig::new();
    let faults = rig.faulty();
    rig.bus.only("req.forge.*", &["operator"]);
    let mut running = serve(&rig.ingress).await;
    rig.rule(30).await;
    let first = draft(decisions::DECIDED, "blocked", decision("dec-1"), None);
    rig.bus.connect("owner").publish(first).await.unwrap();
    running.wait(|s| s.handled.len() == 1).await;
    rig.forge(|f| f.answers = [Some(403)].into());
    rig.go();
    rig.idle().await;
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    rig.later().await;
    assert_eq!((rig.all(), rig.owed()), (0, None));
    rig.stop();
    rig.events = 900;
    let given = json!({"what":"corrected","issue":"demo#13"});
    let given = with(decision("dec-1"), given);
    let given = rig.message(draft(decisions::DECIDED, "e-2", given, None));
    let done = decisions::handle(&rig.ingress, rig.ingress.hub.as_ref(), &given).await;
    assert_eq!(done, Handled::Done);
    let recorded = format!("doc.forge.recorded.{}", crate::fact::digest(&"e-2"));
    faults.reads.lock().unwrap().push_back(recorded);
    rig.go();
    rig.idle().await;
    assert!(faults.reads.lock().unwrap().is_empty());
    (rig, faults, running)
}

/// The unskip saves the place of the decision, and the adaptor does not know that.
async fn unskip_with_a_lost_answer(rig: &Rig, faults: &FailReads) {
    let place = place_of("dec-1");
    // First it is saved that the comment is about to be sent.
    let updates = [(place.clone(), false), (place.clone(), true)];
    faults.answers.lock().unwrap().extend(updates);
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert!(faults.answers.lock().unwrap().is_empty());
    let placed = rig.ingress.hub.doc_get(&place).await.unwrap().unwrap();
    assert_eq!(placed.value["on"], json!({"repo":"demo","issue":30}));
}

/// The correction is on both issues, and before `e-3` on demo#30.
fn in_order(rig: &Rig) {
    let texts = rig.at(30);
    assert_eq!((texts.len(), rig.at(13).len(), rig.owed()), (3, 1, None));
    has(&texts[1], &["Correction", "`dec-1`"]);
    has(&texts[2], &["`dec-3`"]);
}

#[tokio::test(start_paused = true)]
async fn an_unskip_holds_its_issue_for_a_correction_that_waits() {
    for lost in [false, true] {
        let (mut rig, faults, running) = skipped_and_corrected().await;
        if lost {
            unskip_with_a_lost_answer(&rig, &faults).await;
        } else {
            assert_eq!(ask(&rig.bus, "unskip").await, "done");
        }
        assert_eq!((rig.at(30).len(), rig.all()), (1, 1));
        rig.decide("e-3", with(decision("dec-3"), json!({"issue":"demo#30"})))
            .await;
        assert_eq!(rig.all(), 1);
        rig.later().await;
        in_order(&rig);
        if lost {
            assert_eq!(ask(&rig.bus, "unskip").await, "done");
            assert_eq!(rig.all(), 4);
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_unskip_waits_for_a_correction_that_has_read_the_old_place() {
    let (mut rig, faults, running) = skipped_and_corrected().await;
    // The correction's next try reads that there is no place, and hears it only later.
    let [place, begun] = [Arc::new(Late::default()), Arc::new(Late::default())];
    let recorded = format!("doc.forge.recorded.{}", crate::fact::digest(&"blocked"));
    faults.late.lock().unwrap().extend([
        (place_of("dec-1"), place.clone()),
        (recorded, begun.clone()),
    ]);
    // It fails before its issues are fixed.
    rig.forge(|f| f.gone = 13);
    let wait = DecidedFigures::default().retry_s.into();
    rig.clock.advance(chrono::Duration::seconds(wait));
    place.read.notified().await;
    begun.give.notify_one();
    let give = async {
        begun.read.notified().await;
        assert_eq!(rig.all(), 0);
        place.give.notify_one();
    };
    tokio::join!(unskip_with_a_lost_answer(&rig, &faults), give);
    assert_eq!((rig.at(30).len(), rig.all()), (1, 1));
    rig.decide("e-3", with(decision("dec-3"), json!({"issue":"demo#30"})))
        .await;
    assert_eq!(rig.all(), 1);
    has(&rig.owed().unwrap(), &["event e-2", "1 more"]);
    rig.forge(|f| f.gone = 0);
    rig.later().await;
    in_order(&rig);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_unskip_that_the_forge_refuses_holds_its_issue_no_longer_than_one_try() {
    let (mut rig, _faults, running) = skipped_and_corrected().await;
    rig.forge(|f| {
        f.gone = 13;
        f.answers = [Some(403)].into();
    });
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    rig.decide("e-3", with(decision("dec-3"), json!({"issue":"demo#30"})))
        .await;
    // The correction is still owed on demo#13, and nothing is on demo#30 for it.
    rig.later().await;
    let texts = rig.at(30);
    assert_eq!((texts.len(), rig.all()), (1, 1));
    has(&texts[0], &["`dec-3`"]);
    has(&rig.owed().unwrap(), &["event e-2", "0 more"]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_correction_with_its_issues_fixed_also_goes_where_an_unskip_wrote() {
    let (mut rig, _faults, running) = skipped_and_corrected().await;
    // Its issue is saved, and the forge refuses the comment there.
    rig.forge(|f| f.answers = [Some(403)].into());
    rig.later().await;
    assert_eq!(rig.all(), 0);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    rig.decide("e-3", with(decision("dec-3"), json!({"issue":"demo#30"})))
        .await;
    assert_eq!((rig.at(30).len(), rig.all()), (1, 1));
    rig.later().await;
    in_order(&rig);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_start_holds_the_issue_of_an_unskip_for_a_correction_with_its_issues_fixed() {
    // Each document that the correction's first try after the start reads.
    let recorded = format!("doc.forge.recorded.{}", crate::fact::digest(&"e-2"));
    for name in [place_of("dec-1"), recorded, "doc.rules.rules".to_owned()] {
        let (mut rig, _faults, running) = skipped_and_corrected().await;
        // Its issue is saved, and the forge refuses the comment there.
        rig.forge(|f| f.answers = [Some(403)].into());
        rig.later().await;
        assert_eq!(ask(&rig.bus, "unskip").await, "done");
        assert_eq!((rig.at(30).len(), rig.all()), (1, 1), "{name}");
        running.stop().await.unwrap();
        let faults = rig.faulty();
        decisions::load(&rig.ingress).await.unwrap();
        let next = with(decision("dec-3"), json!({"issue":"demo#30"}));
        let next = rig.message(draft(decisions::DECIDED, "e-3", next, None));
        let done = decisions::handle(&rig.ingress, rig.ingress.hub.as_ref(), &next).await;
        assert_eq!(done, Handled::Done);
        faults.reads.lock().unwrap().push_back(name.clone());
        rig.go();
        rig.idle().await;
        assert!(faults.reads.lock().unwrap().is_empty(), "{name}");
        assert_eq!(rig.all(), 1, "{name}");
        rig.later().await;
        in_order(&rig);
    }
}

#[tokio::test(start_paused = true)]
async fn an_unskip_after_a_correction_says_that_the_later_one_holds() {
    let mut rig = Rig::new();
    rig.stop();
    rig.bus.only("req.forge.*", &["operator"]);
    let mut running = serve(&rig.ingress).await;
    let owner = rig.bus.connect("owner");
    let first = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    let moved = with(decision("dec-1"), moved);
    for (event, body) in [("blocked", first), ("moved", moved)] {
        let event = draft(decisions::DECIDED, event, body, None);
        owner.publish(event).await.unwrap();
    }
    running.wait(|s| s.handled.len() == 2).await;
    rig.forge(|f| f.answers = [Some(403)].into());
    rig.go();
    rig.idle().await;
    assert_eq!(rig.all(), 0);
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    rig.later().await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (1, 1));
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (2, 1));
    let told = "not the newest word on this decision:** a later one is on demo#13";
    has(&rig.at(12)[1], &[told, "**Decision of the owner `dec-1`**"]);
    // A strike goes where the correction put it.
    let hub = &rig.ingress.hub;
    let names = hub.doc_keys("doc.forge.decided.").await.unwrap();
    assert_eq!(names.len(), 1);
    let placed = hub.doc_get(&names[0]).await.unwrap().unwrap();
    assert_eq!(placed.value["on"], json!({"repo":"demo","issue":13}));
    running.stop().await.unwrap();
}

/// The first of these events was skipped after a failed try, and the worker's next try of
/// each is due. No worker runs, and the forge can hold a comment before it takes it.
async fn skipped(events: Vec<(&str, Value)>) -> (Rig, Running, Arc<Stall>) {
    skipped_with(events, true).await
}

/// No worker runs. `post`: the forge can hold a comment. Else it can hold the read of them.
async fn stalling(post: bool) -> (Rig, Running, Arc<Stall>) {
    let mut rig = Rig::new();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    let stall = Stall::over(&mut rig.ingress, "/comments", post);
    rig.bus.only("req.forge.*", &["operator"]);
    let running = serve(&rig.ingress).await;
    (rig, running, stall)
}

async fn skipped_with(events: Vec<(&str, Value)>, post: bool) -> (Rig, Running, Arc<Stall>) {
    let (mut rig, mut running, stall) = stalling(post).await;
    let owner = rig.bus.connect("owner");
    let count = events.len();
    for (event, body) in events {
        let (kind, about) = match body["type"].as_str() {
            Some(_) => (decisions::ANSWER, on(12)),
            None => (decisions::DECIDED, None),
        };
        owner
            .publish(draft(kind, event, body, about))
            .await
            .unwrap();
    }
    running.wait(|s| s.handled.len() == count).await;
    rig.forge(|f| f.answers = [Some(403)].into());
    rig.go();
    rig.idle().await;
    rig.stop();
    assert_eq!(rig.all(), 0);
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    let wait = DecidedFigures::default().retry_s.into();
    rig.clock.advance(chrono::Duration::seconds(wait));
    (rig, running, stall)
}

#[tokio::test(start_paused = true)]
async fn the_worker_does_not_settle_what_an_unskip_is_writing() {
    let decided = with(decision("dec-1"), json!({"issue":"demo#12"}));
    // No record of the thread says which decision the answer makes.
    let answer = json!({"id":"q-0123abcd","type":"answer","choice":"reject"});
    for body in [decided, answer] {
        let (rig, running, stall) = skipped(vec![("blocked", body)]).await;
        stall.on.store(true, Ordering::SeqCst);
        let mut unskip = Box::pin(ask(&rig.bus, "unskip"));
        tokio::select! {
            biased;
            state = &mut unskip => panic!("{state} before the forge answered"),
            () = stall.reached.notified() => (),
        }
        // The worker comes to the same event meanwhile.
        let mut work = Box::pin(decisions::work(rig.ingress.clone()));
        assert!(futures::poll!(&mut work).is_pending());
        stall.on.store(false, Ordering::SeqCst);
        stall.release.notify_waiters();
        assert_eq!(unskip.await, "done");
        tokio::select! {
            biased;
            () = &mut work => unreachable!(),
            () = rig.idle() => (),
        }
        assert_eq!((rig.at(12).len(), rig.owed()), (1, None));
        let name = format!("doc.forge.recorded.{}", crate::fact::digest(&"blocked"));
        let doc = rig.ingress.hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(doc.value["settled"], true);
        assert_eq!(doc.value["skipped"], false);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_correction_waits_for_an_unskip_that_is_writing_the_original() {
    for lost in [false, true] {
        let (mut rig, mut running, stall) = stalling(false).await;
        let owner = rig.bus.connect("owner");
        let first = draft(decisions::DECIDED, "blocked", decision("dec-1"), None);
        owner.publish(first).await.unwrap();
        running.wait(|s| s.handled.len() == 1).await;
        // Without the rules' issue it fails before touching the decision's place.
        rig.go();
        rig.idle().await;
        assert_eq!(ask(&rig.bus, "skip").await, "done");
        rig.later().await;
        rig.stop();
        assert_eq!((rig.all(), rig.owed()), (0, None));
        // Now the rules put the original on demo#30, and its correction names demo#13 alone.
        rig.rule(30).await;
        let given = json!({"what":"corrected","issue":"demo#13"});
        let given = with(decision("dec-1"), given);
        let given = draft(decisions::DECIDED, "given", given, None);
        owner.publish(given).await.unwrap();
        running.wait(|s| s.handled.len() == 2).await;
        if lost {
            rig.forge(|f| f.answers = [None].into());
        }
        // The unskip holds the decision's turn while reading demo#30, before any place is saved.
        stall.on.store(true, Ordering::SeqCst);
        let mut unskip = Box::pin(ask(&rig.bus, "unskip"));
        tokio::select! {
            biased;
            state = &mut unskip => panic!("{state} before the forge answered"),
            () = stall.reached.notified() => (),
        }
        let place = rig.ingress.hub.doc_get(&place_of("dec-1")).await.unwrap();
        assert!(place.is_none());
        // The worker tries the correction meanwhile and waits on the same turn.
        let mut work = Box::pin(decisions::work(rig.ingress.clone()));
        assert!(futures::poll!(&mut work).is_pending());
        assert_eq!(rig.all(), 0);
        stall.on.store(false, Ordering::SeqCst);
        stall.release.notify_waiters();
        let expected = if lost { "refused" } else { "done" };
        assert_eq!(unskip.await, expected);
        tokio::select! {
            biased;
            () = &mut work => unreachable!(),
            () = rig.idle() => (),
        }
        let texts = rig.at(30);
        assert_eq!((texts.len(), rig.at(13).len(), rig.owed()), (2, 1, None));
        has(&texts[0], &["**Decision of the owner `dec-1`**"]);
        assert!(!texts[0].contains("newest word"), "{}", texts[0]);
        let moved = "It was recorded on demo#30. It is now about demo#13.";
        has(&texts[1], &["Correction", "`dec-1`", moved]);
        has(&rig.at(13)[0], &["Correction", "`dec-1`", moved]);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_unskip_sees_the_correction_that_the_worker_is_writing() {
    let first = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    let moved = with(decision("dec-1"), moved);
    let (rig, running, stall) = skipped(vec![("blocked", first), ("moved", moved)]).await;
    stall.on.store(true, Ordering::SeqCst);
    let mut work = Box::pin(decisions::work(rig.ingress.clone()));
    tokio::select! {
        biased;
        () = &mut work => unreachable!(),
        () = stall.reached.notified() => (),
        () = rig.idle() => panic!("the forge held no comment"),
    }
    // The kit gives the first one again while the forge holds the correction.
    let leased = rig.bus.gate("wrote:doc.forge.aside.blocked");
    let mut unskip = Box::pin(ask(&rig.bus, "unskip"));
    tokio::select! {
        biased;
        state = &mut unskip => panic!("{state} before its lease"),
        () = leased.reached() => (),
    }
    let hub = rig.ingress.hub.as_ref();
    let first = hub.fetch("blocked").await.unwrap().unwrap();
    let mut given = Box::pin(decisions::handle(&rig.ingress, hub, &first));
    assert!(futures::poll!(&mut given).is_pending());
    assert_eq!(rig.all(), 0);
    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_waiters();
    let done = tokio::select! {
        biased;
        () = &mut work => unreachable!(),
        done = &mut given => done,
    };
    assert_eq!(done, Handled::Done);
    // The kit's own attempt finds it written.
    leased.open();
    assert_eq!(unskip.await, "done");
    let texts = rig.at(12);
    assert_eq!((texts.len(), rig.at(13).len()), (2, 1));
    has(
        &texts[0],
        &["**Correction of the owner's decision `dec-1`**"],
    );
    let told = "not the newest word on this decision:** a later one is on demo#13";
    has(&texts[1], &[told, "**Decision of the owner `dec-1`**"]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_unskip_finds_the_correction_whose_answer_was_lost_meanwhile() {
    let first = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let line = json!({"what":"corrected","line":"Every three weeks."});
    let second = with(first.clone(), line);
    let (rig, running, stall) = skipped(vec![("blocked", first), ("later", second)]).await;
    // The forge takes the correction, and its answer is lost.
    rig.forge(|f| f.answers = [None].into());
    stall.on.store(true, Ordering::SeqCst);
    let mut work = Box::pin(decisions::work(rig.ingress.clone()));
    tokio::select! {
        biased;
        () = &mut work => unreachable!(),
        () = stall.reached.notified() => (),
        () = rig.idle() => panic!("the forge held no comment"),
    }
    let leased = rig.bus.gate("wrote:doc.forge.aside.blocked");
    let mut unskip = Box::pin(ask(&rig.bus, "unskip"));
    tokio::select! {
        biased;
        state = &mut unskip => panic!("{state} before its lease"),
        () = leased.reached() => (),
    }
    let hub = rig.ingress.hub.as_ref();
    let first = hub.fetch("blocked").await.unwrap().unwrap();
    let mut given = Box::pin(decisions::handle(&rig.ingress, hub, &first));
    assert!(futures::poll!(&mut given).is_pending());
    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_waiters();
    let done = tokio::select! {
        biased;
        () = &mut work => unreachable!(),
        done = &mut given => done,
    };
    assert_eq!(done, Handled::Done);
    leased.open();
    assert_eq!(unskip.await, "done");
    // The worker finds the correction too, and writes nothing more.
    let wait = DecidedFigures::default().retry_s.into();
    rig.clock.advance(chrono::Duration::seconds(wait));
    tokio::select! {
        biased;
        () = &mut work => unreachable!(),
        () = rig.idle() => (),
    }
    assert_eq!(rig.owed(), None);
    let texts = rig.at(12);
    assert_eq!(texts.len(), 2);
    has(&texts[0], &["Correction", "> Every three weeks."]);
    has(
        &texts[1],
        &[&not_newest(12), "**Decision of the owner `dec-1`**"],
    );
    running.stop().await.unwrap();
}

/// One more decision, once the worker has tried it.
async fn publish(rig: &Rig, running: &mut Running, event: &str, body: Value) {
    let owner = rig.bus.connect("owner");
    let draft = draft(decisions::DECIDED, event, body, None);
    owner.publish(draft).await.unwrap();
    running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == event))
        .await;
    rig.idle().await;
}

fn not_newest(on: u64) -> String {
    format!("not the newest word on this decision:** a later one is on demo#{on}")
}

/// A decision and the correction of its line, both on demo#12.
fn corrected() -> Vec<(&'static str, Value)> {
    let first = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let line = json!({"what":"corrected","line":"Every three weeks."});
    let second = with(first.clone(), line);
    vec![("blocked", first), ("later", second)]
}

#[tokio::test(start_paused = true)]
async fn a_skip_does_not_forget_a_comment_whose_answer_was_lost() {
    let (mut rig, running, _) = skipped(corrected()).await;
    rig.forge(|f| f.answers = [None].into());
    rig.go();
    rig.idle().await;
    has(&rig.owed().unwrap(), &["event later"]);
    assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done");
    // The forge does not show the issue while the skip ends it, nor to the unskip.
    rig.forge(|f| f.gone = 12);
    rig.later().await;
    assert_eq!(rig.owed(), None);
    rig.restart().await;
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    rig.forge(|f| f.gone = 0);
    assert_eq!(rig.at(12).len(), 1);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    let texts = rig.at(12);
    assert_eq!(texts.len(), 2);
    has(
        &texts[1],
        &[&not_newest(12), "**Decision of the owner `dec-1`**"],
    );
    running.stop().await.unwrap();
}

/// The forge took the later one. The hub does not save that, or not that it is the newest.
#[tokio::test(start_paused = true)]
async fn an_accepted_comment_without_its_marker_still_counts_for_an_older_one() {
    for saved in [false, true] {
        let (mut rig, running, _) = skipped(corrected()).await;
        let marker = format!("<!-- forge-owner-{} -->", crate::fact::digest(&"later"));
        let key = crate::fact::digest(&("demo", 12, marker));
        let key = format!("doc.forge.comment.{key}");
        let cut = if saved {
            place_of("dec-1")
        } else {
            key.clone()
        };
        rig.bus.cut(&cut, 1);
        rig.go();
        rig.idle().await;
        has(&rig.owed().unwrap(), &["event later"]);
        let doc = rig.ingress.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(doc.value["answered"] == true, saved);
        assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done");
        rig.forge(|f| f.comments[0].2 = "Edited.".into());
        let settle = WriteFigures::default().settle_s.into();
        rig.clock.advance(chrono::Duration::seconds(settle));
        assert_eq!(ask(&rig.bus, "unskip").await, "done", "{saved}");
        let texts = rig.at(12);
        assert_eq!(texts.len(), 2, "{saved}");
        has(&texts[1], &[&not_newest(12)]);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_unskip_whose_own_answer_was_lost_counts_for_an_older_one() {
    let (mut rig, running, _) = skipped(corrected()).await;
    rig.forge(|f| f.answers = [Some(403)].into());
    rig.go();
    rig.idle().await;
    assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done");
    rig.later().await;
    assert_eq!((rig.all(), rig.owed()), (0, None));
    // Both are skipped. The forge takes the later one, and its answer is lost.
    rig.forge(|f| f.answers = [None].into());
    assert_eq!(ask_for(&rig.bus, "unskip", "later").await, "refused");
    assert_eq!(rig.at(12).len(), 1);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    has(&rig.at(12)[1], &[&not_newest(12)]);
    assert_eq!(ask_for(&rig.bus, "unskip", "later").await, "done");
    assert_eq!(rig.at(12).len(), 2);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_lost_correction_counts_though_an_earlier_one_has_its_place() {
    let (mut rig, mut running, _) = skipped(corrected()).await;
    rig.go();
    rig.idle().await;
    assert_eq!((rig.at(12).len(), rig.owed()), (1, None));
    // The next one moves it. The forge takes both comments, and both answers are lost.
    rig.forge(|f| f.answers = [None, None].into());
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    let moved = with(decision("dec-1"), moved);
    publish(&rig, &mut running, "moved", moved).await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (2, 1));
    has(&rig.owed().unwrap(), &["event moved"]);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    has(&rig.at(12)[2], &[&not_newest(13)]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn one_that_never_arrived_does_not_hold_an_older_one_for_good() {
    let (mut rig, running, _) = skipped(corrected()).await;
    rig.forge(|f| f.answers = [Some(503)].into());
    rig.go();
    rig.idle().await;
    assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done");
    rig.later().await;
    // It can still arrive.
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!(rig.all(), 0);
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    let text = rig.at(12).remove(0);
    has(&text, &["**Decision of the owner `dec-1`**"]);
    assert!(!text.contains("newest word"), "{text}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_correction_goes_where_a_skipped_one_is_though_its_answer_was_lost() {
    let (mut rig, mut running, _) = skipped(vec![("blocked", decision("dec-1"))]).await;
    rig.go();
    rig.idle().await;
    // Given again, it goes where the rules say. The forge takes it, and the answer is lost.
    rig.rule(30).await;
    rig.forge(|f| f.answers = [None].into());
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!((rig.at(30).len(), rig.all()), (1, 1));
    // The event does not say where it was, and the forge does not either yet.
    rig.forge(|f| f.gone = 30);
    let given = json!({"what":"corrected","issue":"demo#13"});
    let given = with(decision("dec-1"), given);
    publish(&rig, &mut running, "given", given).await;
    has(&rig.owed().unwrap(), &["event given"]);
    assert_eq!(rig.all(), 1);
    rig.forge(|f| f.gone = 0);
    rig.later().await;
    assert_eq!((rig.at(30).len(), rig.at(13).len()), (2, 1));
    assert_eq!(rig.owed(), None);
    has(
        &rig.at(30)[1],
        &["Correction", "It was recorded on demo#30."],
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_got_no_comment_does_not_hold_an_older_one() {
    let first = with(decision("dec-1"), json!({"issue":"demo#13"}));
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#31"});
    let moved = with(decision("dec-1"), moved);
    let (mut rig, running, _) = skipped(vec![("blocked", first), ("later", moved)]).await;
    // One issue refuses the comment, and the other is not there.
    rig.forge(|f| {
        f.gone = 31;
        f.answers = [Some(503)].into();
    });
    rig.go();
    rig.idle().await;
    assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done");
    rig.later().await;
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!((rig.at(13).len(), rig.all()), (1, 1));
    assert!(!rig.at(13)[0].contains("newest word"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_read_that_began_too_early_does_not_show_that_a_comment_is_missing() {
    let (mut rig, running, stall) = skipped_with(corrected(), false).await;
    rig.forge(|f| f.answers = [Some(503)].into());
    rig.go();
    rig.idle().await;
    assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done");
    rig.later().await;
    // One second is left in which the comment can arrive.
    let settle = i64::from(WriteFigures::default().settle_s);
    let passed = i64::from(DecidedFigures::default().retry_s);
    rig.clock
        .advance(chrono::Duration::seconds(settle - passed - 1));
    stall.on.store(true, Ordering::SeqCst);
    let mut unskip = Box::pin(ask(&rig.bus, "unskip"));
    tokio::select! {
        biased;
        state = &mut unskip => panic!("{state} before the forge answered"),
        () = stall.reached.notified() => (),
    }
    rig.clock.advance(chrono::Duration::seconds(2));
    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_waiters();
    assert_eq!(unskip.await, "refused");
    assert_eq!(rig.all(), 0);
    // A read that begins now shows it.
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!(rig.at(12).len(), 1);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_correction_with_fixed_issues_goes_where_an_unskip_put_an_earlier_one() {
    let (mut rig, mut running, _) = skipped(vec![("blocked", decision("dec-1"))]).await;
    rig.go();
    rig.idle().await;
    rig.forge(|f| f.answers = [Some(503)].into());
    let given = json!({"what":"corrected","issue":"demo#13"});
    let given = with(decision("dec-1"), given);
    publish(&rig, &mut running, "given", given).await;
    has(&rig.owed().unwrap(), &["event given"]);
    // The unskip comes before the next try. Its first answer is lost.
    rig.stop();
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    rig.rule(30).await;
    rig.forge(|f| f.answers = [None].into());
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!((rig.at(30).len(), rig.all()), (1, 1));
    rig.go();
    rig.idle().await;
    assert_eq!((rig.at(30).len(), rig.at(13).len()), (2, 1));
    assert_eq!(rig.owed(), None);
    has(
        &rig.at(30)[1],
        &["Correction", "It was recorded on demo#30."],
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_try_that_a_skip_overtakes_leaves_no_trace_of_a_comment() {
    let (mut rig, mut running, stall) = stalling(false).await;
    rig.forge(|f| f.gone = 31);
    rig.go();
    let first = with(decision("dec-1"), json!({"issue":"demo#31"}));
    publish(&rig, &mut running, "blocked", first).await;
    has(&rig.owed().unwrap(), &["event blocked"]);
    // The skip comes while the next try reads the comments.
    rig.forge(|f| f.gone = 0);
    stall.on.store(true, Ordering::SeqCst);
    let wait = DecidedFigures::default().retry_s.into();
    rig.clock.advance(chrono::Duration::seconds(wait));
    stall.reached.notified().await;
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_waiters();
    rig.idle().await;
    rig.later().await;
    assert_eq!((rig.all(), rig.owed()), (0, None));
    // Nothing was sent there, so that issue holds no correction.
    rig.forge(|f| f.gone = 31);
    let given = json!({"what":"corrected","issue":"demo#13"});
    let given = with(decision("dec-1"), given);
    publish(&rig, &mut running, "given", given).await;
    assert_eq!((rig.at(13).len(), rig.all()), (1, 1));
    assert_eq!(rig.owed(), None);
    running.stop().await.unwrap();
}

/// A decision on demo#12, and the correction that moves it to demo#13.
fn moved() -> Vec<(&'static str, Value)> {
    let first = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let moved = json!({"what":"corrected","issue":"demo#13","was_issue":"demo#12"});
    let moved = with(decision("dec-1"), moved);
    vec![("blocked", first), ("moved", moved)]
}

#[tokio::test(start_paused = true)]
async fn an_unskip_waits_until_a_later_one_is_on_its_own_issue() {
    let (mut rig, running, _) = skipped(moved()).await;
    rig.forge(|f| {
        f.gone = 13;
        f.answers.clear();
    });
    rig.go();
    rig.idle().await;
    assert_eq!((rig.at(12).len(), rig.all()), (1, 1));
    // The old issue has the correction, and the new one does not.
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    // Now that one takes it too, and the answer is lost.
    rig.forge(|f| {
        f.gone = 0;
        f.answers = [None].into();
    });
    rig.later().await;
    assert_eq!((rig.at(12).len(), rig.at(13).len()), (1, 1));
    assert!(rig.owed().is_some());
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    has(&rig.at(12)[1], &[&not_newest(13)]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn one_that_was_skipped_before_its_own_issue_had_it_is_where_it_was_written() {
    let (mut rig, running, _) = skipped(moved()).await;
    rig.forge(|f| {
        f.gone = 13;
        f.answers.clear();
    });
    rig.go();
    rig.idle().await;
    assert_eq!(ask_for(&rig.bus, "skip", "moved").await, "done");
    rig.later().await;
    assert_eq!(rig.owed(), None);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!((rig.at(12).len(), rig.all()), (2, 2));
    has(&rig.at(12)[1], &[&not_newest(12)]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_on_its_own_issue_is_not_forgotten_for_another_issue() {
    // The old issue answers, or its answer is lost too.
    for answers in [vec![None], vec![None, None]] {
        let (mut rig, mut running, _) = skipped(moved()).await;
        rig.forge(|f| f.answers = answers.into());
        rig.go();
        rig.idle().await;
        assert_eq!((rig.at(12).len(), rig.at(13).len()), (1, 1));
        assert_eq!(ask_for(&rig.bus, "skip", "moved").await, "done");
        rig.later().await;
        assert_eq!(rig.owed(), None);
        // The new issue cannot be read, so nothing says that the old one holds.
        rig.forge(|f| f.gone = 13);
        assert_eq!(ask(&rig.bus, "unskip").await, "refused");
        assert_eq!(rig.all(), 2);
        rig.forge(|f| f.gone = 0);
        // A strike that names no issue finds both.
        rig.rule(30).await;
        let struck = with(decision("dec-1"), json!({"what":"struck"}));
        publish(&rig, &mut running, "struck", struck).await;
        assert_eq!(rig.owed(), None);
        assert_eq!((rig.at(12).len(), rig.at(13).len()), (2, 2));
        assert_eq!(rig.at(30).len(), 1);
        assert_eq!(ask(&rig.bus, "unskip").await, "done");
        has(&rig.at(12)[2], &[&not_newest(30)]);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_comment_that_an_unskip_finds_has_its_issue_read_again() {
    let (mut rig, running, _) = skipped(moved()).await;
    rig.forge(|f| f.answers = [None].into());
    rig.go();
    rig.idle().await;
    assert_eq!(ask_for(&rig.bus, "skip", "moved").await, "done");
    rig.later().await;
    assert_eq!((rig.at(13).len(), rig.owed()), (1, None));
    // The copy has read all that it heard of, before the forge showed the comment.
    rig.ingress.find.take_heard();
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    has(&rig.at(12)[1], &[&not_newest(13)]);
    let both = [12, 13].map(|issue| ("demo".to_owned(), issue));
    assert_eq!(rig.ingress.find.take_heard(), both);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn decisions_settle_clock_starts_at_http_dispatch() {
    let figures = WriteFigures {
        settle_s: 31,
        ..Default::default()
    };
    let place = place_of("dec-1");
    for point in ["put", "wrote"] {
        let mut rig = Rig::new();
        rig.stop();
        rig.ingress = start(&rig.bus, &rig.state);
        Arc::get_mut(&mut rig.ingress).unwrap().writes =
            write::Writes::new(figures, crate::http::TIMEOUT_S, None);
        rig.bus.only("req.forge.*", &["operator"]);
        let mut running = serve(&rig.ingress).await;
        let owner = rig.bus.connect("owner");
        for (event, body) in corrected() {
            owner
                .publish(draft(decisions::DECIDED, event, body, None))
                .await
                .unwrap();
        }
        running.wait(|s| s.handled.len() == 2).await;
        rig.forge(|f| f.answers = [Some(503)].into());
        rig.go();
        rig.idle().await;
        rig.stop();
        assert_eq!(ask(&rig.bus, "skip").await, "done", "{point}");
        let wait = DecidedFigures::default().retry_s.into();
        rig.clock.advance(chrono::Duration::seconds(wait));

        // Delay `later`'s pre-dispatch hub save by 5 s before HTTP dispatch (503).
        rig.forge(|f| f.answers = [Some(503)].into());
        let saving = rig.bus.gate(&format!("{point}:{place}"));
        rig.go();
        saving.reached().await;
        rig.clock.advance(chrono::Duration::seconds(5));
        saving.open();
        rig.idle().await;

        assert_eq!(ask_for(&rig.bus, "skip", "later").await, "done", "{point}");
        // 30 s after dispatch (35 s after pre-save): `blocked` must still wait.
        rig.later().await;
        assert_eq!(ask(&rig.bus, "unskip").await, "refused", "{point}");
        assert_eq!(rig.all(), 0, "{point}");
        // 31 s after dispatch: settlement has elapsed and `blocked` can be written.
        rig.clock.advance(chrono::Duration::seconds(1));
        assert_eq!(ask(&rig.bus, "unskip").await, "done", "{point}");
        assert_eq!(rig.at(12).len(), 1, "{point}");
        assert!(!rig.at(12)[0].contains("newest word"), "{point}");
        running.stop().await.unwrap();
    }

    // Restart after a delayed pre-dispatch save before `dispatched_at` is persisted:
    // recovery anchors settlement rather than letting an unskip ignore an in-flight comment.
    let mut rig = Rig::new();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    Arc::get_mut(&mut rig.ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    rig.bus.only("req.forge.*", &["operator"]);
    let mut running = serve(&rig.ingress).await;
    let owner = rig.bus.connect("owner");
    for (event, body) in corrected() {
        owner
            .publish(draft(decisions::DECIDED, event, body, None))
            .await
            .unwrap();
    }
    running.wait(|s| s.handled.len() == 2).await;
    rig.forge(|f| f.answers = [Some(503)].into());
    rig.go();
    rig.idle().await;
    rig.stop();
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    let wait = DecidedFigures::default().retry_s.into();
    rig.clock.advance(chrono::Duration::seconds(wait));

    rig.forge(|f| f.answers = [Some(503)].into());
    let saving = rig.bus.gate(&format!("wrote:{place}"));
    rig.go();
    saving.reached().await;
    rig.clock.advance(chrono::Duration::seconds(5));
    let persist = rig.bus.gate(&format!("put:{place}"));
    saving.open();
    persist.reached().await;
    rig.stop();
    let stored = rig.ingress.hub.doc_get(&place).await.unwrap().unwrap();
    let later_entry = stored.value["begun"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["event"] == "later")
        .unwrap();
    assert!(later_entry.get("dispatched_at").is_none());

    running.stop().await.unwrap();
    rig.ingress = start(&rig.bus, &rig.state);
    Arc::get_mut(&mut rig.ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    decisions::load(&rig.ingress).await.unwrap();
    let running = serve(&rig.ingress).await;
    // Recover at t1 + 31 s (only 26 s after dispatch at t1 + 5 s): must anchor and wait 31 s.
    rig.clock.advance(chrono::Duration::seconds(26));
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!(rig.all(), 0);
    for step in [4, 26] {
        rig.clock.advance(chrono::Duration::seconds(step));
        assert_eq!(ask(&rig.bus, "unskip").await, "refused");
        assert_eq!(rig.all(), 0);
    }
    // 31 s after recovery anchor: settlement elapses and `blocked` can be written.
    rig.clock.advance(chrono::Duration::seconds(1));
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!(rig.at(12).len(), 1);
    assert!(!rig.at(12)[0].contains("newest word"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_decision_cursor_waits_for_the_stream_read_inside_save() {
    let mut rig = Rig::new();
    let faults = rig.faulty();
    let body = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let event = draft(decisions::DECIDED, "e-1", body, None);
    let place = rig.bus.connect("owner").publish(event).await.unwrap().place;
    // The scan succeeds. Looking up the stream for the new item fails once.
    faults.stream_failures.lock().unwrap().extend([false, true]);
    let mut scan = std::pin::pin!(decisions::load(&rig.ingress));
    assert!(futures::poll!(scan.as_mut()).is_pending());
    assert!(faults.stream_failures.lock().unwrap().is_empty());
    let cursor = "doc.forge.decisions";
    assert!(faults.doc_get(cursor).await.unwrap().is_none());
    rig.clock.advance(chrono::Duration::seconds(1));
    scan.await.unwrap();
    let saved = faults.doc_get(cursor).await.unwrap().unwrap();
    assert_eq!(saved.value["seq"], place.seq);
    let key = format!("doc.forge.recorded.{}", crate::fact::digest("e-1"));
    assert!(faults.doc_get(&key).await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_decision_without_its_renewed_token_is_replayed_before_advancing() {
    let mut rig = Rig::new();
    rig.stop();
    let body = with(decision("dec-1"), json!({"issue":"demo#12"}));
    let event = draft(decisions::DECIDED, "e-1", body, None);
    rig.bus.connect("owner").publish(event).await.unwrap();
    let key = format!("doc.forge.recorded.{}", crate::fact::digest("e-1"));
    let create = rig.bus.gate(&format!("create:{key}"));
    {
        let mut scan = std::pin::pin!(decisions::catch_up(&rig.ingress, missed::Which::New));
        assert!(futures::poll!(scan.as_mut()).is_pending());
        create.reached().await;
        let active = start(&rig.bus, &rig.state);
        assert!(
            active
                .unfinished("doc.forge.recorded.")
                .await
                .unwrap()
                .is_empty()
        );
        rig.bus.cut("doc.forge.owed.v2.recorded", 0);
        create.open();
        assert!(scan.await.is_err());
    }
    let hub = &rig.ingress.hub;
    assert!(hub.doc_get(&key).await.unwrap().is_some());
    assert!(hub.doc_get("doc.forge.decisions").await.unwrap().is_none());
    // A second standby sees the saved decision. It must restore the
    // token before it finishes the scan, even without a new create.
    let standby = start(&rig.bus, &rig.state);
    decisions::catch_up(&standby, missed::Which::New)
        .await
        .unwrap();
    assert!(hub.doc_get("doc.forge.decisions").await.unwrap().is_some());
    rig.restart().await;
    assert_eq!(rig.at(12).len(), 1);
}
