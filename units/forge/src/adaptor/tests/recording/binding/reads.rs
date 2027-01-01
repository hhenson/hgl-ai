//! `pull-request-read`, the one event that says a pull request is no draft.
use super::transitions::snapshots;
use super::*;
use tokio::task::JoinHandle;

const LATER: &str = "2026-12-18T17:00:01Z";
const REVIEWED: &str = "Didn't find any major issues.\n\n**Reviewed commit:** `aaaaaaaaaa`";

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    state: Arc<StdMutex<Forge>>,
    ingress: Arc<Ingress>,
    work: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.work.abort();
    }
}

fn working(ingress: &Arc<Ingress>) -> JoinHandle<()> {
    tokio::spawn(pulls::work(ingress.clone()))
}

impl Rig {
    /// Nothing is published yet.
    fn new() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let work = working(&ingress);
        Self {
            bus,
            clock,
            state,
            ingress,
            work,
        }
    }

    /// Task 12 has PR 40, by a Ready.
    async fn bound() -> Self {
        let rig = Self::new();
        rig.ready().await;
        rig
    }

    async fn ready(&self) {
        let head = self.forge(|f| f.head);
        let mut msg = ready_note(&self.ingress);
        msg.env.about.as_mut().unwrap().head = Some(head.into());
        assert_eq!(apply(&self.ingress, &msg).await, Handled::Done);
        self.idle().await;
    }

    fn forge<T>(&self, f: impl FnOnce(&mut Forge) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// Change PR 40 as the forge shows it.
    fn pull(&self, change: impl FnOnce(&mut Value)) {
        self.forge(|f| change(f.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()));
    }

    fn push(&self, id: u64, head: &'static str) {
        self.forge(|f| {
            f.head = head;
            f.pulls[1]["head"]["sha"] = json!(head);
            f.timeline.as_array_mut().unwrap().push(push(id, head));
            f.ref_updates.push(head);
        });
    }

    async fn idle(&self) {
        let now = self.ingress.hub.clock().now();
        self.ingress.pulls.idle(now).await;
    }

    async fn hook(&self, action: &str) {
        self.send(action, None).await;
    }

    /// Forgejo names what an edit changed.
    async fn edited(&self, changes: Value) {
        self.send("edited", Some(changes)).await;
    }

    async fn send(&self, action: &str, changes: Option<Value>) {
        let pull = self.forge(|f| f.pulls.iter().find(|p| p["number"] == 40).unwrap().clone());
        let mut payload = json!({"repository":{"full_name":REPO},"action":action,
            "sender":{"id":8},"pull_request":pull});
        if let Some(changes) = changes {
            payload["changes"] = changes;
        }
        delivery(&self.ingress, signed("pull_request", payload))
            .await
            .unwrap();
        self.idle().await;
    }

    async fn later(&self, seconds: i64) {
        self.clock.advance(chrono::Duration::seconds(seconds));
        self.idle().await;
    }

    async fn restart(&mut self) {
        self.work.abort();
        self.ingress = start(&self.bus, &self.state);
        risk::load(&self.ingress).await.unwrap();
        self.ingress.reconcile().await.unwrap();
        self.work = working(&self.ingress);
        self.idle().await;
    }

    fn events(&self) -> Vec<Message> {
        snapshots(&self.bus)
    }

    fn reads(&self) -> Vec<Message> {
        let mut events = self.events();
        events.retain(|m| m.body["kind"] == "pull-request-read");
        events
    }

    fn trouble(&self) -> String {
        self.ingress.pulls.check().detail
    }
}

fn kinds(events: &[Message]) -> Vec<&str> {
    let kinds = events.iter().map(|m| m.body["kind"].as_str().unwrap());
    kinds
        .map(|k| k.strip_prefix("pull-request-").unwrap())
        .collect()
}

fn drafts(reads: &[Message]) -> Vec<bool> {
    let drafts = reads.iter().map(|m| m.body["draft"].as_bool().unwrap());
    drafts.collect()
}

fn heads(reads: &[Message]) -> Vec<&str> {
    let heads = reads.iter().map(|m| m.env.about.as_ref().unwrap());
    heads.map(|a| a.head.as_deref().unwrap()).collect()
}

fn issue_of(m: &Message) -> Option<u64> {
    m.env.about.as_ref().unwrap().issue
}

#[tokio::test(start_paused = true)]
async fn an_early_webhook_gives_an_unbound_read_and_ready_one_of_the_task() {
    let rig = Rig::new();
    // The answer to the POST is lost, so the webhook comes before the binding.
    rig.forge(|f| f.lose_reply = true);
    let msg = ready_note(&rig.ingress);
    assert!(matches!(apply(&rig.ingress, &msg).await, Handled::Stuck(_)));
    rig.hook("opened").await;
    record::anchors::once(&rig.ingress).await;
    // Another pull request at the same commit has a read of its own.
    rig.forge(|f| {
        let mut other = pull(41, "another");
        other["draft"] = json!(true);
        f.pulls.push(other);
    });
    let payload = json!({"repository":{"full_name":REPO},"action":"opened",
        "pull_request":{"number":41}});
    delivery(&rig.ingress, signed("pull_request", payload))
        .await
        .unwrap();
    rig.idle().await;
    assert_eq!(apply(&rig.ingress, &msg).await, Handled::Done);
    rig.idle().await;

    let events = rig.events();
    assert_eq!(
        kinds(&events),
        ["opened", "read", "opened", "read", "opened", "read"]
    );
    let about = |i: usize| {
        let about = events[i].env.about.clone().unwrap();
        (about.pr.unwrap(), about.issue, about.head.unwrap())
    };
    let head = || HEAD.to_owned();
    assert_eq!(about(1), (40, None, head()));
    assert_eq!(about(3), (41, None, head()));
    // The pair of the binding: the whole comparison, and that it is no draft.
    assert_eq!(about(4), (40, Some(12), head()));
    assert_eq!(events[4].body["whole"], true);
    assert_eq!(about(5), (40, Some(12), head()));
    assert_eq!(
        events[5].body,
        json!({"kind":"pull-request-read","draft":false,"bot":"none","unresolved":0,
            "checks":"none"})
    );
    assert_eq!(drafts(&rig.reads()), [false, true, false]);
    let dir = contracts();
    for m in &events {
        let errors = contract::check(&[dir.path().to_owned()], "evt.forge.pr.v1", &m.to_json());
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_is_read_again_in_both_directions_and_a_replay_is_not() {
    let mut rig = Rig::bound().await;
    for (n, draft) in [true, false, true].into_iter().enumerate() {
        rig.pull(|p| {
            p["draft"] = json!(draft);
            p["title"] = json!(if draft { "WIP: Task" } else { "Task" });
            p["body"] = json!("");
            p["updated_at"] = json!(format!("2026-12-18T17:00:0{}Z", n + 1));
        });
        rig.hook("edited").await;
        let before = rig.events().len();
        rig.hook("edited").await;
        assert_eq!(rig.events().len(), before);
        // The scan states the new revision as an opening once, with a read after it.
        rig.restart().await;
        assert_eq!(kinds(&rig.events()[before..]), ["opened", "read"]);
        rig.restart().await;
        assert_eq!(rig.events().len(), before + 2);
    }
    let reads = rig.reads();
    let mut drafts = drafts(&reads);
    drafts.dedup();
    assert_eq!(drafts, [false, true, false, true]);
    assert!(reads.iter().all(|m| issue_of(m) == Some(12)));
    assert_eq!(heads(&reads), [HEAD; 7]);
}

#[tokio::test(start_paused = true)]
async fn every_new_or_returning_head_has_a_read_after_its_push() {
    for by_ready in [true, false] {
        let mut rig = Rig::bound().await;
        for (id, head) in [(82, NEXT), (83, HEAD)] {
            rig.push(id, head);
            if by_ready {
                rig.ready().await;
            } else {
                rig.hook("synchronized").await;
            }
        }
        rig.restart().await;
        let events = rig.events();
        assert_eq!(
            kinds(&events),
            [
                "opened",
                "read",
                "synchronized",
                "read",
                "synchronized",
                "read"
            ],
            "{by_ready}"
        );
        let reads = rig.reads();
        assert_eq!(heads(&reads), [HEAD, NEXT, HEAD]);
        // The same facts at the same head, and yet no replay.
        assert_eq!(reads[0].body, reads[2].body);
        assert_ne!(reads[0].env.id, reads[2].env.id);
        assert!(reads.iter().all(|m| issue_of(m) == Some(12)));
    }
}

#[tokio::test(start_paused = true)]
async fn an_edit_that_changes_no_field_of_the_read_is_followed_by_one() {
    let rig = Rig::bound().await;
    rig.pull(|p| {
        p["title"] = json!("Task");
        p["body"] = json!("");
        p["base"]["ref"] = json!("next");
        p["updated_at"] = json!(LATER);
    });
    rig.hook("edited").await;
    let events = rig.events();
    assert_eq!(kinds(&events), ["opened", "read", "edited", "read"]);
    assert_eq!(events[1].body, events[3].body);
}

// The shapes are those of Forgejo 15.0.12: one hook for each changed field, and
// for the base a `from` that is the new one.
#[tokio::test(start_paused = true)]
async fn an_edit_states_whether_it_can_have_moved_the_base() {
    let from = |field: &str| json!({field: {"from": "next"}});
    for (changes, base, stated) in [
        (Some(from("body")), "main", json!(false)),
        (Some(from("title")), "main", json!(false)),
        (Some(from("ref")), "next", json!(true)),
        // It left and came back.
        (Some(from("ref")), "main", json!(true)),
        // The base's own hook is yet to come.
        (Some(from("body")), "next", json!(true)),
        // A field that is not known here, and a forge that names none.
        (Some(from("other")), "main", Value::Null),
        (Some(json!({})), "main", Value::Null),
        (None, "main", Value::Null),
    ] {
        let rig = Rig::bound().await;
        rig.pull(|p| {
            p["title"] = json!("Task");
            p["body"] = json!("Refs #12");
            p["base"]["ref"] = json!(base);
            p["updated_at"] = json!(LATER);
        });
        match &changes {
            Some(changes) => rig.edited(changes.clone()).await,
            None => rig.hook("edited").await,
        }
        let events = rig.events();
        assert_eq!(kinds(&events), ["opened", "read", "edited", "read"]);
        let body = &events[2].body;
        assert_eq!(body["base_changed"], stated, "{changes:?} on {base}");
        assert_eq!(body.get("base_changed").is_some(), !stated.is_null());
        let errors = contract::check(
            &[contracts().path().to_owned()],
            "evt.forge.pr.v1",
            &events[2].to_json(),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// A hook of the text reads the live pull request, which can show the state
/// that a change of the base in the same second left. That one is still stated.
#[tokio::test(start_paused = true)]
async fn a_base_changed_in_the_second_of_a_text_edit_is_stated_too() {
    let rig = Rig::bound().await;
    rig.pull(|p| {
        p["title"] = json!("Task");
        p["body"] = json!("Refs #12");
        p["updated_at"] = json!(LATER);
    });
    for field in ["body", "ref"] {
        rig.edited(json!({field: {"from": "x"}})).await;
    }
    let mut edits = rig.events();
    edits.retain(|m| m.body["kind"] == "pull-request-edited");
    let stated: Vec<_> = edits.iter().map(|m| &m.body["base_changed"]).collect();
    assert_eq!(stated, [&json!(false), &json!(true)]);
    assert_eq!(edits[0].body["revision"], edits[1].body["revision"]);
}

/// The comparison of the binding is against main, and the opening that a start
/// states replaces none (hgl-ai#3744).
#[tokio::test(start_paused = true)]
async fn a_base_changed_while_the_adaptor_was_down_is_stated_once_at_the_start() {
    for (base, heard, expected) in [
        ("next", false, vec!["opened", "edited", "read"]),
        // Its webhook came before the stop.
        ("next", true, vec!["opened", "read"]),
        ("main", false, vec!["opened", "read"]),
    ] {
        let mut rig = Rig::bound().await;
        rig.pull(|p| {
            p["title"] = json!("Task");
            p["body"] = json!("Refs #12");
            p["base"]["ref"] = json!(base);
            p["updated_at"] = json!(LATER);
        });
        if heard {
            rig.edited(json!({"ref": {"from": base}})).await;
        }
        let before = rig.events().len();
        rig.restart().await;
        let events = rig.events().split_off(before);
        assert_eq!(kinds(&events), expected, "{base} {heard}");
        assert!(events[0].body.get("files").is_none());
        if let Some(edit) = events
            .iter()
            .find(|m| m.body["kind"] == "pull-request-edited")
        {
            assert_eq!(edit.body["base_changed"], true);
            let about = edit.env.about.as_ref().unwrap();
            assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));
            let dir = contracts();
            let errors =
                contract::check(&[dir.path().to_owned()], "evt.forge.pr.v1", &edit.to_json());
            assert!(errors.is_empty(), "{errors:?}");
        }
        // The next start finds nothing new.
        rig.restart().await;
        assert_eq!(rig.events().len(), before + expected.len());
    }
}

#[tokio::test(start_paused = true)]
async fn what_moved_or_closed_during_the_read_is_not_published() {
    fn edit(f: &mut Forge, change: impl FnOnce(&mut Value)) {
        change(&mut f.pulls[1]);
    }
    type Change = fn(&mut Forge);
    let cases: [(&str, Change, Option<bool>); 5] = [
        (
            "draft",
            |f| edit(f, |p| p["draft"] = json!(true)),
            Some(true),
        ),
        (
            "base",
            |f| edit(f, |p| p["base"]["sha"] = json!(NEXT)),
            Some(false),
        ),
        (
            "target",
            |f| edit(f, |p| p["base"]["ref"] = json!("next")),
            Some(false),
        ),
        (
            "revision",
            |f| edit(f, |p| p["updated_at"] = json!(LATER)),
            Some(false),
        ),
        (
            "closed",
            |f| edit(f, |p| p["state"] = json!("closed")),
            None,
        ),
    ];
    for (what, change, draft) in cases {
        let rig = Rig::bound().await;
        let before = rig.reads().len();
        rig.forge(|f| {
            // The first of the two attempts sees one check less.
            f.statuses = vec!["success"];
            f.change = Some(("commits/", 1, change));
        });
        rig.later(300).await;
        let reads = rig.reads().split_off(before);
        assert_eq!(drafts(&reads), Vec::from_iter(draft), "{what}");
        assert!(rig.forge(|f| f.change.is_none()));
    }
    // A push that has no event yet: the read waits for it.
    let rig = Rig::bound().await;
    rig.push(82, NEXT);
    rig.later(300).await;
    assert_eq!(heads(&rig.reads()), [HEAD]);
    assert!(rig.trouble().contains("demo#40: its head is not published"));
    rig.hook("synchronized").await;
    assert_eq!(heads(&rig.reads()), [HEAD, NEXT]);
    assert_eq!(rig.trouble(), "retry_s 30, every_s 300");
}

#[tokio::test(start_paused = true)]
async fn missing_evidence_is_reported_and_never_read_as_no_draft() {
    type Change = fn(&mut Forge);
    fn field(f: &mut Forge, name: &str, value: Value) {
        f.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()[name] = value;
    }
    let cases: [(Change, Change, &str); 5] = [
        (
            |f| field(f, "draft", Value::Null),
            |f| field(f, "draft", json!(false)),
            "whether it is a draft",
        ),
        (
            |f| field(f, "merged", Value::Null),
            |f| field(f, "merged", json!(false)),
            "pull request could not",
        ),
        (
            |f| f.pull_unavailable = true,
            |f| f.pull_unavailable = false,
            "pull request could not",
        ),
        (
            |f| f.comments = json!([{"id":1,"body":"text"}]),
            |f| f.comments = json!([]),
            "comments could not",
        ),
        (
            |f| f.statuses = vec!["success", "left out"],
            |f| f.statuses = vec!["success"],
            "checks could not",
        ),
    ];
    for (spoil, repair, why) in cases {
        let rig = Rig::bound().await;
        rig.forge(|f| {
            f.statuses = vec!["pending"];
            spoil(f);
        });
        rig.later(300).await;
        // The whole comparison is there, and no current read beside it.
        assert_eq!(rig.reads().len(), 1, "{why}");
        assert!(rig.trouble().contains(why), "{}", rig.trouble());
        rig.forge(repair);
        rig.later(30).await;
        assert_eq!(drafts(&rig.reads()), [false, false], "{why}");
        assert_eq!(rig.trouble(), "retry_s 30, every_s 300");
    }
}

#[tokio::test(start_paused = true)]
async fn what_no_webhook_tells_is_found_after_a_while() {
    let rig = Rig::bound().await;
    rig.later(300).await;
    assert_eq!(rig.reads().len(), 1);
    rig.forge(|f| f.statuses = vec!["success", "pending"]);
    rig.later(299).await;
    assert_eq!(rig.reads().len(), 1);
    rig.later(1).await;
    rig.forge(|f| {
        f.statuses = vec!["success", "success"];
        f.comments = json!([{"id":1,"user":{"login":"advisory[bot]"},"created_at":DATE,
            "body":REVIEWED}]);
    });
    rig.later(300).await;
    let bodies = rig.reads().into_iter().map(|m| m.body).skip(1);
    let of = |bot: &str, checks: &str, passed: u64| {
        json!({"kind":"pull-request-read","draft":false,"bot":bot,"unresolved":0,
            "checks":checks,"counts":{"passed":passed,"total":2}})
    };
    assert_eq!(
        bodies.collect::<Vec<_>>(),
        [of("none", "pending", 1), of("clean", "pass", 2)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_between_the_pair_publishes_each_once() {
    // The read's event, its receipt, its cursor and the end of its batch.
    let read = crate::fact::digest(&("demo", None::<u64>, 40, "read"));
    for (key, after) in [
        ("evt.forge.pr".to_owned(), 2),
        ("evt.forge.pr".to_owned(), 3),
        (format!("doc.forge.last.{read}"), 0),
        (record::key("demo", 40), 4),
        (record::key("demo", 40), 5),
    ] {
        let mut rig = Rig::new();
        rig.bus.cut(&key, after);
        let msg = ready_note(&rig.ingress);
        apply(&rig.ingress, &msg).await;
        rig.idle().await;
        rig.restart().await;
        assert_eq!(apply(&rig.ingress, &msg).await, Handled::Done, "{key}");
        rig.idle().await;
        rig.restart().await;
        assert_eq!(kinds(&rig.events()), ["opened", "read"], "{key} {after}");
        assert_eq!(rig.bus.sent_calls().len(), rig.bus.stored().len());
    }
}

#[tokio::test(start_paused = true)]
async fn an_explicit_read_publishes_once_for_each_request() {
    let mut rig = Rig::bound().await;
    for (n, id) in ["first", "second"].into_iter().enumerate() {
        for _ in 0..2 {
            for _ in 0..2 {
                let hub = rig.ingress.hub.clone();
                let repo = rig.ingress.repos.values().next().unwrap();
                rig.ingress
                    .read(hub.as_ref(), repo, 40, Some(id))
                    .await
                    .unwrap();
                rig.idle().await;
                // The snapshot is published for the request, and then the read.
                let events = rig.events();
                let expected = ["opened", "read"].repeat(n + 2);
                assert_eq!(kinds(&events), expected);
            }
            rig.restart().await;
        }
    }
    let mut reads = rig.reads();
    reads.dedup_by(|a, b| a.env.id == b.env.id);
    assert_eq!(reads.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn explicit_reads_that_come_before_the_worker_takes_one_have_a_read_each() {
    for fails in [false, true] {
        let mut rig = Rig::bound().await;
        rig.work.abort();
        let hub = rig.ingress.hub.clone();
        // The last one repeats a request that still waits.
        for id in ["first", "second", "first"] {
            let repo = rig.ingress.repos.values().next().unwrap();
            let read = rig.ingress.read(hub.as_ref(), repo, 40, Some(id));
            read.await.unwrap();
        }
        let before = ["opened", "read", "opened", "opened"];
        assert_eq!(kinds(&rig.events()), before);
        if fails {
            rig.pull(|p| p["draft"] = Value::Null);
        }
        rig.work = working(&rig.ingress);
        rig.idle().await;
        if fails {
            // A read that found no answer loses none of them.
            assert_eq!(kinds(&rig.events()), before);
            rig.pull(|p| p["draft"] = json!(false));
            rig.later(30).await;
        }
        let events = rig.events();
        assert_eq!(kinds(&events[..4]), before, "{fails}");
        assert_eq!(kinds(&events[4..]), ["read", "read"], "{fails}");
        assert_ne!(events[4].env.id, events[5].env.id);
        // Both are answered: the next read is one of the period.
        rig.later(300).await;
        assert_eq!(rig.events().len(), 6, "{fails}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_binding_that_is_not_saved_gives_no_task() {
    let rig = Rig::new();
    rig.forge(|f| f.lose_reply = true);
    let msg = ready_note(&rig.ingress);
    assert!(matches!(apply(&rig.ingress, &msg).await, Handled::Stuck(_)));
    let hub = rig.ingress.hub.clone();
    // The risk document holds it from before it is saved.
    drop(
        rig.ingress
            .docs
            .risk
            .bind(hub.as_ref(), "demo", 40, 12)
            .await,
    );
    rig.hook("opened").await;
    assert_eq!(issue_of(&rig.reads()[0]), None);
}

#[test]
fn the_figures_are_read_again_and_a_bad_value_keeps_the_last_good_ones() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let write = |read: &str| {
        let text = format!(
            "[forge]\nurl='http://127.0.0.1:1/x'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
             api_base='https://forge.example'\nowner='o'\nrepositories=[]\nmain_branch='main'\n\
             review_bot=''\n[forge.hub]\nurl='nats://h'\ncredential='c'\n{read}"
        );
        std::fs::write(&file, text).unwrap();
    };
    write("");
    let pulls = pulls::Pulls::new(ReadFigures::default(), Some(file.clone()));
    let shows = || (pulls.check().level, pulls.check().detail);
    use hgl_ai_kit::Level;
    let good = |s: &str| (Level::Ok, s.to_owned());
    assert_eq!(shows(), good("retry_s 30, every_s 300"));
    write("[forge.read]\nevery_s = 60");
    assert_eq!(shows(), good("retry_s 30, every_s 60"));
    for bad in ["every_s = 0", "retry_s = 0", "every_s = 'x'", "other = 1"] {
        write(&format!("[forge.read]\n{bad}"));
        let (level, detail) = shows();
        assert_eq!(level, Level::Warn, "{bad}");
        assert!(
            detail.starts_with("retry_s 30, every_s 60, as last read: "),
            "{detail}"
        );
    }
}
