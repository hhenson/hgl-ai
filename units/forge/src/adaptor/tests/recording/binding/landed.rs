//! What has landed is closed on the forge (#3695).
use super::skip::{fault::FailReads, stall::Stall};
use super::*;
use crate::http::{Boxed, Request as Call, Transport};
use hgl_ai_kit::hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES};
use hgl_ai_kit::{Answer, Clock, Running};
use std::sync::atomic::Ordering;
use tokio::task::JoinHandle;

const MERGE: &str = "dddddddddddddddddddddddddddddddddddddddd";
const COMMENT: &str = "POST issues/40/comments";
const PULL: &str = "PATCH pulls/40";
const ISSUE: &str = "PATCH issues/12";
const QUIET: &str = "retry_s 30, shown 5";
const LEFT: &str = "retry_s 30, shown 5; issues left open: demo#12 by #40";

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    state: Arc<StdMutex<Forge>>,
    ingress: Arc<Ingress>,
    work: Option<JoinHandle<()>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn event(issue: Option<u64>) -> Draft {
    Draft::new(
        landings::SUBJECT,
        json!({"merge":{"merge_commit":MERGE,"resulting_main":MERGE,"previous_main":BASE},
            "units":[],"mark":"rules"}),
    )
    .id("merged-1")
    .about(About {
        repo: Some("demo".into()),
        issue,
        pr: Some(40),
        head: Some(HEAD.into()),
        ..Default::default()
    })
}

pub(super) fn message(clock: &dyn Clock, draft: Draft) -> Message {
    let (env, body) = draft.stamp("lander", clock);
    Message {
        env,
        body,
        place: Place::new("EVT", 9),
    }
}

/// The forge's record on the issue of what PR 40 says of it.
fn says(id: u64, action: &str) -> Value {
    json!({"id":id,"ref_action":action,
        "ref_issue":{"number":40,"repository":{"full_name":REPO}}})
}

impl Rig {
    /// Task 12 has PR 40, by a Ready, and the PR says that it closes the issue.
    async fn bound() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let mut task = issue(12);
        task["labels"] = json!([{"id":1,"name":"unit:demo"}]);
        let state = Arc::new(StdMutex::new(Forge {
            issue: task,
            issue_timeline: json!([says(5, "closes")]),
            open_items: json!([{"number":12},{"number":40}]),
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        let ready = ready_note(&ingress);
        assert_eq!(apply(&ingress, &ready).await, Handled::Done);
        let mut rig = Self {
            bus,
            clock,
            state,
            ingress,
            work: None,
        };
        rig.go();
        rig
    }

    fn go(&mut self) {
        self.work = Some(tokio::spawn(landings::work(self.ingress.clone())));
    }

    fn stop(&mut self) {
        if let Some(work) = self.work.take() {
            work.abort();
        }
    }

    fn forge<T>(&self, f: impl FnOnce(&mut Forge) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    fn pull(&self, change: impl FnOnce(&mut Value)) {
        self.forge(|f| change(f.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()));
    }

    async fn hear(&self, draft: Draft) -> Handled {
        let m = message(&self.clock, draft);
        let done = landings::handle(&self.ingress, self.ingress.hub.as_ref(), &m).await;
        self.idle().await;
        done
    }

    async fn idle(&self) {
        self.ingress.landings.idle(self.clock.now()).await;
    }

    async fn later(&self) {
        let wait = LandedFigures::default().retry_s.into();
        self.clock.advance(chrono::Duration::seconds(wait));
        self.idle().await;
    }

    /// As the program starts, up to the scan of the open items.
    async fn restart(&mut self) {
        self.stop();
        self.ingress = start(&self.bus, &self.state);
        landings::load(&self.ingress).await.unwrap();
        landings::once(&self.ingress).await;
        self.go();
        self.idle().await;
    }

    /// Read again what waits for it, and give the numbers.
    async fn read_again(&self) -> Vec<u64> {
        let waiting = std::mem::take(&mut *self.ingress.deferred.items());
        let hub = self.ingress.hub.as_ref();
        let repo = self.ingress.repos.values().next().unwrap();
        let numbers: Vec<_> = waiting.into_keys().map(|(_, number)| number).collect();
        for number in &numbers {
            let read = self.ingress.read(hub, repo, *number, None).await;
            assert_eq!(read, Ok(()), "{number}");
        }
        numbers
    }

    fn written(&self) -> Vec<String> {
        self.forge(|f| f.written.clone())
    }

    fn states(&self) -> [String; 2] {
        self.forge(|f| {
            let pull = f.pulls.iter().find(|p| p["number"] == 40).unwrap();
            [pull, &f.issue].map(|row| row["state"].as_str().unwrap().to_owned())
        })
    }

    fn comments(&self) -> Vec<String> {
        self.forge(|f| {
            let rows = f.comments.as_array().unwrap().iter();
            rows.map(|row| row["body"].as_str().unwrap().to_owned())
                .collect()
        })
    }

    fn trouble(&self) -> String {
        self.ingress.landings.check().detail
    }

    /// How far the landings are saved.
    async fn through(&self) -> u64 {
        let doc = self.ingress.hub.doc_get("doc.forge.landings").await;
        doc.unwrap().unwrap().value["seq"].as_u64().unwrap()
    }

    /// How often the hub was told that the issue is open.
    fn openings(&self) -> usize {
        let stored = self.bus.stored().into_iter().map(|m| m.decode().unwrap());
        stored.filter(|m| m.body["kind"] == "issue-opened").count()
    }
}

#[tokio::test(start_paused = true)]
async fn the_copy_of_the_issues_reads_what_a_ready_and_a_landing_wrote_on() {
    let rig = Rig::bound().await;
    let [task, pull] = [12, 40].map(|n| ("demo".to_owned(), n));
    assert_eq!(rig.ingress.find.take_heard(), std::slice::from_ref(&pull));
    assert_eq!(rig.hear(event(Some(12))).await, Handled::Done);
    assert_eq!(rig.ingress.find.take_heard(), [task, pull]);
}

#[tokio::test(start_paused = true)]
async fn a_landing_closes_its_pull_request_and_issue_once() {
    let mut rig = Rig::bound().await;
    for _ in 0..2 {
        assert_eq!(rig.hear(event(Some(12))).await, Handled::Done);
        rig.restart().await;
    }
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    assert_eq!(rig.states(), ["closed", "closed"]);
    let text =
        format!("Landed on `main` as {MERGE}, from head {HEAD}.\n\n<!-- forge-landed-{MERGE} -->");
    assert_eq!(rig.comments(), [text]);
    assert_eq!(rig.trouble(), QUIET);
    // What a person opens again stays open.
    rig.pull(|p| p["state"] = json!("open"));
    rig.forge(|f| f.issue["state"] = json!("open"));
    rig.hear(event(Some(12))).await;
    rig.restart().await;
    rig.later().await;
    assert_eq!(rig.written().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn the_issue_stays_open_unless_the_pull_request_says_that_it_closes_it() {
    let other = json!({"id":7,"ref_action":"closes",
        "ref_issue":{"number":41,"repository":{"full_name":REPO}}});
    for record in [
        json!([]),
        json!([{"id":6,"ref_action":"none","ref_issue":{"number":40,"repository":{"full_name":REPO}}}]),
        json!([says(5, "closes"), says(6, "reopens")]),
        json!([other]),
    ] {
        let rig = Rig::bound().await;
        rig.forge(|f| f.issue_timeline = record);
        rig.hear(event(Some(12))).await;
        assert_eq!(rig.written(), [COMMENT, PULL]);
        assert_eq!(rig.states(), ["closed", "open"]);
        assert_eq!(rig.trouble(), LEFT);
    }
}

#[tokio::test(start_paused = true)]
async fn an_issue_left_open_is_named_until_it_is_closed() {
    for how in ["read", "webhook", "start"] {
        let mut rig = Rig::bound().await;
        rig.ingress.reconcile().await.unwrap();
        rig.forge(|f| {
            f.issue_timeline = json!([says(5, "none")]);
            let close = turn(82, "close", DATE);
            f.timeline.as_array_mut().unwrap().push(close);
        });
        rig.hear(event(Some(12))).await;
        assert_eq!(rig.trouble(), LEFT);
        assert_eq!(rig.ingress.landings.check().level, hgl_ai_kit::Level::Ok);
        // Neither a read of the open issue nor a start hides it.
        rig.read_again().await;
        rig.restart().await;
        rig.ingress.reconcile().await.unwrap();
        assert_eq!(rig.trouble(), LEFT, "{how}");
        rig.forge(|f| {
            f.issue["state"] = json!("closed");
            f.issue["closed_at"] = json!(DATE);
            f.open_items = json!([]);
        });
        match how {
            "read" => {
                let repo = rig.ingress.repos.values().next().unwrap();
                rig.ingress.defer(repo, 12);
                rig.read_again().await;
            }
            "webhook" => {
                let issue = rig.forge(|f| f.issue.clone());
                let payload = json!({"repository":{"full_name":REPO},"action":"closed",
                    "sender":{"id":8},"issue":issue});
                let hook = signed("issues", payload);
                delivery(&rig.ingress, hook).await.unwrap();
            }
            // Closed while the adaptor was away.
            _ => (),
        }
        let told = if how == "start" { LEFT } else { QUIET };
        assert_eq!(rig.trouble(), told, "{how}");
        // The document still says that it was left open. After a read or a webhook the
        // issue is no longer tracked, so only the list of open items tells the start.
        for _ in 0..2 {
            rig.restart().await;
            assert_eq!(rig.trouble(), LEFT, "{how}");
            rig.ingress.reconcile().await.unwrap();
            assert_eq!(rig.trouble(), QUIET, "{how}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_check_names_five_issues_left_open_and_only_in_repositories_of_ours() {
    let mut rig = Rig::bound().await;
    let hub = rig.ingress.hub.clone();
    let left = async |repo: &str, issue: u64| {
        let pr = issue + 30;
        let key = crate::fact::digest(&(repo, pr, MERGE));
        let doc = json!({"repo":repo,"issue":issue,"pr":pr,"head":HEAD,"merge":MERGE,
            "settled":true,"left_open":true});
        let key = format!("doc.forge.landed.{key}");
        hub.doc_create(&key, doc).await.unwrap();
    };
    // One that v3 only follows has no row.
    left("another", 20).await;
    for issue in 21..=25 {
        left("demo", issue).await;
    }
    rig.restart().await;
    let five = "retry_s 30, shown 5; issues left open: demo#21 by #51, demo#22 by #52, \
                demo#23 by #53, demo#24 by #54, demo#25 by #55";
    assert_eq!(rig.trouble(), five);
    for issue in [26, 27] {
        left("demo", issue).await;
    }
    rig.restart().await;
    assert_eq!(rig.trouble(), format!("{five} and 2 more"));

    // `[forge.landed] shown` sets how many open issues the health check names.
    for bad in [
        LandedFigures {
            retry_s: 0,
            ..Default::default()
        },
        LandedFigures {
            shown: 0,
            ..Default::default()
        },
    ] {
        assert!(bad.valid().is_err());
    }
    let custom = LandedFigures {
        retry_s: 30,
        shown: 2,
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let host = "[forge]\nurl='http://127.0.0.1:1/x'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
                api_base='https://forge.example'\nowner='o'\nrepositories=[]\nmain_branch='main'\n\
                review_bot=''\n[forge.hub]\nurl='nats://h'\ncredential='c'\n\
                [forge.landed]\nshown = 2\n";
    std::fs::write(&file, host).unwrap();
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    let landings = landings::Landings::new(custom.valid().unwrap(), Some(file));
    Arc::get_mut(&mut rig.ingress).unwrap().landings = landings;
    landings::load(&rig.ingress).await.unwrap();
    assert_eq!(
        rig.trouble(),
        "retry_s 30, shown 2; issues left open: demo#21 by #51, demo#22 by #52 and 5 more"
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_to_the_settlement_still_tells_the_issue_left_open() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let mut ingress = start(&rig.bus, &rig.state);
    let faults = Arc::new(FailReads::new(ingress.hub.clone()));
    let key = crate::fact::digest(&("demo", 40, MERGE));
    let key = format!("doc.forge.landed.{key}");
    let lost = (key.clone(), true);
    faults.answers.lock().unwrap().push_back(lost);
    Arc::get_mut(&mut ingress).unwrap().hub = faults.clone();
    rig.ingress = ingress;
    rig.go();
    rig.forge(|f| f.issue_timeline = json!([says(5, "none")]));
    rig.hear(event(Some(12))).await;
    // It is written, and the adaptor does not know that.
    assert!(faults.answers.lock().unwrap().is_empty());
    assert!(rig.trouble().contains("the hub could not"));
    let doc = faults.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(doc.value["settled"], true);
    assert_eq!(doc.value["left_open"], true);
    // The next try goes by the document: one that read the issue would now close it.
    rig.forge(|f| f.issue_timeline = json!([says(5, "closes")]));
    rig.later().await;
    assert_eq!(rig.trouble(), LEFT);
    assert_eq!(rig.written(), [COMMENT, PULL]);
    assert_eq!(rig.states(), ["closed", "open"]);
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_a_landing_leaves_open_is_not_reported_as_opened_again() {
    // By hand: somebody closed the issue, which this pull request does not close.
    for by_hand in [false, true] {
        let rig = Rig::bound().await;
        rig.forge(|f| f.issue["updated_at"] = json!(DATE));
        rig.ingress.reconcile().await.unwrap();
        assert_eq!(rig.openings(), 1);
        // A label or a reference moves the time.
        rig.forge(|f| {
            f.issue["updated_at"] = json!("2026-12-23T05:00:00Z");
            f.issue_timeline = json!([says(5, "none")]);
            let close = json!({"id":82,"type":"close","created_at":DATE});
            f.timeline.as_array_mut().unwrap().push(close);
            if by_hand {
                f.issue["state"] = json!("closed");
                f.issue["closed_at"] = json!(DATE);
            }
        });
        rig.hear(event(Some(12))).await;
        assert_eq!(rig.written(), [COMMENT, PULL]);
        let read = rig.read_again().await;
        assert_eq!(rig.openings(), 1);
        assert_eq!(read, [12, 40]);
    }
}

/// A closure or reopening on the issue's timeline.
fn turn(id: u64, kind: &str, at: &str) -> Value {
    json!({"id":id,"type":kind,"created_at":at})
}

/// The landing is at the clock's start, on 2026-12-18.
const BEFORE: &str = "2026-12-17T10:00:00Z";
const AFTER: &str = "2026-12-19T10:00:00Z";

#[tokio::test(start_paused = true)]
async fn a_start_states_an_issue_left_open_only_if_it_was_opened_again_since() {
    // Old: the landing's document is from before it had `left_open` and `at`.
    for old in [false, true] {
        for (at, stated) in [(None, 0), (Some(BEFORE), 0), (Some(AFTER), 1)] {
            let mut rig = Rig::bound().await;
            rig.ingress.reconcile().await.unwrap();
            assert_eq!(rig.openings(), 1);
            rig.forge(|f| f.issue_timeline = json!([says(5, "none")]));
            rig.hear(event(Some(12))).await;
            assert_eq!(rig.states(), ["closed", "open"]);
            rig.stop();
            if old {
                let key = crate::fact::digest(&("demo", 40, MERGE));
                let key = format!("doc.forge.landed.{key}");
                let hub = rig.ingress.hub.clone();
                let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
                let fields = doc.value.as_object_mut().unwrap();
                assert_eq!(fields.remove("left_open"), Some(json!(true)));
                assert!(fields.remove("at").is_some());
                hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
            }
            rig.forge(|f| {
                f.issue["updated_at"] = json!("2026-12-23T05:00:00Z");
                if let Some(at) = at {
                    let rows = f.issue_timeline.as_array_mut().unwrap();
                    rows.extend([turn(6, "close", at), turn(7, "reopen", at)]);
                }
            });
            // The second start has nothing new to say.
            for _ in 0..2 {
                rig.restart().await;
                rig.ingress.reconcile().await.unwrap();
                assert_eq!(rig.openings(), 1 + stated, "old {old}, {at:?}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_reopening_after_many_records_is_seen() {
    // With the reference, the closure and the reopening: one page, one more, and
    // more than two.
    for before in [47, 48, 110] {
        for reopened in [false, true] {
            let mut rig = Rig::bound().await;
            rig.ingress.reconcile().await.unwrap();
            rig.forge(|f| f.issue_timeline = json!([says(5, "none")]));
            rig.hear(event(Some(12))).await;
            assert_eq!(rig.states(), ["closed", "open"]);
            rig.forge(|f| {
                f.issue["updated_at"] = json!("2026-12-23T05:00:00Z");
                let rows = f.issue_timeline.as_array_mut().unwrap();
                rows.extend(remarks(401..401 + before));
                rows.push(turn(900, "close", AFTER));
                let last = if reopened { "reopen" } else { "comment" };
                rows.push(turn(901, last, AFTER));
            });
            rig.restart().await;
            rig.ingress.reconcile().await.unwrap();
            let openings = 1 + usize::from(reopened);
            assert_eq!(rig.openings(), openings, "{before} {reopened}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_start_that_settles_a_landing_tells_a_reopening_from_an_issue_left_open() {
    for reopened in [false, true] {
        let mut rig = Rig::bound().await;
        rig.ingress.reconcile().await.unwrap();
        rig.stop();
        let lander = rig.bus.connect("lander");
        lander.publish(event(Some(12))).await.unwrap();
        rig.clock.advance(chrono::Duration::days(3));
        rig.forge(|f| {
            f.issue["updated_at"] = json!("2026-12-20T05:00:00Z");
            f.issue_timeline = json!([says(5, "none")]);
            if reopened {
                let rows = f.issue_timeline.as_array_mut().unwrap();
                rows.extend([turn(6, "close", AFTER), turn(7, "reopen", AFTER)]);
            }
        });
        rig.restart().await;
        assert_eq!(rig.states(), ["closed", "open"]);
        rig.ingress.reconcile().await.unwrap();
        assert_eq!(rig.openings(), 1 + usize::from(reopened));
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_before_the_landing_is_settled_states_no_opening() {
    for reopened in [false, true] {
        let rig = Rig::bound().await;
        rig.ingress.reconcile().await.unwrap();
        rig.forge(|f| {
            f.issue_timeline = json!([says(5, "none")]);
            f.write_answers = vec![Some(403)];
            let close = turn(82, "close", DATE);
            f.timeline.as_array_mut().unwrap().push(close);
        });
        rig.hear(event(Some(12))).await;
        assert!(rig.ingress.landings.holds("demo", 12));
        rig.forge(|f| {
            f.issue["updated_at"] = json!("2026-12-23T05:00:00Z");
            if reopened {
                let rows = f.issue_timeline.as_array_mut().unwrap();
                rows.extend([turn(6, "close", AFTER), turn(7, "reopen", AFTER)]);
            }
        });
        // As a refresh does that the start left.
        let repo = rig.ingress.repos.values().next().unwrap();
        rig.ingress.defer(repo, 12);
        assert_eq!(rig.read_again().await, [12]);
        assert_eq!(rig.openings(), 1);
        rig.later().await;
        assert!(!rig.ingress.landings.holds("demo", 12));
        assert_eq!(rig.read_again().await, [12, 40]);
        assert_eq!(rig.openings(), 1 + usize::from(reopened));
    }
}

#[tokio::test(start_paused = true)]
async fn the_operators_read_states_an_issue_left_open() {
    let rig = Rig::bound().await;
    rig.ingress.reconcile().await.unwrap();
    rig.forge(|f| f.issue_timeline = json!([says(5, "none")]));
    rig.hear(event(Some(12))).await;
    rig.forge(|f| f.issue["updated_at"] = json!("2026-12-23T05:00:00Z"));
    let hub = rig.ingress.hub.as_ref();
    let repo = rig.ingress.repos.values().next().unwrap();
    for (request, openings) in [(None, 1), (Some("read-1"), 2)] {
        let read = rig.ingress.read(hub, repo, 12, request).await;
        assert_eq!(read, Ok(()));
        assert_eq!(rig.openings(), openings);
    }
}

#[tokio::test(start_paused = true)]
async fn an_issue_left_open_waits_for_a_timeline_that_cannot_be_read() {
    let mut rig = Rig::bound().await;
    rig.ingress.reconcile().await.unwrap();
    rig.forge(|f| f.issue_timeline = json!([says(5, "none")]));
    rig.hear(event(Some(12))).await;
    rig.restart().await;
    rig.forge(|f| {
        f.issue["updated_at"] = json!("2026-12-23T05:00:00Z");
        f.issue_timeline = json!("not a list");
    });
    let later = rig.ingress.reconcile().await.unwrap();
    assert!(later.iter().any(|(_, number)| *number == 12));
    assert_eq!(rig.openings(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_lost_or_refused_write_is_told_and_done_once() {
    for (at, what) in [
        (0, "the comment"),
        (1, "to close #40"),
        (2, "to close issue #12"),
    ] {
        for answer in [None, Some(403)] {
            let mut rig = Rig::bound().await;
            rig.forge(|f| {
                f.plain = at;
                f.write_answers = vec![answer];
            });
            rig.hear(event(Some(12))).await;
            let trouble = rig.trouble();
            assert!(
                trouble.contains("demo#40") && trouble.contains(what),
                "{trouble}"
            );
            rig.restart().await;
            assert_eq!(rig.states(), ["closed", "closed"], "{what} {answer:?}");
            assert_eq!(rig.comments().len(), 1, "{what} {answer:?}");
            assert_eq!(rig.trouble(), QUIET);
        }
    }
}

settles_comments!(Rig::bound(), event(Some(12)), [PULL, ISSUE]);

/// The answer to the comment is lost, a retry finds it, and the close then fails.
#[tokio::test(start_paused = true)]
async fn a_comment_that_was_seen_once_is_not_sent_again_without_its_marker() {
    let rig = Rig::bound().await;
    rig.forge(|f| f.write_answers = vec![None, Some(403)]);
    rig.hear(event(Some(12))).await;
    rig.later().await;
    assert_eq!(rig.written(), [COMMENT, PULL]);
    rig.forge(|f| f.comments[0]["body"] = json!("Edited."));
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    rig.idle().await;
    assert_eq!(rig.written(), [COMMENT, PULL, PULL, ISSUE]);
    assert_eq!(rig.comments(), ["Edited."]);
    assert_eq!(rig.trouble(), QUIET);
}

/// The forge takes the settlement of #41, the hub does not save that, and the close fails.
#[tokio::test(start_paused = true)]
async fn an_accepted_comment_whose_save_fails_is_not_sent_again_without_its_marker() {
    for failures in [1, 2] {
        let mut rig = Rig::bound().await;
        ready_extras(&rig, "Also settles #41").await;
        let mark = crate::fact::digest(&("demo", 40, MERGE, 41));
        let marker = format!("<!-- forge-settled-{mark} -->");
        let key = crate::fact::digest(&("demo", 41, marker));
        let key = format!("doc.forge.comment.{key}");
        rig.bus.cut(&key, 1);
        if failures == 2 {
            rig.bus.cut(&key, 0);
        }
        rig.forge(|f| {
            // The first try closes #40 and #12. The first close of #41 is refused.
            f.plain = 4;
            f.write_answers = vec![Some(403)];
        });
        let settle = chrono::Duration::seconds(WriteFigures::default().settle_s.into());
        // After each try: what is wrong, and whether the record says that the forge has it.
        let tried = async |rig: &Rig, trouble: &str, saved: bool| {
            assert!(rig.trouble().contains(trouble), "{}", rig.trouble());
            let doc = rig.ingress.hub.doc_get(&key).await.unwrap().unwrap();
            assert_eq!(doc.value["answered"] == true, saved, "{trouble}");
            let posts = rig.written().into_iter();
            let posts = posts.filter(|write| write == "POST issues/41/comments");
            assert_eq!(posts.count(), 1, "{trouble}");
        };
        rig.hear(event(Some(12))).await;
        tried(&rig, "the hub did not save that", false).await;
        rig.forge(|f| f.extra_comments.get_mut(&41).unwrap()[0]["body"] = json!("Edited."));
        if failures == 2 {
            rig.clock.advance(settle);
            rig.idle().await;
            tried(&rig, "the hub could not be read or written", false).await;
        }
        // The save succeeds, and the close is refused.
        rig.clock.advance(settle);
        rig.idle().await;
        tried(&rig, "to close issue #41", true).await;
        rig.clock.advance(settle);
        rig.idle().await;
        tried(&rig, QUIET, true).await;
        rig.restart().await;
        tried(&rig, QUIET, true).await;
        rig.forge(|f| assert_eq!(f.extra_issues[&41]["state"], "closed"));
    }
}

/// The answer is lost, a read then shows the comment, and the hub does not save that.
#[tokio::test(start_paused = true)]
async fn a_comment_that_was_seen_is_not_sent_again_though_that_was_not_saved() {
    let rig = Rig::bound().await;
    let marker = format!("<!-- forge-landed-{MERGE} -->");
    let key = crate::fact::digest(&("demo", 40, marker));
    rig.bus.cut(&format!("doc.forge.comment.{key}"), 2);
    rig.forge(|f| f.write_answers = vec![None]);
    rig.hear(event(Some(12))).await;
    rig.later().await;
    assert_eq!(rig.written(), [COMMENT]);
    rig.forge(|f| f.comments[0]["body"] = json!("Edited."));
    let settle = WriteFigures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    rig.idle().await;
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    assert_eq!(rig.comments(), ["Edited."]);
    assert_eq!(rig.trouble(), QUIET);
}

/// Each answer to a comment breaks off after its status.
struct Broken(Arc<dyn Transport>);

impl Transport for Broken {
    fn send<'a>(&'a self, request: Call<'a>) -> Boxed<'a, crate::Result<Reply>> {
        Box::pin(async move {
            let post = request.method == Method::Post;
            let reply = self.0.send(request).await?;
            if post {
                return Err(crate::resp("POST", "broken body"));
            }
            Ok(reply)
        })
    }

    fn send_create<'a>(&'a self, request: Call<'a>) -> Boxed<'a, crate::Result<Reply>> {
        self.0.send_create(request)
    }

    fn send_status<'a>(&'a self, request: Call<'a>) -> Boxed<'a, crate::Result<u16>> {
        self.0.send_status(request)
    }
}

#[tokio::test(start_paused = true)]
async fn the_status_of_a_comment_counts_though_its_body_breaks_off() {
    for (answers, told) in [(vec![], QUIET), (vec![Some(403)], "HTTP 403")] {
        let mut rig = Rig::bound().await;
        rig.stop();
        rig.ingress = start(&rig.bus, &rig.state);
        let repos = &mut Arc::get_mut(&mut rig.ingress).unwrap().repos;
        let repo = repos.values_mut().next().unwrap();
        repo.transport = Arc::new(Broken(repo.transport.clone()));
        rig.go();
        rig.forge(|f| f.write_answers = answers);
        rig.hear(event(Some(12))).await;
        assert!(rig.trouble().contains(told), "{}", rig.trouble());
        // A refusal is tried again without the wait for a lost answer.
        rig.later().await;
        assert_eq!(rig.comments().len(), 1, "{told}");
        assert_eq!(rig.states(), ["closed", "closed"], "{told}");
        assert_eq!(rig.trouble(), QUIET);
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_at_any_write_to_the_hub_loses_and_repeats_nothing() {
    let key = crate::fact::digest(&("demo", 40, MERGE));
    // The landing is not saved: the kit gives it again.
    let mut rig = Rig::bound().await;
    rig.bus.cut(&format!("doc.forge.landed.{key}"), 0);
    assert!(matches!(rig.hear(event(Some(12))).await, Handled::Stuck(_)));
    assert_eq!(rig.written(), Vec::<String>::new());
    assert_eq!(rig.hear(event(Some(12))).await, Handled::Done);
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    // It is all closed, and the note of that is not saved.
    rig = Rig::bound().await;
    rig.bus.cut(&format!("doc.forge.landed.{key}"), 1);
    rig.hear(event(Some(12))).await;
    assert!(rig.trouble().contains("the hub could not"));
    rig.restart().await;
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    assert_eq!(rig.trouble(), QUIET);
}

#[tokio::test(start_paused = true)]
async fn what_somebody_did_already_is_not_done_again() {
    // The forge shows it as merged, as by the owner's own hand.
    let rig = Rig::bound().await;
    rig.pull(|p| {
        p["state"] = json!("closed");
        p["merged"] = json!(true);
    });
    rig.hear(event(Some(12))).await;
    assert_eq!(rig.written(), [ISSUE]);
    // Closed by hand: only the landed commit is missing.
    let rig = Rig::bound().await;
    rig.pull(|p| p["state"] = json!("closed"));
    rig.forge(|f| f.issue["state"] = json!("closed"));
    rig.hear(event(Some(12))).await;
    assert_eq!(rig.written(), [COMMENT]);
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_is_gone_ends_the_landing_and_is_not_read_again() {
    let mut rig = Rig::bound().await;
    rig.forge(|f| f.issue = Value::Null);
    rig.hear(event(Some(12))).await;
    for _ in 0..2 {
        assert_eq!(rig.written(), [COMMENT, PULL]);
        assert_eq!(rig.trouble(), QUIET);
        assert!(!rig.ingress.landings.holds("demo", 12));
        let item = ("demo".to_owned(), 12);
        assert!(!rig.ingress.deferred.items().contains_key(&item));
        rig.restart().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_landed_pull_request_that_is_gone_ends_its_deferred_read() {
    let rig = Rig::bound().await;
    rig.forge(|f| f.pulls.retain(|p| p["number"] != 40));
    rig.hear(event(Some(12))).await;
    assert_eq!(rig.written(), Vec::<String>::new());
    assert_eq!(rig.trouble(), LEFT);
    assert!(!rig.ingress.landings.holds("demo", 40));
    let repo = rig.ingress.repos.values().next().unwrap();
    let pr = ("demo".to_owned(), 40);
    assert!(rig.ingress.deferred.items().contains_key(&pr));
    let tracked = rig.ingress.hub.doc_keys("doc.forge.open.").await.unwrap();
    assert_eq!(tracked.len(), 1);

    rig.ingress.refresh(repo, 40).await;
    assert!(!rig.ingress.deferred.items().contains_key(&pr));
    let tracked = rig.ingress.hub.doc_keys("doc.forge.open.").await.unwrap();
    assert!(tracked.is_empty());

    // An issue left open that is deleted before its deferred read clears the check too.
    rig.forge(|f| f.issue = Value::Null);
    rig.ingress.refresh(repo, 12).await;
    let issue = ("demo".to_owned(), 12);
    assert!(!rig.ingress.deferred.items().contains_key(&issue));
    assert_eq!(rig.trouble(), QUIET);
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_that_is_named_as_the_issue_is_not_closed() {
    let rig = Rig::bound().await;
    rig.forge(|f| f.issue["pull_request"] = json!({"merged":false}));
    rig.hear(event(Some(12))).await;
    assert_eq!(rig.written(), [COMMENT, PULL]);
    assert_eq!(rig.states(), ["closed", "open"]);
    assert_eq!(rig.trouble(), LEFT);
}

#[tokio::test(start_paused = true)]
async fn only_the_adaptors_own_comment_counts_and_a_moved_branch_is_told() {
    let rig = Rig::bound().await;
    let quoted = format!("> <!-- forge-landed-{MERGE} -->");
    rig.forge(|f| f.comments = json!([{"id":1,"user":{"id":8},"body":quoted}]));
    rig.pull(|p| p["head"]["sha"] = json!(NEXT));
    rig.hear(event(Some(12))).await;
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    let text = rig.comments().pop().unwrap();
    assert!(text.contains(&format!(
        "from head {HEAD}. The branch has moved since: {NEXT}"
    )));
}

/// The contract's example of a landing by an override, for PR 40 of task 12.
fn by_override(change: impl FnOnce(&mut Value)) -> Draft {
    let dir = contracts();
    let file = "lander/evt.lander.landed.v1.examples/ok/by-override.json";
    let bytes = std::fs::read(dir.path().join(file)).unwrap();
    let place = Place::new("EVT", 1);
    let mut body = Message::decode(&bytes, place).unwrap().body;
    body["merge"]["merge_commit"] = json!(MERGE);
    change(&mut body["override"]);
    let mut draft = event(Some(12));
    draft.body = body;
    draft
}

#[tokio::test(start_paused = true)]
async fn a_landing_by_an_override_is_marked_with_what_did_not_hold() {
    // One that the forge shows as merged is marked too.
    for merged in [false, true] {
        let mut rig = Rig::bound().await;
        rig.pull(|p| p["merged"] = json!(merged));
        // The first try fails, so the comment is written from the document after a start.
        rig.forge(|f| f.write_answers = vec![Some(403)]);
        assert_eq!(rig.hear(by_override(|_| ())).await, Handled::Done);
        assert_eq!(rig.comments(), Vec::<String>::new());
        for _ in 0..2 {
            rig.restart().await;
        }
        let text = format!(
            "Landed on `main` as {MERGE}, from head {HEAD}.\n\n\
             **Landed by an override**, not by the landing rules.\n\n```text\n\
             Asked by: operator\n\n\
             Did not hold:\n\
             - gate (fails): one change, one unit: touches units/rules and units/state\n\n\
             Reason:\na defect in the one-unit check\n```\n\n<!-- forge-landed-{MERGE} -->"
        );
        assert_eq!(rig.comments(), [text], "merged {merged}");
        assert_eq!(rig.trouble(), QUIET);
        // The hub keeps no copy of what the forge has.
        let key = crate::fact::digest(&("demo", 40, MERGE));
        let key = format!("doc.forge.landed.{key}");
        let doc = rig.ingress.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(doc.value["settled"], true);
        assert!(doc.value.get("given").is_none(), "{}", doc.value);
    }
}

/// The scripted hub has no limits of size, so the test holds them itself.
#[tokio::test(start_paused = true)]
async fn the_longest_reason_of_an_override_fits_in_the_document() {
    let mut rig = Rig::bound().await;
    let draft = by_override(|record| record["reason"] = json!("\u{1f600}".repeat(240_000)));
    let sent = message(&rig.clock, draft.clone()).encode().len();
    assert!(sent <= MAX_MESSAGE_BYTES, "{sent}");
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    assert_eq!(rig.hear(draft).await, Handled::Done);
    let key = crate::fact::digest(&("demo", 40, MERGE));
    let key = format!("doc.forge.landed.{key}");
    let doc = rig.ingress.hub.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(doc.value["settled"], false);
    let size = doc.value.to_string().len();
    // An event of the full size has room too.
    assert!(size <= sent + MAX_DOC_BYTES - MAX_MESSAGE_BYTES, "{size}");
    rig.restart().await;
    let text = rig.comments().pop().unwrap();
    assert!(text.contains("**Landed by an override**"));
    assert!(text.contains("Reason:\n\u{1f600}"));
    assert_eq!(rig.states(), ["closed", "closed"]);
}

#[tokio::test(start_paused = true)]
async fn the_texts_of_an_override_are_masked_and_bounded_and_stay_in_their_block() {
    let rig = Rig::bound().await;
    let draft = by_override(|record| {
        record["unmet"] = json!([
            {"item":2,"name":"receipt","status":"missing","record":"``` @owner closes #7"},
            {"item":5,"name":"gate","status":"fails","record":"ran with token=abc123 set"}]);
        record["reason"] = json!(format!("password=hunter2 {}", "word ".repeat(20_000)));
    });
    assert_eq!(rig.hear(draft).await, Handled::Done);
    let text = rig.comments().pop().unwrap();
    // The block's fence is longer than the one in the record.
    let parts: Vec<_> = text.split("````").collect();
    assert_eq!(parts.len(), 3, "{text}");
    for line in [
        "- receipt (missing): ``` @owner closes #7\n",
        "- gate (fails): ran with [redacted] set\n",
        "Reason:\n[redacted] word",
    ] {
        assert!(parts[1].contains(line), "{line}");
    }
    assert!(!text.contains("abc123") && !text.contains("hunter2"));
    assert!(text.chars().count() < 65_000);
    let marker = format!("<!-- forge-landed-{MERGE} -->");
    let end = format!("\n\nThe rest is left out: it is too long.\n\n{marker}");
    assert_eq!(parts[2], end);
}

#[tokio::test(start_paused = true)]
async fn the_binding_names_the_task_where_the_lander_does_not() {
    let rig = Rig::bound().await;
    rig.hear(event(None)).await;
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
}

#[tokio::test(start_paused = true)]
async fn only_the_landers_word_on_a_repository_of_ours_closes_anything() {
    let mut rig = Rig::bound().await;
    let hub = rig.ingress.hub.as_ref();
    let mut foreign = message(&rig.clock, event(Some(12)));
    foreign.env.sender = "bridge.host-a".into();
    let mut empty = message(&rig.clock, event(Some(12)));
    empty.body["merge"]["merge_commit"] = json!("0".repeat(40));
    let mut nameless = message(&rig.clock, event(Some(12)));
    nameless.env.about.as_mut().unwrap().pr = None;
    for m in [foreign, empty, nameless] {
        let done = landings::handle(&rig.ingress, hub, &m).await;
        assert!(matches!(done, Handled::Refused(_)), "{done:?}");
    }
    // One that v3 only follows has no row.
    let mut followed = event(Some(12));
    followed.about.as_mut().unwrap().repo = Some("other".into());
    assert_eq!(rig.hear(followed).await, Handled::Done);
    // A configured row without a matching repository writes nothing either.
    rig.stop();
    rig.ingress = start(&rig.bus, &rig.state);
    Arc::get_mut(&mut rig.ingress).unwrap().rows = rows(&["demo", "missing"]);
    rig.go();
    let mut missing = event(Some(12));
    missing.about.as_mut().unwrap().repo = Some("missing".into());
    assert_eq!(rig.hear(missing).await, Handled::Done);
    assert_eq!(rig.written(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn a_landing_from_while_the_adaptor_was_away_is_closed_before_the_scan() {
    let mut rig = Rig::bound().await;
    rig.stop();
    // No consumer gives this one, as if it had passed the place already (#3469).
    let lander = rig.bus.connect("lander");
    lander.publish(event(Some(12))).await.unwrap();
    rig.restart().await;
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    rig.ingress.reconcile().await.unwrap();
    assert_eq!(rig.openings(), 0);
    // The next start goes on from there, also in a stream that was made again.
    let first = rig.through().await;
    rig.restart().await;
    assert!(rig.through().await >= first);
    rig.bus.remake_stream("EVT");
    rig.restart().await;
    assert_eq!(rig.through().await, 0);
    assert_eq!(rig.written().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_could_not_be_closed_yet_is_not_reported_as_open() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let lander = rig.bus.connect("lander");
    lander.publish(event(Some(12))).await.unwrap();
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    rig.restart().await;
    assert_eq!(rig.states(), ["open", "open"]);
    rig.ingress.reconcile().await.unwrap();
    assert_eq!(rig.openings(), 0);
    rig.later().await;
    assert_eq!(rig.states(), ["closed", "closed"]);
    // Both are read again now, whether or not a webhook comes.
    let read: Vec<_> = rig.ingress.deferred.items().keys().cloned().collect();
    assert_eq!(read, [("demo".into(), 12), ("demo".into(), 40)]);
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_from_before_still_counts_as_the_tasks_own() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        lose_reply: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let ready = ready_note(&ingress);
    assert!(matches!(apply(&ingress, &ready).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        let body = f.pulls[1]["body"].as_str().unwrap().to_owned();
        assert!(body.starts_with("Closes #12\n"), "{body}");
        f.pulls[1]["body"] = json!(body.replace("Closes", "Refs"));
    }
    assert_eq!(apply(&ingress, &ready).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn the_next_start_reads_on_from_the_last_landing_that_was_handled() {
    let mut rig = Rig::bound().await;
    rig.restart().await;
    let start = rig.through().await;
    let lander = rig.bus.connect("lander");
    let sent = lander.publish(event(Some(12))).await.unwrap();
    assert!(sent.place.seq > start);
    let mut m = message(&rig.clock, event(Some(12)));
    m.place = sent.place.clone();
    // One that is not saved is read again.
    let key = crate::fact::digest(&("demo", 40, MERGE));
    rig.bus.cut(&format!("doc.forge.landed.{key}"), 0);
    let hub = rig.ingress.hub.clone();
    let done = landings::handle(&rig.ingress, hub.as_ref(), &m).await;
    assert!(matches!(done, Handled::Stuck(_)));
    assert_eq!(rig.through().await, start);
    let done = landings::handle(&rig.ingress, hub.as_ref(), &m).await;
    assert_eq!(done, Handled::Done);
    assert_eq!(rig.through().await, sent.place.seq);
    // An older one that is given again takes nothing back.
    m.place = Place::new("EVT", 1);
    let done = landings::handle(&rig.ingress, hub.as_ref(), &m).await;
    assert_eq!(done, Handled::Done);
    assert_eq!(rig.through().await, sent.place.seq);
}

#[tokio::test(start_paused = true)]
async fn events_that_were_gone_before_a_start_are_told_until_the_next() {
    let mut rig = Rig::bound().await;
    rig.restart().await;
    assert_eq!(rig.trouble(), QUIET);
    rig.stop();
    let lander = rig.bus.connect("lander");
    let sent = lander.publish(event(Some(12))).await.unwrap();
    rig.bus.remove(&sent.place);
    rig.restart().await;
    let (trouble, seq) = (rig.trouble(), sent.place.seq);
    let gone = format!("1 events from EVT/{seq} to EVT/{seq} were gone");
    assert!(trouble.contains(&gone), "{trouble}");
    assert_eq!(rig.written(), Vec::<String>::new());
    // Also beside another trouble.
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    rig.hear(event(Some(12))).await;
    let trouble = rig.trouble();
    assert!(trouble.contains("demo#40 has landed"), "{trouble}");
    assert!(trouble.contains(&gone), "{trouble}");
    rig.later().await;
    rig.restart().await;
    assert_eq!(rig.trouble(), QUIET);
}

#[tokio::test(start_paused = true)]
async fn a_landing_whose_document_is_gone_holds_nothing_out_of_the_scan() {
    let mut rig = Rig::bound().await;
    rig.forge(|f| f.write_answers = vec![Some(503)]);
    rig.restart().await;
    rig.hear(event(Some(12))).await;
    assert!(rig.ingress.landings.holds("demo", 40));
    assert!(rig.ingress.landings.holds("demo", 12));
    let key = crate::fact::digest(&("demo", 40, MERGE));
    let key = format!("doc.forge.landed.{key}");
    let hub = rig.ingress.hub.clone();
    let doc = hub.doc_get(&key).await.unwrap().unwrap();
    hub.doc_delete(&key, doc.revision).await.unwrap();
    rig.later().await;
    assert!(!rig.ingress.landings.holds("demo", 40));
    assert!(!rig.ingress.landings.holds("demo", 12));
    assert_eq!(rig.trouble(), QUIET);
    assert_eq!(rig.states(), ["open", "open"]);
    let read: Vec<_> = rig.ingress.deferred.items().keys().cloned().collect();
    assert_eq!(read, [("demo".into(), 12), ("demo".into(), 40)]);
}

async fn ask(bus: &MemoryHub, way: &str) -> Value {
    let operator = bus.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let body = json!({"way":way,"item":{"id":"merged-1"},"reason":"the forge refuses it"});
    let request = Draft::new("req.forge.override", body);
    let Answer::Reply(reply) = operator.request(request, until).await.unwrap() else {
        panic!("missing {way} reply")
    };
    reply.body["state"].clone()
}

/// The kit has taken the landing, and no worker has tried it.
async fn serve(rig: &Rig, landing: Draft) -> Running {
    rig.bus.only("req.forge.*", &["operator"]);
    let hub = rig.ingress.hub.clone();
    let now = hub.clock().now();
    let service = Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .consume(&[landings::SUBJECT]);
    let running = service.start(read::Reader(rig.ingress.clone())).await;
    let mut running = running.unwrap();
    let lander = rig.bus.connect("lander");
    lander.publish(landing).await.unwrap();
    running.wait(|s| !s.handled.is_empty()).await;
    running
}

/// The forge refuses the comment each time, so the issue is read by no scan.
#[tokio::test(start_paused = true)]
async fn a_skip_ends_a_landing_that_the_forge_refuses_and_an_unskip_closes_it() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let running = serve(&rig, event(Some(12))).await;
    rig.forge(|f| f.write_answers = vec![Some(403), Some(403)]);
    rig.go();
    rig.idle().await;
    let trouble = rig.trouble();
    assert!(trouble.contains("(landing merged-1)"), "{trouble}");
    let fix = rig.ingress.landings.check().fix.unwrap();
    assert!(fix.contains("hgl-ai forge override skip"), "{fix}");
    assert!(rig.ingress.landings.holds("demo", 12));

    assert_eq!(ask(&rig.bus, "skip").await, "done");
    rig.later().await;
    assert!(!rig.ingress.landings.holds("demo", 12));
    assert_eq!(rig.trouble(), LEFT);
    assert_eq!(rig.states(), ["open", "open"]);
    // It stays so after a start, and without the forge's leave.
    rig.stop();
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!(rig.states(), ["open", "open"]);
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!(rig.states(), ["closed", "closed"]);
    assert_eq!(rig.comments().len(), 1);
    running.stop().await.unwrap();
}

/// A retry of a landing hangs at the forge, first in a read and then in a write.
#[tokio::test(start_paused = true)]
async fn a_skip_during_a_slow_close_lets_no_write_begin_and_none_go_untold() {
    for skipped in [true, false] {
        let mut rig = Rig::bound().await;
        rig.stop();
        let mut ingress = start(&rig.bus, &rig.state);
        let stall = Stall::over(&mut ingress, "/pulls/40", false);
        rig.ingress = ingress;
        let running = serve(&rig, event(Some(12))).await;
        rig.forge(|f| f.write_answers = vec![Some(403)]);
        rig.go();
        rig.idle().await;
        assert_eq!(rig.written(), [COMMENT]);
        let hub = rig.ingress.hub.clone();
        let hold = async || {
            let doc = hub.doc_get("doc.forge.stuck.merged-1").await;
            doc.unwrap().unwrap().value["hold"].clone()
        };

        stall.on.store(true, Ordering::SeqCst);
        let wait = LandedFigures::default().retry_s.into();
        rig.clock.advance(chrono::Duration::seconds(wait));
        stall.reached.notified().await;
        assert_eq!(hold().await, "stuck");
        if skipped {
            assert_eq!(ask(&rig.bus, "skip").await, "done");
            stall.on.store(false, Ordering::SeqCst);
            stall.release.notify_one();
            rig.idle().await;
            rig.later().await;
            // The retry went on after its read, and wrote nothing.
            assert_eq!(rig.written(), [COMMENT]);
            assert_eq!(rig.states(), ["open", "open"]);
            assert_eq!(rig.trouble(), LEFT);
        } else {
            stall.release.notify_one();
            stall.reached.notified().await;
            // It closes the pull request now. The kit takes no skip from here.
            assert_eq!(hold().await, "trying");
            stall.on.store(false, Ordering::SeqCst);
            stall.release.notify_one();
            rig.idle().await;
            assert_eq!(hold().await, "past");
            assert_eq!(rig.states(), ["closed", "closed"]);
            assert_eq!(rig.trouble(), QUIET);
            assert_eq!(ask(&rig.bus, "skip").await, "refused");
        }
        running.stop().await.unwrap();
    }
}

/// A skip settles it without the comment, so what the comment says is kept until then.
#[tokio::test(start_paused = true)]
async fn an_unskip_of_a_landing_by_an_override_still_says_so() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let running = serve(&rig, by_override(|_| ())).await;
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    rig.go();
    rig.idle().await;
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    rig.later().await;
    assert_eq!(rig.comments(), Vec::<String>::new());
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    let text = rig.comments().pop().unwrap();
    assert!(text.contains("**Landed by an override**"), "{text}");
    assert!(text.contains("Asked by: operator"), "{text}");
    assert_eq!(rig.states(), ["closed", "closed"]);
    running.stop().await.unwrap();
}

/// A landing without `about.issue` that is skipped before it is saved still finds its
/// bound issue on unskip, closing it or tracking it as left open.
#[tokio::test(start_paused = true)]
async fn unskip_after_skip_before_save_resolves_the_bound_issue() {
    for closes in [true, false] {
        let mut rig = Rig::bound().await;
        rig.stop();
        if !closes {
            rig.forge(|f| f.issue_timeline = json!([says(5, "none")]));
        }
        rig.bus.only("req.forge.*", &["operator"]);
        let key = crate::fact::digest(&("demo", 40, MERGE));
        let key = format!("doc.forge.landed.{key}");
        rig.bus.cut(&key, 0);
        let hub = rig.ingress.hub.clone();
        let now = hub.clock().now();
        let mut running = Service::new(ROLE, "test", hub.clone())
            .boot(now, None)
            .started(now)
            .consume(&[landings::SUBJECT])
            .start(read::Reader(rig.ingress.clone()))
            .await
            .unwrap();
        let lander = rig.bus.connect("lander");
        lander.publish(event(None)).await.unwrap();
        let status = running
            .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
            .await;
        assert_eq!(status.stuck.unwrap().0, "merged-1", "closes {closes}");
        assert!(hub.doc_get(&key).await.unwrap().is_none());

        assert_eq!(ask(&rig.bus, "skip").await, "done");
        assert!(hub.doc_get(&key).await.unwrap().is_none());
        assert_eq!(ask(&rig.bus, "unskip").await, "done");

        let doc = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(doc.value["settled"], true);
        assert_eq!(doc.value["issue"], 12);
        assert_eq!(doc.value["left_open"], !closes);
        if closes {
            assert_eq!(rig.states(), ["closed", "closed"]);
            assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
            assert_eq!(rig.trouble(), QUIET);
        } else {
            assert_eq!(rig.states(), ["closed", "open"]);
            assert_eq!(rig.written(), [COMMENT, PULL]);
            assert_eq!(rig.trouble(), LEFT);
        }
        running.stop().await.unwrap();
    }
}

/// An attempt that runs while an unskip is closing the forge waits for the same key, so
/// it cannot commit `skipped: true` under the unskip's feet.
#[tokio::test(start_paused = true)]
async fn an_attempt_waits_for_a_running_unskip_instead_of_racing_the_document() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let mut ingress = start(&rig.bus, &rig.state);
    let stall = Stall::over(&mut ingress, "/pulls/40", false);
    rig.ingress = ingress;
    let running = serve(&rig, event(Some(12))).await;
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    landings::once(&rig.ingress).await;
    assert_eq!(ask(&rig.bus, "skip").await, "done");

    stall.on.store(true, Ordering::SeqCst);
    let bus = rig.bus.clone();
    let unskip = tokio::spawn(async move { ask(&bus, "unskip").await });
    stall.reached.notified().await;

    let mut trying = landings::once(&rig.ingress).boxed();
    assert!(futures::poll!(&mut trying).is_pending());

    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_one();
    assert_eq!(unskip.await.unwrap(), "done");
    trying.await;

    let key = crate::fact::digest(&("demo", 40, MERGE));
    let key = format!("doc.forge.landed.{key}");
    let doc = rig.ingress.hub.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(doc.value["settled"], true);
    assert_ne!(doc.value["skipped"], true);
    assert_eq!(doc.value["left_open"], false);
    assert_eq!(rig.states(), ["closed", "closed"]);
    assert_eq!(rig.trouble(), QUIET);
    running.stop().await.unwrap();
}

/// When an attempt has already read the skipped mark and is about to commit it, an unskip
/// waits for the same key rather than winning first and letting the attempt overwrite
/// `last` with `left_open: true`.
#[tokio::test(start_paused = true)]
async fn an_unskip_waits_for_a_running_attempt_and_never_leaves_the_closed_issue_reported_open() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let running = serve(&rig, event(Some(12))).await;
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    landings::once(&rig.ingress).await;
    assert_eq!(ask(&rig.bus, "skip").await, "done");

    let key = crate::fact::digest(&("demo", 40, MERGE));
    let key = format!("doc.forge.landed.{key}");
    let hub = rig.ingress.hub.clone();
    let aside_key = "doc.forge.aside.merged-1";
    let aside_doc = hub.doc_get(aside_key).await.unwrap().unwrap();
    let mut aside: hgl_ai_kit::Aside = serde_json::from_value(aside_doc.value).unwrap();
    aside.unskip = Some(hgl_ai_kit::Taken {
        request: "u-1".into(),
        attempt: "a-1".into(),
        until: rig.clock.now() + chrono::Duration::minutes(5),
        given: false,
        refused: None,
    });
    hub.doc_update(aside_key, json!(aside), aside_doc.revision)
        .await
        .unwrap();
    let unskip_msg = aside.message().unwrap();

    let updating = rig.bus.gate(&format!("put:{key}"));
    let ingress = rig.ingress.clone();
    let trying = tokio::spawn(async move { landings::once(&ingress).await });
    updating.reached().await;

    let mut unskip = landings::handle(&rig.ingress, hub.as_ref(), &unskip_msg).boxed();
    assert!(futures::poll!(&mut unskip).is_pending());

    updating.open();
    trying.await.unwrap();
    assert_eq!(unskip.await, Handled::Done);

    let doc = hub.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(doc.value["settled"], true);
    assert_ne!(doc.value["skipped"], true);
    assert_eq!(doc.value["left_open"], false);
    assert_eq!(rig.states(), ["closed", "closed"]);
    assert_eq!(rig.trouble(), QUIET);
    running.stop().await.unwrap();
}

/// The unskip closed all and the hub's answer to its record is lost. The next one closes
/// nothing, and still ends what the skip said of the issue.
#[tokio::test(start_paused = true)]
async fn an_unskip_after_a_lost_answer_tells_the_issue_as_closed() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let mut ingress = start(&rig.bus, &rig.state);
    let faults = Arc::new(FailReads::new(ingress.hub.clone()));
    Arc::get_mut(&mut ingress).unwrap().hub = faults.clone();
    rig.ingress = ingress;
    let running = serve(&rig, event(Some(12))).await;
    rig.forge(|f| f.write_answers = vec![Some(403)]);
    landings::once(&rig.ingress).await;
    assert_eq!(ask(&rig.bus, "skip").await, "done");
    landings::once(&rig.ingress).await;
    assert_eq!(rig.trouble(), LEFT);

    let key = crate::fact::digest(&("demo", 40, MERGE));
    let key = format!("doc.forge.landed.{key}");
    faults.answers.lock().unwrap().push_back((key, true));
    assert_eq!(ask(&rig.bus, "unskip").await, "refused");
    assert_eq!(rig.states(), ["closed", "closed"]);
    let written = rig.written();
    assert_eq!(ask(&rig.bus, "unskip").await, "done");
    assert_eq!(rig.written(), written);
    assert_eq!(rig.trouble(), QUIET);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_unskip_tells_no_longer_of_an_issue_that_is_gone() {
    // Whether the hub's answer to the settlement is lost.
    for lost in [false, true] {
        let mut rig = Rig::bound().await;
        rig.stop();
        let mut ingress = start(&rig.bus, &rig.state);
        let faults = Arc::new(FailReads::new(ingress.hub.clone()));
        Arc::get_mut(&mut ingress).unwrap().hub = faults.clone();
        rig.ingress = ingress;
        let running = serve(&rig, event(Some(12))).await;
        rig.forge(|f| f.write_answers = vec![Some(403)]);
        landings::once(&rig.ingress).await;
        assert_eq!(ask(&rig.bus, "skip").await, "done");
        landings::once(&rig.ingress).await;
        assert_eq!(rig.trouble(), LEFT);

        rig.forge(|f| f.issue = Value::Null);
        if lost {
            let key = crate::fact::digest(&("demo", 40, MERGE));
            let key = format!("doc.forge.landed.{key}");
            faults.answers.lock().unwrap().push_back((key, true));
            assert_eq!(ask(&rig.bus, "unskip").await, "refused");
            assert!(faults.answers.lock().unwrap().is_empty());
        }
        assert_eq!(ask(&rig.bus, "unskip").await, "done");
        assert_eq!(rig.trouble(), QUIET, "{lost}");
        running.stop().await.unwrap();
        // Nor does a start.
        rig.restart().await;
        assert_eq!(rig.trouble(), QUIET, "{lost}");
    }
}

/// A try waits for the forge. The same landing, given again, does not wait for that try.
#[tokio::test(start_paused = true)]
async fn a_landing_that_comes_again_does_not_wait_for_a_slow_close() {
    let mut rig = Rig::bound().await;
    rig.stop();
    let mut ingress = start(&rig.bus, &rig.state);
    let stall = Stall::over(&mut ingress, "/pulls/40", false);
    rig.ingress = ingress;
    let hub = rig.ingress.hub.clone();
    let m = message(&rig.clock, event(Some(12)));
    let done = landings::handle(&rig.ingress, hub.as_ref(), &m).await;
    assert_eq!(done, Handled::Done);
    stall.on.store(true, Ordering::SeqCst);
    rig.go();
    stall.reached.notified().await;
    let again = landings::handle(&rig.ingress, hub.as_ref(), &m).now_or_never();
    assert_eq!(again, Some(Handled::Done));
    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_one();
    rig.idle().await;
    assert_eq!(rig.states(), ["closed", "closed"]);
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
    assert_eq!(rig.trouble(), QUIET);
}

#[tokio::test(start_paused = true)]
async fn a_landing_settles_extra_issues_once_and_keeps_its_own_task_open() {
    for lose_at in [2, 3] {
        let mut rig = Rig::bound().await;
        ready_extras(&rig, "Part of #12\nAlso settles #41, #43").await;
        rig.forge(|f| {
            let mut closed = issue(43);
            closed["state"] = json!("closed");
            f.extra_issues.insert(43, closed);
            f.plain = lose_at;
            f.write_answers = vec![None];
        });
        assert_eq!(rig.hear(event(Some(12))).await, Handled::Done);
        if lose_at == 3 {
            rig.forge(|f| f.extra_issues.get_mut(&41).unwrap()["state"] = json!("open"));
        }
        rig.restart().await;
        assert_eq!(
            rig.written(),
            [COMMENT, PULL, "POST issues/41/comments", "PATCH issues/41"]
        );
        assert_eq!(rig.states(), ["closed", "open"]);
        rig.forge(|f| {
            assert_eq!(
                f.extra_issues[&41]["state"],
                if lose_at == 3 { "open" } else { "closed" }
            );
            let comments = f.extra_comments[&41].as_array().unwrap();
            assert_eq!(comments.len(), 1);
            let text = comments[0]["body"].as_str().unwrap();
            assert!(text.contains("pull request #40"));
            assert!(text.contains(MERGE));
            f.extra_issues.get_mut(&41).unwrap()["state"] = json!("open");
        });
        assert_eq!(rig.hear(event(Some(12))).await, Handled::Done);
        rig.restart().await;
        assert_eq!(rig.written().len(), 4);
        rig.forge(|f| assert_eq!(f.extra_issues[&41]["state"], "open"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_restart_resumes_remaining_issues_after_one_was_reopened() {
    let mut rig = Rig::bound().await;
    ready_extras(&rig, "Also settles #41, #43").await;
    rig.forge(|f| {
        f.plain = 4;
        f.write_answers = vec![Some(403)];
    });
    rig.hear(event(Some(12))).await;
    rig.forge(|f| {
        assert_eq!(f.extra_issues[&41]["state"], "closed");
        f.extra_issues.get_mut(&41).unwrap()["state"] = json!("open");
        assert_eq!(f.issue["state"], "closed");
        f.issue["state"] = json!("open");
    });
    rig.restart().await;
    rig.forge(|f| {
        assert_eq!(f.extra_issues[&41]["state"], "open");
        assert_eq!(f.extra_issues[&43]["state"], "closed");
    });
    assert_eq!(rig.states(), ["closed", "open"]);
    assert_eq!(
        rig.written().iter().filter(|write| *write == ISSUE).count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn landing_uses_the_accepted_ready_after_description_edits_and_branch_moves() {
    for head in [HEAD, NEXT] {
        let rig = Rig::bound().await;
        ready_extras(&rig, "Also settles #41").await;
        rig.pull(|pull| {
            let marker = pull["body"].as_str().unwrap().lines().last().unwrap();
            pull["body"] = json!(format!(
                "Closes #12\nAlso settles #43, other/repo#44\n\n{marker}"
            ));
            pull["head"]["sha"] = json!(head);
        });
        rig.hear(event(Some(12))).await;
        rig.forge(|f| {
            assert_eq!(f.extra_issues[&41]["state"], "closed");
            assert!(!f.extra_issues.contains_key(&43));
        });
        assert_eq!(rig.states(), ["closed", "closed"]);
    }
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_disappears_after_ready_does_not_hold_other_closures() {
    let rig = Rig::bound().await;
    ready_extras(&rig, "Also settles #41, #43").await;
    rig.forge(|f| {
        f.extra_issues
            .insert(41, json!({"number":41,"pull_request":{}}));
    });
    rig.hear(event(Some(12))).await;
    rig.forge(|f| assert_eq!(f.extra_issues[&43]["state"], "closed"));
    assert_eq!(rig.states(), ["closed", "closed"]);
}

async fn ready_extras(rig: &Rig, text: &str) {
    let mut ready = ready_note(&rig.ingress);
    ready.env.id = "extra-settlement".into();
    ready.body["text"] = json!(text);
    assert_eq!(apply(&rig.ingress, &ready).await, Handled::Done);
    rig.forge(|f| f.written.clear());
}

#[tokio::test(start_paused = true)]
async fn another_landing_close_does_not_confirm_a_failed_settlement() {
    let mut rig = Rig::bound().await;
    ready_extras(&rig, "Also settles #41").await;
    rig.forge(|f| {
        f.plain = 3;
        f.write_answers = vec![Some(502)];
    });
    rig.hear(event(Some(12))).await;
    // Another landing has #41 as its own task: it closes it and leaves no comment there.
    let hub = rig.ingress.hub.as_ref();
    let repo = rig.ingress.repos.values().next().unwrap();
    let writer = rig.forge(|f| f.actor);
    let closes = &rig.ingress.landings.closes;
    let another = async || {
        let turn = closes.turn(hub, repo, 41, 120).await;
        let claimed = turn.claim(writer, "another", None).await;
        turn.ended("another", true).await;
        claimed
    };
    // The gateway's answer proves nothing: the close can still arrive.
    assert!(another().await.unwrap_err().contains("can still arrive"));
    rig.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(another().await, Ok(true));
    rig.forge(|f| {
        let rows = f
            .extra_timeline
            .get_mut(&41)
            .unwrap()
            .as_array_mut()
            .unwrap();
        let id = 100 + rows.len();
        rows.push(json!({"id":id,"type":"close","user":{"id":writer}}));
    });
    // Somebody opened it again, so the other has its close and this one is still to come.
    assert_eq!(another().await, Ok(false));
    rig.restart().await;
    rig.forge(|f| {
        assert_eq!(f.extra_issues[&41]["state"], "closed");
        assert_eq!(f.extra_comments[&41].as_array().unwrap().len(), 1);
    });
}

#[tokio::test(start_paused = true)]
async fn a_task_that_was_reopened_before_its_close_was_saved_stays_open() {
    let landed = format!(
        "doc.forge.landed.{}",
        crate::fact::digest(&("demo", 40, MERGE))
    );
    let task = format!("doc.forge.landing-task.{}", crate::fact::digest(&landed));
    // With other issues to settle its result has a record of its own.
    for (text, record, writes) in [("Ready.", landed, 1), ("Also settles #41", task, 0)] {
        let mut rig = Rig::bound().await;
        ready_extras(&rig, text).await;
        rig.bus.cut(&record, writes);
        rig.hear(event(Some(12))).await;
        assert!(rig.trouble().contains("the hub could not"), "{text}");
        assert_eq!(rig.states(), ["closed", "closed"], "{text}");
        rig.forge(|f| f.issue["state"] = json!("open"));
        rig.restart().await;
        assert_eq!(rig.trouble(), QUIET, "{text}");
        assert_eq!(rig.states(), ["closed", "open"], "{text}");
        let written = rig.written();
        assert_eq!(written.iter().filter(|w| *w == ISSUE).count(), 1, "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_close_belongs_to_the_last_claim_before_it() {
    let rig = Rig::bound().await;
    let hub = rig.ingress.hub.as_ref();
    let repo = rig.ingress.repos.values().next().unwrap();
    let writer = rig.forge(|f| f.actor);
    let closes = &rig.ingress.landings.closes;
    let row = |id: u64, kind: &str, user: u64, at: &str| json!({"id":id,"type":kind,"user":{"id":user},"created_at":at});
    let show = |rows: Value| rig.forge(|f| f.extra_timeline.insert(41, rows));
    let closed = async |by: &str, seen| {
        let turn = closes.turn(hub, repo, 41, 120).await;
        let claimed = turn.claim(writer, by, seen).await.unwrap();
        turn.ended(by, true).await;
        !claimed
    };
    let early = row(1, "close", writer, "2026-01-01T00:00:00Z");
    show(json!([early]));
    assert!(!closed("first", None).await, "a close from before");
    let other = row(2, "close", writer + 1, "2026-01-02T00:00:00Z");
    show(json!([early, other]));
    assert!(!closed("first", None).await, "a close by a person");
    // The second read only the recent records, and there was none.
    let since = "2026-01-04T00:00:00Z".parse().unwrap();
    assert!(!closed("second", Some((0, since))).await);
    let late = row(4, "close", writer, "2026-01-05T00:00:00Z");
    show(json!([early, other, late]));
    assert!(closed("second", None).await);
    let own = row(3, "close", writer, "2026-01-03T00:00:00Z");
    show(json!([early, other, own, late]));
    assert!(closed("first", None).await);
    show(json!([early, other, late]));
    assert!(!closed("first", None).await, "the close of the second");
}

#[tokio::test(start_paused = true)]
async fn no_other_claims_an_issue_while_a_close_can_still_arrive() {
    let rig = Rig::bound().await;
    let hub = rig.ingress.hub.as_ref();
    let repo = rig.ingress.repos.values().next().unwrap();
    let writer = rig.forge(|f| f.actor);
    let closes = &rig.ingress.landings.closes;
    let wait = |s| rig.clock.advance(chrono::Duration::seconds(s));
    let turn = async || closes.turn(hub, repo, 41, 120).await;
    let claim = async |by: &str| turn().await.claim(writer, by, None).await;
    let refused =
        |claimed: std::result::Result<bool, String>| claimed.unwrap_err().contains("still arrive");

    // The time counts from the end of the request, however late it was sent.
    let first = turn().await;
    assert_eq!(first.claim(writer, "a", None).await, Ok(true));
    wait(500);
    first.ended("a", false).await;
    drop(first);
    wait(119);
    assert!(refused(claim("b").await));
    // One that looked at the issue before the time was over looks again.
    let early = turn().await;
    wait(1);
    assert!(refused(early.claim(writer, "b", None).await));
    drop(early);
    assert_eq!(claim("b").await, Ok(true));

    // The end of that one was not saved: the time counts from when the next finds it so.
    wait(500);
    assert!(refused(claim("c").await));
    wait(119);
    assert!(refused(claim("c").await));
    wait(1);
    let third = turn().await;
    assert_eq!(third.claim(writer, "c", None).await, Ok(true));
    third.ended("c", false).await;
    drop(third);
    // It does not send a second one either, but it knows its close once that shows.
    wait(119);
    assert!(refused(claim("c").await));
    rig.forge(|f| {
        let close = json!({"id":900,"type":"close","user":{"id":writer}});
        f.extra_timeline.insert(41, json!([close]));
    });
    assert_eq!(claim("c").await, Ok(false));
    wait(1);
    let fourth = turn().await;
    assert_eq!(fourth.claim(writer, "d", None).await, Ok(true));
    // With an answer to all that it sent nobody waits.
    fourth.ended("d", true).await;
    drop(fourth);
    assert_eq!(claim("e").await, Ok(true));
}

#[tokio::test(start_paused = true)]
async fn a_close_that_can_still_arrive_is_not_sent_again() {
    // A gateway's error and an acceptance prove nothing, the forge's refusal does.
    for (status, waits) in [(502, 4), (202, 4), (403, 1)] {
        let rig = Rig::bound().await;
        rig.forge(|f| {
            f.plain = 2;
            f.write_answers = vec![Some(status)];
        });
        rig.hear(event(Some(12))).await;
        for _ in 0..waits {
            assert_eq!(rig.written(), [COMMENT, PULL, ISSUE], "{status}");
            assert_eq!(rig.states(), ["closed", "open"], "{status}");
            rig.later().await;
        }
        assert_eq!(rig.written(), [COMMENT, PULL, ISSUE, ISSUE], "{status}");
        assert_eq!(rig.states(), ["closed", "closed"], "{status}");
        assert_eq!(rig.trouble(), QUIET, "{status}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_landing_with_a_verified_binding_ignores_an_unreadable_other_task() {
    let rig = Rig::bound().await;
    ready::load(&rig.ingress).await.unwrap();
    let other = "doc.forge.binding.other";
    rig.ingress.hub.doc_create(other, json!({})).await.unwrap();
    let mut faults = FailReads::new(rig.ingress.hub.clone());
    faults.invalid = Some(other);
    let m = message(&rig.clock, event(None));
    assert_eq!(
        landings::handle(&rig.ingress, &faults, &m).await,
        Handled::Done
    );
    rig.idle().await;
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
}

#[tokio::test(start_paused = true)]
async fn a_landing_waits_for_repair_of_its_indexed_binding() {
    let rig = Rig::bound().await;
    let hub = rig.ingress.hub.as_ref();
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    let original = hub.doc_get(&key).await.unwrap().unwrap();
    let damaged = hub
        .doc_update(&key, json!({}), original.revision)
        .await
        .unwrap();
    assert!(matches!(rig.hear(event(None)).await, Handled::Stuck(_)));
    assert!(rig.written().is_empty());
    hub.doc_update(&key, original.value, damaged).await.unwrap();
    assert_eq!(rig.hear(event(None)).await, Handled::Done);
    assert_eq!(rig.written(), [COMMENT, PULL, ISSUE]);
}
