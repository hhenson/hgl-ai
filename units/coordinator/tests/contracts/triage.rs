//! Triage passes (#4553): each day by the scheduler's tick, which these tests
//! play, and after enough new issues.
use super::*;
use hgl_ai_kit::{Level, clock::utc_stamp};

const DOC: &str = "doc.coordinator.triage.demo";
const COUNTING: &str = "doc.coordinator.counting";
const SETTLED: &str = "doc.coordinator.settled";
const EARLY: &str = "doc.coordinator.early.";
const INBOX: &str = "note.control.triage";

fn given(path: &str, id: &str) -> Message {
    let input = example(&format!("{path}.json"));
    let bytes = serde_json::to_vec(&input).unwrap();
    let mut m = Message::decode(&bytes, Place::new("EVT", 0)).unwrap();
    m.env.id = id.into();
    m
}

/// The hub goes away just before a note.
struct Away;
#[async_trait::async_trait]
impl Notes for Away {
    async fn send(&self, _: &dyn Hub, _: &hgl_ai_kit::Seat, _: Draft) -> anyhow::Result<u64> {
        anyhow::bail!("the hub is away")
    }
}

/// Handle the event with this write cut.
async fn cut(r: &Rig, point: &str, m: &Message) {
    let mut d = dispatch();
    if point == INBOX {
        d.notes = Arc::new(Away);
    } else {
        r.p.hub.cut(point, 0);
    }
    let cut = d.handle(&r.ctx, m).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{point} {cut:?}");
}

struct Rig {
    p: Player,
    unit: UnitToml,
    ctx: Ctx,
}

impl Rig {
    /// Three new issues of `demo` start a pass.
    async fn new() -> Self {
        Self::with(json!({"repos":["demo"],"new_issues":3})).await
    }

    async fn with(triage: Value) -> Self {
        let (p, unit, ctx, _) = setup().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["triage"] = triage;
            let seats = r["seat"].as_array_mut().unwrap();
            let mut seat = seats[0].clone();
            seat["name"] = json!("triage");
            seat["role"] = json!("triage");
            seats.push(seat);
        })
        .await;
        Self { p, unit, ctx }
    }

    async fn rules(&self, edit: impl FnOnce(&mut Value)) {
        revise(&self.p, "rules", "doc.rules.rules", edit).await;
    }

    /// Give a new event to a coordinator that has just started. Each comes a
    /// minute after the one before.
    async fn play(&self, m: &mut Message) {
        self.p.clock.advance(chrono::Duration::minutes(1));
        m.env.time = self.ctx.hub.clock().now();
        inject(&self.p, m);
        self.again(m).await;
    }

    async fn again(&self, m: &Message) {
        let done = dispatch().handle(&self.ctx, m).await;
        assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.env.id);
    }

    async fn open(&self, number: u64) -> Message {
        let mut m = self.issue("demo", number, "issue-opened");
        self.play(&mut m).await;
        m
    }

    /// Say that the rules are now as they stand.
    async fn rules_changed(&self) {
        self.play(&mut self.rules_event().await).await;
    }

    async fn rules_event(&self) -> Message {
        let doc = self.ctx.hub.doc_get("doc.rules.rules").await.unwrap();
        let revision = doc.unwrap().revision.0;
        let id = format!("rules-rev-{revision}");
        let mut m = given("rules/evt.rules.changed.v1.examples/ok/set", &id);
        m.body["revision"] = json!(revision);
        m
    }

    async fn close(&self, number: u64) {
        self.play(&mut self.issue("demo", number, "issue-closed"))
            .await;
    }

    fn issue(&self, repo: &str, number: u64, kind: &str) -> Message {
        let id = format!("{kind}-{repo}-{number}-{}", self.p.hub.stored().len());
        let mut m = given("forge/evt.forge.issue.v1.examples/ok/opened", &id);
        m.env.about.as_mut().unwrap().repo = Some(repo.into());
        m.body = json!({"kind":kind,"number":number});
        let now = self.ctx.hub.clock().now().format("%FT%TZ").to_string();
        let at = if kind == "issue-closed" {
            "closed_at"
        } else {
            "at"
        };
        m.body[at] = json!(now);
        m
    }

    fn tick(&self, id: &str) -> Message {
        let mut m = given("scheduler/evt.scheduler.tick.v1.examples/ok/slot", id);
        let now = self.ctx.hub.clock().now();
        m.body["schedule"] = json!("triage");
        m.body["due"] = json!(utc_stamp(now));
        m.body["not_after"] = json!(utc_stamp(now + chrono::Duration::hours(1)));
        m
    }

    /// The end of the turn that had this note.
    async fn end(&self, note: &Message, outcome: &str) -> Message {
        let id = format!("end-{}", note.env.id);
        let mut m = given("bridge/evt.bridge.turn.v2.examples/ok/ended", &id);
        m.env.about = None;
        m.body = example("bridge/doc.bridge.seat.v2.examples/ok/control-distil-end.json")["turns"]
            [0]["body"]
            .clone();
        m.body["seat"]["name"] = json!("triage");
        m.body["role"] = json!("triage");
        m.body["notes"] = json!([{"id":note.env.id,"kind":"triage"}]);
        m.body["outcome"] = json!(outcome);
        if outcome == "failed" {
            m.body["phase"] = json!("failed");
            m.body["ending"] = json!({"kind":"crashed","exit":1});
        }
        self.play(&mut m).await;
        m
    }

    fn notes(&self) -> Vec<Message> {
        let sent = self.p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        sent.filter(|m| m.env.kind == "note.triage").collect()
    }

    async fn doc(&self) -> Value {
        let doc = self.ctx.hub.doc_get(DOC).await.unwrap();
        doc.map_or(Value::Null, |d| d.value)
    }

    async fn shown(&self) -> (Level, String) {
        let mut checks = dispatch().checks(&self.ctx).await;
        checks.retain(|c| c.name == "triage");
        let check = checks.pop().unwrap();
        (check.level, check.detail)
    }

    fn published(&mut self) {
        let found = self.p.check_published(&self.unit);
        assert_eq!(found, Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_tick_starts_one_pass_for_each_repository() {
    let mut r = Rig::with(json!({"repos":["demo","other"]})).await;
    let mut tick = r.tick("tick-1");
    r.play(&mut tick).await;
    let notes = r.notes();
    assert_eq!(notes.len(), 2);
    assert_ne!(notes[0].env.id, notes[1].env.id);
    for (note, repo) in notes.iter().zip(["demo", "other"]) {
        let about = note.env.about.as_ref().unwrap();
        assert_eq!((about.repo.as_deref(), about.issue), (Some(repo), None));
        assert_eq!(note.env.to.as_deref(), Some("triage"));
        assert_eq!(note.body, json!({"cause":"daily","opened":0}));
    }
    let doc = r.doc().await;
    assert_eq!(doc["pass"]["place"], tick.place.seq);
    // A pass is no task.
    let rows = r.ctx.hub.doc_keys("doc.coordinator.task.").await.unwrap();
    assert!(rows.is_empty());
    let pool = r.ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    assert!(pool.is_none());

    // The same tick again, during the pass and after it, starts nothing.
    r.again(&tick).await;
    r.end(&notes[0], "clean").await;
    r.again(&tick).await;
    assert_eq!(r.notes().len(), 2);
    assert_eq!(r.doc().await["pass"]["ended"]["how"], "done");

    // The next day only the one that has ended gets another.
    let since = r.doc().await["pass"]["at"].clone();
    r.play(&mut r.tick("tick-2")).await;
    let notes = r.notes();
    assert_eq!(notes.len(), 3);
    assert_eq!(
        notes[2].body,
        json!({"cause":"daily","since":since,"opened":0})
    );
    r.published();
}

#[tokio::test]
async fn a_late_tick_and_one_of_another_schedule_start_nothing() {
    let r = Rig::with(json!({"repos":["demo"],"schedule":"morning"})).await;
    r.play(&mut r.tick("tick-other")).await;
    let mut late = r.tick("tick-late");
    late.body["schedule"] = json!("morning");
    r.p.clock.advance(chrono::Duration::hours(2));
    r.play(&mut late).await;
    assert!(r.notes().is_empty());
    let mut tick = r.tick("tick-good");
    tick.body["schedule"] = json!("morning");
    r.play(&mut tick).await;
    assert_eq!(r.notes().len(), 1);
}

#[tokio::test]
async fn enough_new_issues_start_a_pass_without_the_closed_and_the_reopened() {
    let mut r = Rig::new().await;
    r.open(1).await;
    r.open(2).await;
    // One is closed, and is no new issue when it is opened again.
    r.close(2).await;
    r.open(2).await;
    // Neither is one that was closed before anything was counted.
    r.close(3).await;
    r.open(3).await;
    // Another repository has no part in it.
    r.play(&mut r.issue("other", 9, "issue-opened")).await;
    let second = r.open(4).await;
    r.again(&second).await;
    assert!(r.notes().is_empty());
    assert_eq!(r.doc().await["opened"], json!([1, 4]));
    let third = r.open(5).await;
    let notes = r.notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, json!({"cause":"new-issues","opened":3}));
    let doc = r.doc().await;
    assert_eq!(doc["opened"], json!([]));
    assert_eq!(doc["pass"]["place"], third.place.seq);
    // None of them counts again.
    r.again(&second).await;
    r.again(&third).await;
    assert_eq!(r.doc().await, doc);
    assert_eq!(r.notes().len(), 1);
    r.published();
}

#[tokio::test]
async fn old_issues_that_are_first_heard_of_now_are_not_new() {
    // Before the first pass, during it, after it and after the second.
    for (passes, ended) in [(0, true), (1, false), (1, true), (2, true)] {
        let r = Rig::new().await;
        for n in 0..passes {
            r.play(&mut r.tick(&format!("tick-{n}"))).await;
            if ended || n + 1 < passes {
                r.end(&r.notes()[n], "clean").await;
            }
        }
        // As many as start a pass, read late or opened again.
        for number in 1..=3 {
            let mut old = r.issue("demo", number, "issue-opened");
            old.body["at"] = json!("2026-01-02T03:04:05Z");
            r.play(&mut old).await;
        }
        assert_eq!(r.notes().len(), passes);
        r.open(4).await;
        assert_eq!(r.doc().await["opened"], json!([4]), "{passes} {ended}");
        if !ended {
            r.end(&r.notes()[0], "clean").await;
        }
        assert_eq!(r.notes().len(), passes);
    }
}

#[tokio::test]
async fn an_issue_from_before_the_last_pass_that_is_heard_of_late_is_not_new() {
    let r = Rig::new().await;
    let mut late = r.issue("demo", 1, "issue-opened");
    r.play(&mut r.tick("tick-1")).await;
    r.play(&mut late).await;
    r.open(2).await;
    assert_eq!(r.doc().await["opened"], json!([2]));
}

#[tokio::test]
async fn other_rules_do_not_move_when_the_count_began() {
    // It began with the first issue, or with the rules alone.
    for counted in [true, false] {
        let mut r = Rig::new().await;
        if counted {
            r.open(1).await;
        } else {
            r.rules_changed().await;
        }
        let first = if counted { 2 } else { 1 };
        r.p.clock.advance(chrono::Duration::minutes(1));
        let late = (first..=3).map(|n| r.issue("demo", n, "issue-opened"));
        let late: Vec<_> = late.collect();
        // The forge gives them only after rules that have nothing to do with it.
        r.p.clock.advance(chrono::Duration::minutes(1));
        r.rules(|rules| rules["tasks_in_hand"] = json!(2)).await;
        if !counted {
            r.rules_changed().await;
        }
        let began = r.ctx.hub.doc_get(COUNTING).await.unwrap().unwrap();
        for mut m in late {
            r.play(&mut m).await;
        }
        let notes = r.notes();
        assert_eq!(notes.len(), 1, "{counted}");
        assert_eq!(notes[0].body, json!({"cause":"new-issues","opened":3}));
        let now = r.ctx.hub.doc_get(COUNTING).await.unwrap().unwrap();
        assert_eq!(now, began);
        r.published();
    }
}

#[tokio::test]
async fn a_backlog_begins_each_count_at_the_rules_that_first_named_it() {
    // What is read before those rules is of another repository, or an old one of
    // this.
    for early in ["other", "demo"] {
        let mut r = Rig::with(json!({"repos":["other"],"new_issues":3})).await;
        let minute = chrono::Duration::minutes(1);
        let mut backlog = vec![r.issue(early, 9, "issue-opened")];
        r.p.clock.advance(minute);
        r.rules(|rules| rules["triage"]["repos"] = json!(["demo", "other"]))
            .await;
        let named = utc_stamp(r.ctx.hub.clock().now());
        backlog.push(r.rules_event().await);
        r.p.clock.advance(minute);
        backlog.extend((1..=3).map(|n| r.issue("demo", n, "issue-opened")));
        r.p.clock.advance(minute);
        r.rules(|rules| rules["tasks_in_hand"] = json!(2)).await;
        backlog.push(r.rules_event().await);
        // The coordinator reads all of it under the last rules.
        for m in &mut backlog {
            r.play(m).await;
        }
        let notes = r.notes();
        assert_eq!(notes.len(), 1, "{early}");
        let about = notes[0].env.about.as_ref().unwrap();
        assert_eq!(about.repo.as_deref(), Some("demo"));
        assert_eq!(notes[0].body, json!({"cause":"new-issues","opened":3}));
        let began = r.ctx.hub.doc_get(COUNTING).await.unwrap().unwrap();
        assert_eq!(began.value["demo"], json!(named));
        r.published();
    }
}

#[tokio::test]
async fn what_comes_during_a_pass_counts_for_the_next() {
    for (outcome, how) in [("clean", "done"), ("failed", "failed")] {
        let mut r = Rig::new().await;
        r.play(&mut r.tick("tick-1")).await;
        let first = r.notes().remove(0);
        for number in 1..=4 {
            r.open(number).await;
        }
        r.play(&mut r.tick("tick-2")).await;
        assert_eq!(r.notes().len(), 1);
        let doc = r.doc().await;
        assert_eq!(doc["opened"], json!([1, 2, 3, 4]));
        // The count was reached meanwhile, so the end starts the next.
        let end = r.end(&first, outcome).await;
        r.again(&end).await;
        let notes = r.notes();
        assert_eq!(notes.len(), 2);
        assert_eq!(
            notes[1].body,
            json!({"cause":"new-issues","since":doc["pass"]["at"],"opened":4})
        );
        // A failed one is not tried again by itself.
        r.end(&notes[1], outcome).await;
        assert_eq!(r.notes().len(), 2);
        assert_eq!(r.doc().await["pass"]["ended"]["how"], how);
        r.play(&mut r.tick("tick-3")).await;
        assert_eq!(r.notes().len(), 3);
        r.published();
    }
}

#[tokio::test]
async fn a_dropped_note_ends_the_pass_and_a_moved_one_does_not() {
    let r = Rig::new().await;
    r.play(&mut r.tick("tick-1")).await;
    let note = r.notes().remove(0);
    let seat = json!({"kind":"control","name":"triage"});
    let mut moved = given("bridge/evt.bridge.note.v1.examples/ok/ended-move", "moved");
    moved.env.about = None;
    moved.body = json!({"note":note.env.id,"kind":"note.triage","sender":"coordinator",
        "seat":seat,"state":"ended","end":"move",
        "moved_to":{"kind":"control","name":"controller"}});
    r.play(&mut moved).await;
    assert!(r.doc().await["pass"].get("ended").is_none());
    let mut dropped = moved.clone();
    dropped.env.id = "dropped".into();
    dropped.body = json!({"note":note.env.id,"seat":seat,"state":"ended","end":"drop",
        "reason":"it stands still"});
    r.play(&mut dropped).await;
    assert_eq!(r.doc().await["pass"]["ended"]["how"], "dropped");
    r.play(&mut r.tick("tick-2")).await;
    assert_eq!(r.notes().len(), 2);
}

#[tokio::test]
async fn a_restart_at_each_write_sends_the_note_once() {
    for (point, by_count) in [
        (DOC, false),
        (INBOX, false),
        (COUNTING, true),
        (DOC, true),
        (INBOX, true),
    ] {
        let mut r = Rig::with(json!({"repos":["demo"],"new_issues":1})).await;
        let mut m = if by_count {
            r.issue("demo", 1, "issue-opened")
        } else {
            r.tick("tick-1")
        };
        inject(&r.p, &mut m);
        cut(&r, point, &m).await;
        assert!(r.notes().is_empty());
        // The pass that was saved goes out whatever the rules say by now.
        if point == INBOX {
            r.rules(|rules| rules["triage"]["repos"] = json!([])).await;
        }
        r.again(&m).await;
        r.again(&m).await;
        let sent = r.p.hub.sent_calls();
        let sent: Vec<_> = sent.iter().filter(|(to, _)| to == INBOX).collect();
        assert_eq!(r.notes().len(), 1, "{point}");
        // Counted before the hub drops a repeated ID.
        assert_eq!(sent.len(), 1, "{point}");
        assert_eq!(r.doc().await["pass"]["note"], r.notes()[0].env.id);
        r.published();
    }
}

#[tokio::test]
async fn a_restart_at_the_end_of_a_pass_loses_neither_the_end_nor_the_next() {
    for point in [DOC, INBOX] {
        let r = Rig::with(json!({"repos":["demo"],"new_issues":1})).await;
        r.play(&mut r.tick("tick-1")).await;
        r.open(1).await;
        let first = r.notes().remove(0);
        let mut end = given("bridge/evt.bridge.note.v1.examples/ok/ended-move", "drop");
        end.env.about = None;
        end.body = json!({"note":first.env.id,"seat":{"kind":"control","name":"triage"},
            "state":"ended","end":"drop","reason":"it stands still"});
        inject(&r.p, &mut end);
        cut(&r, point, &end).await;
        r.again(&end).await;
        r.again(&end).await;
        let notes = r.notes();
        assert_eq!(notes.len(), 2, "{point}");
        assert_eq!(notes[1].body["cause"], "new-issues");
        assert!(r.doc().await["pass"].get("ended").is_none());
    }
}

#[tokio::test]
async fn without_the_section_or_a_repository_nothing_is_sent_or_kept() {
    for triage in [None, Some(json!({})), Some(json!({"repos":[]}))] {
        let r = Rig::new().await;
        r.rules(|rules| match triage {
            Some(triage) => rules["triage"] = triage,
            None => {
                rules.as_object_mut().unwrap().remove("triage");
            }
        })
        .await;
        for number in 1..=11 {
            r.open(number).await;
        }
        r.play(&mut r.tick("tick-1")).await;
        assert!(r.notes().is_empty());
        assert!(r.doc().await.is_null());
        let (level, detail) = r.shown().await;
        assert_eq!(level, Level::Ok);
        assert!(detail.starts_with("off"), "{detail}");
    }
}

#[tokio::test]
async fn no_seat_or_two_send_nothing_and_the_health_check_says_why() {
    for (seats, why) in [(0, "no control seat"), (2, "2 control seats")] {
        let r = Rig::new().await;
        r.rules(|rules| {
            let all = rules["seat"].as_array_mut().unwrap();
            let mut own = all.pop().unwrap();
            for i in 0..seats {
                own["name"] = json!(format!("triage-{i}"));
                all.push(own.clone());
            }
        })
        .await;
        r.play(&mut r.tick("tick-1")).await;
        for number in 1..=3 {
            r.open(number).await;
        }
        assert!(r.notes().is_empty());
        let (level, detail) = r.shown().await;
        assert_eq!(level, Level::Warn);
        assert!(detail.contains(why), "{detail}");
        // What was counted is kept until there is one.
        r.rules(|rules| {
            let all = rules["seat"].as_array_mut().unwrap();
            all.retain(|s| s["role"] != "triage");
            let mut own = all[0].clone();
            own["name"] = json!("triage");
            own["role"] = json!("triage");
            all.push(own);
        })
        .await;
        r.open(4).await;
        assert_eq!(r.notes()[0].body["opened"], 4);
        let (level, detail) = r.shown().await;
        assert_eq!(level, Level::Ok);
        assert!(detail.contains("is under way since"), "{detail}");
    }
}

#[tokio::test]
async fn another_figure_holds_from_the_next_event() {
    let r = Rig::new().await;
    r.open(1).await;
    r.rules(|rules| rules["triage"]["new_issues"] = json!(2))
        .await;
    assert!(r.notes().is_empty());
    r.open(2).await;
    assert_eq!(r.notes()[0].body["opened"], 2);
}

/// The rules name `demo`, three issues are opened, and other rules follow. The
/// coordinator reads the issues first, and gives the event of the first rules.
async fn read_before_their_rules(r: &Rig) -> Message {
    let (first, issues) = backlog(r, [1, 2, 3]).await;
    for mut m in issues {
        r.play(&mut m).await;
    }
    assert!(r.notes().is_empty());
    first
}

/// The same, with nothing read yet. The first issue is from before the rules.
async fn backlog(r: &Rig, numbers: [u64; 3]) -> (Message, Vec<Message>) {
    let minute = chrono::Duration::minutes(1);
    let old = r.issue("demo", 9, "issue-opened");
    r.p.clock.advance(minute);
    r.rules(|rules| rules["triage"]["repos"] = json!(["demo"]))
        .await;
    let first = r.rules_event().await;
    r.p.clock.advance(minute);
    let mut issues = vec![old];
    issues.extend(numbers.map(|n| r.issue("demo", n, "issue-opened")));
    r.p.clock.advance(minute);
    r.rules(|rules| rules["tasks_in_hand"] = json!(2)).await;
    (first, issues)
}

/// The documents that keep early openings.
async fn early(r: &Rig) -> Vec<String> {
    r.ctx.hub.doc_keys(EARLY).await.unwrap()
}

/// The coordinator before this one set the time by an issue, and kept no word of
/// what it is worth. The hub has it when this one starts.
#[tokio::test]
async fn a_time_that_an_older_coordinator_set_is_not_taken_for_final() {
    let mut r = Rig::with(json!({"repos":[],"new_issues":3})).await;
    let (mut first, issues) = backlog(&r, [1, 2, 3]).await;
    let rules = r.ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let set = json!({"demo":utc_stamp(rules.created)});
    r.ctx.hub.doc_create(COUNTING, set).await.unwrap();
    for mut m in issues {
        r.play(&mut m).await;
    }
    assert!(r.notes().is_empty());
    r.play(&mut first).await;
    let notes = r.notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["opened"], 3);
    r.published();
}

#[tokio::test]
async fn a_backlog_is_kept_in_parts_and_all_of_them_count() {
    let mut r = Rig::with(json!({"repos":[],"new_issues":3})).await;
    let (mut first, issues) = backlog(&r, [999, 1000, 40_000]).await;
    for mut m in issues {
        r.play(&mut m).await;
    }
    let parts = [0, 1, 40].map(|n| format!("{EARLY}demo.{n}"));
    assert_eq!(early(&r).await, parts);
    r.play(&mut first).await;
    assert_eq!(r.notes()[0].body["opened"], 3);
    assert!(early(&r).await.is_empty());
    r.published();
}

#[tokio::test]
async fn an_old_issue_is_kept_only_until_the_time_is_final() {
    for settled in [false, true] {
        let r = Rig::new().await;
        if settled {
            r.rules_changed().await;
        }
        let mut old = r.issue("demo", 5, "issue-opened");
        old.body["at"] = json!("2026-01-02T03:04:05Z");
        r.play(&mut old).await;
        assert_eq!(early(&r).await.is_empty(), settled);
    }
}

#[tokio::test]
async fn issues_read_before_the_rules_that_named_the_repository_count_after_them() {
    let mut r = Rig::with(json!({"repos":[],"new_issues":3})).await;
    let mut first = read_before_their_rules(&r).await;
    r.play(&mut first).await;
    r.again(&first).await;
    // The one from before those rules has no part in it.
    let notes = r.notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["cause"], "new-issues");
    assert_eq!(notes[0].body["opened"], 3);
    assert_eq!(r.doc().await["opened"], json!([]));
    assert!(early(&r).await.is_empty());
    let settled = r.ctx.hub.doc_get(SETTLED).await.unwrap().unwrap();
    assert_eq!(settled.value, json!(["demo"]));
    r.published();
}

#[tokio::test]
async fn an_issue_closed_before_the_rules_are_read_does_not_count_after_them() {
    let r = Rig::with(json!({"repos":[],"new_issues":3})).await;
    let mut first = read_before_their_rules(&r).await;
    r.close(2).await;
    r.play(&mut first).await;
    assert!(r.notes().is_empty());
    assert_eq!(r.doc().await["opened"], json!([1, 3]));
    r.open(4).await;
    assert_eq!(r.notes().len(), 1);
}

#[tokio::test]
async fn a_restart_while_late_rules_are_read_loses_no_issue() {
    for point in [
        COUNTING,
        DOC,
        INBOX,
        "doc.coordinator.early.demo.0",
        SETTLED,
    ] {
        let r = Rig::with(json!({"repos":[],"new_issues":3})).await;
        let mut first = read_before_their_rules(&r).await;
        inject(&r.p, &mut first);
        cut(&r, point, &first).await;
        r.again(&first).await;
        r.again(&first).await;
        let notes = r.notes();
        assert_eq!(notes.len(), 1, "{point}");
        assert_eq!(notes[0].body["opened"], 3, "{point}");
        assert!(early(&r).await.is_empty(), "{point}");
    }
}

#[tokio::test]
async fn rules_that_ask_for_fewer_issues_start_the_pass_themselves() {
    for running in [false, true] {
        let mut r = Rig::new().await;
        if running {
            r.play(&mut r.tick("tick-1")).await;
        }
        r.open(1).await;
        r.open(2).await;
        let before = r.notes().len();
        // Rules that leave the figure alone start nothing.
        r.rules_changed().await;
        assert_eq!(r.notes().len(), before);
        r.rules(|rules| rules["triage"]["new_issues"] = json!(2))
            .await;
        let mut changed = r.rules_event().await;
        r.play(&mut changed).await;
        r.again(&changed).await;
        let notes = r.notes();
        // One that is under way ends first.
        assert_eq!(notes.len(), 1, "{running}");
        if running {
            r.end(&notes[0], "clean").await;
        }
        let last = r.notes().pop().unwrap();
        assert_eq!(last.body["cause"], "new-issues");
        assert_eq!(last.body["opened"], 2);
        r.published();
    }
}

use hgl_ai_coordinator::expected::Monitor;

impl Rig {
    async fn expect_daily(&self) {
        let due = utc_stamp(self.ctx.hub.clock().now());
        self.rules(|rules| {
            rules["repos"] = json!(["demo"]);
            rules["expected_work"] = json!({"check_seconds":10,"jobs":[{
                "repo":"demo","schedule":"triage","source":"triage","enabled":true,
                "first_due":due,"every_seconds":3600,"grace_seconds":180
            }]});
            rules["schedules"]["triage"] = json!({"name":"triage","spec":{
                "schedule":{"every":{"period":3600,"offset":0}},"grace":180,"not_after":3600
            },"by":"operator","at":due});
        })
        .await;
    }

    async fn check_job(&self) -> Value {
        self.check_job_at(0).await
    }

    async fn check_job_at(&self, index: usize) -> Value {
        let hub = self.ctx.hub.as_ref();
        // Each check also proves that the preceding pass survives a restart.
        let interval = Monitor::default()
            .check(hub, &Default::default(), Default::default())
            .await
            .unwrap();
        assert_eq!(interval, 10);
        hub.doc_get("doc.coordinator.work")
            .await
            .unwrap()
            .unwrap()
            .value["jobs"][index]
            .clone()
    }

    fn alerts(&self) -> Vec<Value> {
        self.p
            .hub
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .filter(|m| m.env.kind == "evt.coordinator.alert")
            .map(|m| m.body)
            .collect()
    }
}

#[tokio::test]
async fn expected_triage_without_a_rule_is_never_started() {
    let mut r = Rig::with(json!({})).await;
    r.expect_daily().await;
    r.rules(|rules| {
        rules.as_object_mut().unwrap().remove("triage");
    })
    .await;
    for _ in 0..2 {
        let row = r.check_job().await;
        assert_eq!(row["state"], "never_started");
        assert_eq!(row["problem"], "rule");
        let (level, detail) = r.shown().await;
        assert_eq!(level, Level::Warn, "{detail}");
        assert!(detail.contains("never_started"));
    }
    assert_eq!(r.alerts().len(), 1);
    assert_eq!(r.alerts()[0]["cause"], "rule");
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
        .await;
    assert_eq!(r.check_job().await["state"], "off");
    assert_eq!(r.alerts()[1]["state"], "recovered");
    r.published();
}

#[tokio::test]
async fn lost_tick_without_a_scheduler_alerts_once_and_empty_pass_recovers() {
    let mut r = Rig::new().await;
    r.expect_daily().await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.p.hub.cut("evt.coordinator.alert", 0);
    let mut monitor = Monitor::default();
    assert!(
        monitor
            .check(r.ctx.hub.as_ref(), &Default::default(), Default::default())
            .await
            .is_err()
    );
    for _ in 0..2 {
        let row = r.check_job().await;
        assert_eq!(row["missing_tick"], true);
        assert_eq!(row["state"], "never_started");
    }
    assert_eq!(r.alerts().len(), 1);
    assert_eq!(r.alerts()[0]["cause"], "missing_tick");
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.play(&mut r.tick("scheduled")).await;
    assert_eq!(r.check_job().await["state"], "running");
    r.end(&r.notes()[0], "clean").await;
    for _ in 0..2 {
        let row = r.check_job().await;
        assert_eq!(row["state"], "completed", "{row}");
        assert_eq!(row["count"], 0);
        assert_eq!(row["missing_tick"], false);
    }
    let alerts = r.alerts();
    assert_eq!(alerts.len(), 2, "{alerts:?}");
    assert_eq!(alerts[1]["state"], "recovered");
    assert_eq!(alerts[0]["opening"], alerts[1]["opening"]);
    r.published();
}

#[tokio::test]
async fn manual_tick_is_no_daily_evidence_and_a_failed_pass_is_never_green() {
    let r = Rig::new().await;
    r.expect_daily().await;
    let mut manual = r.tick("manual");
    manual.body["manual"] = json!(true);
    r.play(&mut manual).await;
    r.end(&r.notes()[0], "clean").await;
    r.p.clock.advance(chrono::Duration::seconds(60));
    assert_eq!(r.check_job().await["missing_tick"], true);
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.play(&mut r.tick("automatic")).await;
    r.end(&r.notes()[1], "failed").await;
    assert_eq!(r.check_job().await["state"], "failed");
    r.p.clock.advance(chrono::Duration::hours(1));
    // The failure stays visible throughout the next slot's grace period.
    assert_eq!(r.check_job().await["state"], "failed");
    r.p.clock.advance(chrono::Duration::seconds(60));
    assert_eq!(r.check_job().await["state"], "overdue");
}

#[tokio::test]
async fn independent_clock_detects_a_lost_tick_and_reloads_the_rule() {
    use futures::StreamExt;
    let r = Rig::new().await;
    r.expect_daily().await;
    let mut reports = r.ctx.hub.doc_watch("doc.coordinator.work").await.unwrap();
    let watch = tokio::spawn(hgl_ai_coordinator::expected::watch(
        Monitor::default(),
        r.ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    let first = reports.next().await.unwrap().unwrap();
    assert_eq!(first.value["jobs"][0]["state"], "not_due");
    // Nothing publishes a tick or any other event. Only the injected clock moves.
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.p.hub.until(|_| !r.alerts().is_empty()).await;
    assert_eq!(r.alerts()[0]["cause"], "missing_tick");
    // A rules edit takes effect before the next clock advance.
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
        .await;
    r.p.hub.until(|_| r.alerts().len() >= 2).await;
    assert_eq!(r.alerts()[1]["state"], "recovered");
    watch.abort();
}

#[tokio::test]
async fn missing_repository_is_unhealthy_even_with_a_rule() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.rules(|rules| rules["repos"] = json!([])).await;
    let row = r.check_job().await;
    assert_eq!(row["problem"], "repository");
    assert_eq!(row["state"], "never_started");
    assert_eq!(r.shown().await.0, Level::Warn);
    assert_eq!(r.alerts()[0]["cause"], "repository");
}

#[tokio::test]
async fn nightly_is_switched_off_without_an_alert() {
    let r = Rig::new().await;
    r.expect_daily().await;
    let checks = dispatch().checks(&r.ctx).await;
    let nightly = checks.iter().find(|c| c.name == "nightly").unwrap();
    assert_eq!(nightly.level, Level::Ok);
    assert_eq!(nightly.detail, "switched off");
    r.check_job().await;
    assert!(r.alerts().is_empty());
}

#[tokio::test]
async fn a_daily_result_needs_the_tick_id_and_an_explicit_count() {
    let r = Rig::new().await;
    r.counts().await;
    let mut tick = r.tick("counts-1");
    tick.body["schedule"] = json!("counts");
    r.play(&mut tick).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    let key = "doc.coordinator.pass.counts.demo.counts-1";
    let mut pass = example("common/work-pass.v1.examples/ok/empty.json");
    pass["started_at"] = json!(utc_stamp(tick.env.time));
    pass["ended"]["at"] = json!(utc_stamp(r.ctx.hub.clock().now()));
    pass["ended"].as_object_mut().unwrap().remove("count");
    r.ctx.hub.doc_create(key, pass).await.unwrap();
    assert_eq!(r.check_job().await["state"], "never_started");
    revise(&r.p, "coordinator", key, |v| v["tick"] = json!("counts-1")).await;
    assert_eq!(r.check_job().await["problem"], "evidence");
    revise(&r.p, "coordinator", key, |v| v["ended"]["count"] = json!(0)).await;
    let row = r.check_job().await;
    assert_eq!(row["state"], "completed");
    assert_eq!(row["count"], 0);
}

impl Rig {
    async fn add_counts_repo(&self, edit: impl FnOnce(&mut Value)) {
        self.rules(|rules| {
            rules["repos"] = json!(["demo", "other"]);
            let jobs = rules["expected_work"]["jobs"].as_array_mut().unwrap();
            let mut job = jobs[0].clone();
            job["repo"] = json!("other");
            edit(&mut job);
            jobs.push(job);
        })
        .await;
    }

    async fn counts(&self) {
        self.expect_daily().await;
        self.rules(|rules| {
            let mut schedule = rules["schedules"]["triage"].clone();
            schedule["name"] = json!("counts");
            rules["schedules"]["counts"] = schedule;
            let job = &mut rules["expected_work"]["jobs"][0];
            job["source"] = json!("daily");
            job["schedule"] = json!("counts");
            job["unit"] = json!("coordinator");
        })
        .await;
    }

    async fn counted(&self, id: &str, result: &str, seconds: i64) {
        let mut tick = self.tick(id);
        tick.body["schedule"] = json!("counts");
        self.play(&mut tick).await;
        self.save_count("demo", &tick, result, seconds).await;
    }

    async fn save_count(&self, repo: &str, tick: &Message, result: &str, seconds: i64) {
        let id = &tick.env.id;
        let at = utc_stamp(tick.env.time + chrono::Duration::seconds(seconds));
        let pass = json!({"repo":repo,"tick":id,"started_at":utc_stamp(tick.env.time),
            "ended":{"at":at,"result":result,"count":3}});
        let key = format!("doc.coordinator.pass.counts.{repo}.{id}");
        self.ctx.hub.doc_create(&key, pass).await.unwrap();
    }

    fn transitions(&self, cause: &str) -> Vec<Value> {
        self.alerts()
            .into_iter()
            .filter(|a| a["cause"] == cause)
            .map(|a| a["state"].clone())
            .collect()
    }

    async fn cut_after_one_alert(&self) {
        self.p.hub.cut("evt.coordinator.alert", 1);
        assert!(
            Monitor::default()
                .check(
                    self.ctx.hub.as_ref(),
                    &Default::default(),
                    Default::default()
                )
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn expected_slots_reconcile_a_gap_and_a_failure_before_later_success() {
    let r = Rig::new().await;
    r.counts().await;
    assert_eq!(r.check_job().await["state"], "not_due");
    r.p.clock.advance(chrono::Duration::hours(1));
    r.counted("first-failure", "failed", 10).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    r.counted("second-success", "passed", 20).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    r.cut_after_one_alert().await;
    for _ in 0..2 {
        assert_eq!(r.check_job().await["state"], "completed");
        for cause in ["missing_tick", "failed"] {
            assert_eq!(r.transitions(cause), ["open", "recovered"]);
        }
    }
}

#[tokio::test]
async fn expected_slots_preserve_an_automatic_pass_after_a_manual_one() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.play(&mut r.tick("automatic")).await;
    r.end(&r.notes()[0], "clean").await;
    let mut manual = r.tick("manual");
    manual.body["manual"] = json!(true);
    r.play(&mut manual).await;
    r.end(&r.notes()[1], "failed").await;
    assert_eq!(r.check_job().await["state"], "completed");
    assert!(r.alerts().is_empty());
}

#[tokio::test]
async fn expected_slots_do_not_invent_a_count_for_an_old_uncounted_pass() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.play(&mut r.tick("automatic")).await;
    revise(&r.p, "coordinator", DOC, |d| {
        d["pass"].as_object_mut().unwrap().remove("opened");
    })
    .await;
    r.end(&r.notes()[0], "clean").await;
    let row = r.check_job().await;
    assert_eq!(row["problem"], "evidence");
    assert!(row.get("count").is_none());
}

#[tokio::test]
async fn expected_slots_record_deadlines_before_recovery() {
    for late_tick in [false, true] {
        let r = Rig::new().await;
        r.expect_daily().await;
        let mut tick = r.tick("automatic");
        if late_tick {
            r.p.clock.advance(chrono::Duration::seconds(121));
        }
        r.play(&mut tick).await;
        if !late_tick {
            r.p.clock.advance(chrono::Duration::seconds(61));
        }
        r.end(&r.notes()[0], "clean").await;
        for _ in 0..2 {
            assert_eq!(r.check_job().await["state"], "completed");
            let cause = if late_tick { "missing_tick" } else { "overdue" };
            assert_eq!(r.transitions(cause), ["open", "recovered"]);
        }
    }
}

#[tokio::test]
async fn expected_slots_reject_a_terminal_time_before_start_even_during_grace() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("backwards", "failed", -1).await;
    let row = r.check_job().await;
    assert_eq!(row["problem"], "evidence");
    assert_ne!(row["state"], "running");
}

#[tokio::test]
async fn expected_slots_keep_a_missing_tick_open_across_rule_removal() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.check_job().await;
    r.rules(|rules| {
        rules.as_object_mut().unwrap().remove("triage");
    })
    .await;
    r.check_job().await;
    assert_eq!(r.transitions("rule"), ["open"]);
    assert_eq!(r.transitions("missing_tick"), ["open"]);
}

#[tokio::test]
async fn expected_slots_require_distinct_report_rows() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.rules(|rules| {
        let jobs = rules["expected_work"]["jobs"].as_array_mut().unwrap();
        let mut job = jobs[0].clone();
        job["repo"] = json!("other");
        job["enabled"] = json!(false);
        jobs.push(job);
    })
    .await;
    r.check_job().await;
    let health = async || {
        dispatch()
            .checks(&r.ctx)
            .await
            .into_iter()
            .find(|c| c.name == "expected-work")
            .unwrap()
            .level
    };
    assert_eq!(health().await, Level::Ok);
    revise(&r.p, "coordinator", "doc.coordinator.work", |d| {
        d["jobs"][1] = d["jobs"][0].clone()
    })
    .await;
    assert_eq!(health().await, Level::Warn);
}

#[tokio::test]
async fn expected_slots_check_the_entire_draft_after_an_alert_cut() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.p.hub.cut("evt.coordinator.alert", 0);
    let check = async || {
        Monitor::default()
            .check(r.ctx.hub.as_ref(), &Default::default(), Default::default())
            .await
    };
    assert!(check().await.is_err());
    let ledger = r
        .ctx
        .hub
        .doc_get("doc.coordinator.alerts")
        .await
        .unwrap()
        .unwrap();
    let pending = &ledger.value["pending"][0];
    let wrong = Draft::new("evt.coordinator.alert", pending[1].clone())
        .id(pending[0].as_str().unwrap())
        .v(2);
    r.ctx.hub.publish(wrong).await.unwrap();
    assert!(check().await.is_err());
}

impl Rig {
    async fn unfinished(&self, late: bool) -> &'static str {
        self.counts().await;
        let mut tick = self.tick("unfinished");
        tick.body["schedule"] = json!("counts");
        self.play(&mut tick).await;
        if late {
            self.p.clock.advance(chrono::Duration::seconds(121));
            assert_eq!(self.check_job().await["state"], "never_started");
        }
        let key = self.start_pass().await;
        if !late {
            self.p.clock.advance(chrono::Duration::seconds(121));
        }
        key
    }

    async fn check_without(&self, key: &str) -> Value {
        self.check_with_faults(&[key]).await
    }

    async fn check_with_faults(&self, keys: &[&str]) -> Value {
        use super::faulty_read_hub::FaultyReadHub;
        let denied = |key: &str| hgl_ai_kit::HubError::Denied {
            subject: key.into(),
            who: "coordinator".into(),
        };
        let faulty = FaultyReadHub {
            inner: self.ctx.hub.clone(),
            list_error: None,
            extra_keys: Vec::new(),
            faults: keys.iter().map(|&k| (k.to_owned(), denied(k))).collect(),
        };
        Monitor::default()
            .check(&faulty, &Default::default(), Default::default())
            .await
            .unwrap();
        self.ctx
            .hub
            .doc_get("doc.coordinator.work")
            .await
            .unwrap()
            .unwrap()
            .value["jobs"][0]
            .clone()
    }

    async fn start_pass(&self) -> &'static str {
        let key = "doc.coordinator.pass.counts.demo.unfinished";
        let start = utc_stamp(self.ctx.hub.clock().now());
        self.ctx
            .hub
            .doc_create(
                key,
                json!({"repo":"demo","tick":"unfinished","started_at":start}),
            )
            .await
            .unwrap();
        key
    }

    async fn finish_pass(&self, key: &str, result: &str) {
        revise(
            &self.p,
            "coordinator",
            key,
            |v| {
                v["ended"] =
                    json!({"at":utc_stamp(self.ctx.hub.clock().now()),"result":result,"count":2})
            },
        )
        .await;
    }
}

#[tokio::test]
async fn expected_slots_keep_an_overdue_start_until_its_terminal_result() {
    for (late, saw_start) in [(false, true), (true, true), (true, false)] {
        let r = Rig::new().await;
        let key = r.unfinished(late).await;
        if saw_start {
            assert_eq!(r.check_job().await["state"], "overdue");
        }
        r.finish_pass(key, "failed").await;
        r.p.clock.advance(chrono::Duration::seconds(3419));
        r.counted("later", "passed", 10).await;
        r.p.clock.advance(chrono::Duration::seconds(30));
        for _ in 0..2 {
            assert_eq!(r.check_job().await["state"], "completed");
            assert_eq!(r.transitions("failed"), ["open", "recovered"]);
            if saw_start {
                assert_eq!(r.transitions("overdue"), ["open", "recovered"]);
            }
        }
    }
}

enum InterimCheck {
    Overdue,
    Denied,
    Skipped,
}

#[tokio::test]
async fn expected_slots_follow_a_tick_first_seen_after_expiry() {
    use InterimCheck::*;
    for check in [Overdue, Denied, Skipped] {
        let (r, _) = late_tick(check).await;
        r.p.clock.advance(chrono::Duration::seconds(120));
        for _ in 0..2 {
            assert_eq!(r.check_job().await["state"], "completed");
            assert_eq!(r.transitions("failed"), ["open", "recovered"]);
            assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
        }
    }
}

fn tick_key(tick: &Message) -> String {
    format!(
        "doc.coordinator.tick.counts.{}",
        tick.body["due"].as_str().unwrap()
    )
}

async fn late_tick(check: InterimCheck) -> (Rig, String) {
    let r = Rig::new().await;
    r.counts().await;
    let mut tick = r.tick("unfinished");
    tick.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_job().await["missing_tick"], true);
    r.play(&mut tick).await;
    let key = r.start_pass().await;
    match check {
        InterimCheck::Denied => assert_eq!(r.check_without(key).await["problem"], "evidence"),
        InterimCheck::Overdue => assert_eq!(r.check_job().await["state"], "overdue"),
        InterimCheck::Skipped => (), // The next check sees both terminal results.
    }
    r.finish_pass(key, "failed").await;
    r.p.clock.advance(chrono::Duration::seconds(3360));
    r.counted("later", "passed", 1).await;
    (r, tick_key(&tick))
}

#[tokio::test]
async fn expected_slots_use_an_intervening_tick_despite_an_unreadable_gap() {
    let (r, key) = late_tick(InterimCheck::Skipped).await;
    r.p.clock.advance(chrono::Duration::seconds(3720));
    for _ in 0..2 {
        assert_eq!(r.check_without(&key).await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
    }
    restored_gaps(&r).await;
}

#[tokio::test]
async fn expected_slots_remember_a_job_enabled_before_its_first_slot() {
    let r = Rig::new().await;
    r.counts().await;
    let first = r.ctx.hub.clock().now() + chrono::Duration::seconds(1);
    r.rules(|rules| rules["expected_work"]["jobs"][0]["first_due"] = json!(utc_stamp(first)))
        .await;
    assert_eq!(r.check_job().await["state"], "not_due");
    r.p.clock.set(first);
    r.counted("first", "failed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(1));
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
        .await;
    assert_eq!(r.check_job().await["state"], "off");
    r.p.clock.advance(chrono::Duration::seconds(120));
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(true))
        .await;
    assert_eq!(r.check_job().await["state"], "failed");
    assert_eq!(r.transitions("failed"), ["open"]);
}

#[tokio::test]
async fn expected_slots_larger_grace_does_not_recover_a_missing_tick() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("first", "passed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(3720));
    assert_eq!(r.check_job().await["missing_tick"], true);
    r.p.clock.advance(chrono::Duration::seconds(3480));
    r.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(3700))
        .await;
    for _ in 0..2 {
        assert_eq!(r.check_job().await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open"]);
        r.p.clock.advance(chrono::Duration::seconds(40));
    }
}

#[tokio::test]
async fn expected_slots_do_not_retry_a_settled_pass_after_a_read_error() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("settled", "passed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    let key = "doc.coordinator.pass.counts.demo.settled";
    assert_eq!(r.check_without(key).await["problem"], "evidence");
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.counted("next", "failed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    for _ in 0..2 {
        assert_eq!(r.check_without(key).await["state"], "failed");
        assert_eq!(r.transitions("failed"), ["open"]);
        assert_eq!(r.transitions("evidence"), ["open", "recovered"]);
    }
}

async fn first_tick() -> (Rig, String) {
    let r = Rig::new().await;
    r.counts().await;
    let first = r.ctx.hub.clock().now();
    let key = format!("doc.coordinator.tick.counts.{}", utc_stamp(first));
    r.counted("hidden", "failed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    (r, key)
}

async fn unreadable_first_tick() -> (Rig, String, Message) {
    let (r, key) = first_tick().await;
    let mut tick = r.tick("late");
    tick.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    for _ in 0..2 {
        let row = r.check_without(&key).await;
        assert_eq!(row["problem"], "evidence");
        assert_eq!(row["due"], tick.body["due"]);
        assert_eq!(row["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open"]);
    }
    (r, key, tick)
}

#[tokio::test]
async fn expected_slots_recover_an_isolated_gap_before_the_next_deadline() {
    let (r, key, mut tick) = unreadable_first_tick().await;
    r.play(&mut tick).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    for _ in 0..2 {
        assert_eq!(r.check_without(&key).await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
    }
    restored_gaps(&r).await;
}

async fn restored_gaps(r: &Rig) {
    for _ in 0..2 {
        assert_eq!(r.check_job().await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
        assert_eq!(r.transitions("failed"), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_separate_gaps_when_the_denied_read_moves() {
    let (r, _, mut tick) = unreadable_first_tick().await;
    r.play(&mut tick).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    for _ in 0..2 {
        assert_eq!(
            r.check_without(&tick_key(&tick)).await["missing_tick"],
            true
        );
        assert_eq!(r.transitions("missing_tick"), ["open"]);
    }
    restored_gaps(&r).await;
}

#[tokio::test]
async fn expected_slots_report_current_despite_a_denied_deadline() {
    let (r, _, mut tick) = unreadable_first_tick().await;
    r.play(&mut tick).await;
    r.p.clock.advance(chrono::Duration::seconds(3360));
    current_during_denial(&r, &tick_key(&tick)).await;
}

async fn current_during_denial(r: &Rig, denied: &str) {
    let due = utc_stamp(r.ctx.hub.clock().now());
    r.counted("current", "passed", 0).await;
    for _ in 0..2 {
        let row = r.check_without(denied).await;
        assert_eq!(row["due"], due);
        assert_eq!(row["missing_tick"], false);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_keep_two_gaps_across_a_denied_intervening_tick() {
    let r = Rig::new().await;
    r.counts().await;
    r.p.clock.advance(chrono::Duration::hours(1));
    let key = tick_key(&r.tick("between"));
    r.counted("between", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(7140));
    r.counted("last", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    for _ in 0..2 {
        assert_eq!(r.check_without(&key).await["problem"], "evidence");
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
    two_recovered_gaps(&r, "completed").await;
}

async fn two_recovered_gaps(r: &Rig, state: &str) {
    for _ in 0..2 {
        assert_eq!(r.check_job().await["state"], state);
        assert_eq!(
            r.transitions("missing_tick"),
            ["open", "recovered", "open", "recovered"]
        );
    }
}

async fn missing_first_slot() -> (Rig, String) {
    let r = Rig::new().await;
    r.counts().await;
    let key = tick_key(&r.tick("first"));
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_job().await["missing_tick"], true);
    (r, key)
}

#[tokio::test]
async fn expected_slots_keep_a_late_deadline_after_a_denied_recovery() {
    for saw_recovery in [true, false] {
        let (r, key) = late_after_denial(saw_recovery).await;
        assert_eq!(r.check_without(&key).await["problem"], "evidence");
        two_recovered_gaps(&r, "overdue").await;
    }
}

async fn late_after_denial(saw_recovery: bool) -> (Rig, String) {
    let (r, _) = missing_first_slot().await;
    r.p.clock.advance(chrono::Duration::seconds(3420));
    let key = tick_key(&r.tick("between"));
    r.counted("between", "passed", 0).await;
    if saw_recovery {
        assert_eq!(r.check_job().await["state"], "completed");
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
    r.p.clock.advance(chrono::Duration::seconds(3540));
    let mut late = r.tick("late");
    late.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.play(&mut late).await;
    (r, key)
}

#[tokio::test]
async fn expected_slots_keep_a_deferred_deadline_before_a_newer_gap() {
    for saw_late_tick in [false, true] {
        let (r, key) = late_after_denial(false).await;
        if saw_late_tick {
            assert_eq!(r.check_without(&key).await["missing_tick"], false);
            assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
        }
        let before = r.transitions("missing_tick");
        r.p.clock.advance(chrono::Duration::seconds(3540));
        assert_eq!(r.check_without(&key).await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), before);
        for _ in 0..2 {
            assert_eq!(r.check_job().await["missing_tick"], true);
            assert_eq!(
                r.transitions("missing_tick"),
                ["open", "recovered", "open", "recovered", "open"]
            );
        }
    }
}

#[tokio::test]
async fn expected_slots_replay_both_gaps_across_a_denied_resume() {
    let (r, _) = denied_resume().await;
    r.p.clock.advance(chrono::Duration::seconds(7140));
    r.counted("last", "passed", 0).await;
    two_recovered_gaps(&r, "completed").await;
}

async fn denied_resume() -> (Rig, String) {
    let r = Rig::new().await;
    r.counts().await;
    let key = tick_key(&r.tick("first"));
    assert_eq!(r.check_job().await["state"], "not_due");
    r.p.clock.advance(chrono::Duration::seconds(240));
    suspend(&r, 3420).await;
    assert_eq!(r.check_without(&key).await["state"], "not_due");
    (r, key)
}

#[tokio::test]
async fn expected_slots_restore_the_gap_before_an_isolated_post_resume_miss() {
    for restore_at_c in [false, true] {
        let (r, key) = denied_resume().await;
        restore_separate_gaps(&r, &key, restore_at_c).await;
    }
}

#[tokio::test]
async fn expected_slots_restore_the_gap_before_a_timely_intervening_tick() {
    let r = Rig::new().await;
    r.counts().await;
    let key = tick_key(&r.tick("first"));
    r.p.clock.advance(chrono::Duration::hours(1));
    r.counted("between", "passed", 0).await;
    restore_separate_gaps(&r, &key, true).await;
}

async fn restore_separate_gaps(r: &Rig, key: &str, restore_at_c: bool) {
    r.p.clock.advance(chrono::Duration::seconds(3720));
    assert_eq!(r.check_without(key).await["missing_tick"], true);
    if restore_at_c {
        assert_eq!(r.check_job().await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
    }
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.counted("last", "passed", 0).await;
    two_recovered_gaps(r, "completed").await;
}

#[tokio::test]
async fn expected_slots_restore_a_late_tick_before_an_open_isolated_gap() {
    for cut in [false, true] {
        let r = unseen_late_tick().await;
        if cut {
            r.cut_after_one_alert().await;
            assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
        }
        for _ in 0..2 {
            assert_eq!(r.check_job().await["missing_tick"], true);
            assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
        }
        recover_isolated_gap(&r, "c").await;
    }
}

#[tokio::test]
async fn expected_slots_restore_a_late_tick_after_the_next_timely_tick() {
    recover_isolated_gap(&unseen_late_tick().await, "c").await;
}

async fn unseen_late_tick() -> Rig {
    let r = Rig::new().await;
    r.counts().await;
    let mut a = r.tick("a");
    a.body["schedule"] = json!("counts");
    let key = tick_key(&a);
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.play(&mut a).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    assert_eq!(r.check_without(&key).await["missing_tick"], true);
    assert_eq!(r.transitions("missing_tick"), ["open"]);
    r
}

#[tokio::test]
async fn expected_slots_backfill_a_new_repository_without_replaying_the_schedule() {
    let r = unseen_late_tick().await;
    backfill_other(&r, "a", |_| {}).await;
    recover_isolated_gap(&r, "c").await;
}

async fn backfill_other(r: &Rig, id: &str, edit: impl FnOnce(&mut Value)) {
    assert_eq!(r.check_job().await["missing_tick"], true);
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
    let at = utc_stamp(r.ctx.hub.clock().now() - chrono::Duration::seconds(3540));
    let pass = json!({"repo":"other","tick":id,"started_at":at,
        "ended":{"at":at,"result":"failed","count":0}});
    r.ctx
        .hub
        .doc_create(&format!("doc.coordinator.pass.counts.other.{id}"), pass)
        .await
        .unwrap();
    r.add_counts_repo(edit).await;
    for _ in 0..2 {
        assert_eq!(r.check_job().await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
        assert_eq!(r.transitions("failed"), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_shared_schedule_keeps_each_pass_grace() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("a", "passed", 0).await;
    let start = utc_stamp(r.ctx.hub.clock().now());
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    r.add_counts_repo(|job| job["grace_seconds"] = json!(600))
        .await;
    let pass = json!({"repo":"other","tick":"a","started_at":start});
    r.ctx
        .hub
        .doc_create("doc.coordinator.pass.counts.other.a", pass)
        .await
        .unwrap();
    assert_eq!(r.check_job_at(1).await["state"], "running");
    assert!(r.transitions("overdue").is_empty());
    r.p.clock.advance(chrono::Duration::seconds(420));
    assert_eq!(r.check_job_at(1).await["state"], "overdue");
    assert_eq!(r.transitions("overdue"), ["open"]);
}

#[tokio::test]
async fn expected_slots_shared_schedule_matches_overlapping_due_times() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("a", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    let mut b = r.tick("b");
    b.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.play(&mut b).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    backfill_other(&r, "b", |job| job["first_due"] = b.body["due"].clone()).await;
    recover_isolated_gap(&r, "d").await;
}

#[tokio::test]
async fn expected_slots_shared_schedule_stays_active_during_one_pause() {
    for index in [0, 1] {
        pause_one_repository(index, false, false).await;
    }
}

#[tokio::test]
async fn expected_slots_shared_schedule_remembers_coverage_before_disable() {
    pause_one_repository(1, true, false).await;
}

#[tokio::test]
async fn expected_slots_shared_schedule_reads_covered_tick_after_disable() {
    pause_one_repository(1, true, true).await;
}

#[tokio::test]
async fn expected_slots_recover_despite_denied_covered_tick() {
    let (r, b) = pause_through_b(1).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    r.counted("c", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
        .await;
    for _ in 0..2 {
        r.check_without(&tick_key(&b)).await;
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
    r.check_job().await;
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
}

async fn pause_through_b(index: usize) -> (Rig, Message) {
    let r = Rig::new().await;
    r.counts().await;
    r.add_counts_repo(|_| {}).await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_job().await["missing_tick"], true);
    r.p.clock.advance(chrono::Duration::seconds(60));
    for enabled in [false, true] {
        r.rules(|rules| rules["expected_work"]["jobs"][index]["enabled"] = json!(enabled))
            .await;
        r.check_job().await;
        assert_eq!(r.transitions("missing_tick"), ["open"]);
        if !enabled {
            r.p.clock.advance(chrono::Duration::seconds(3420));
        }
    }
    let mut b = r.tick("b");
    b.body["schedule"] = json!("counts");
    b.body["due"] = json!(utc_stamp(
        r.ctx.hub.clock().now() - chrono::Duration::seconds(60)
    ));
    (r, b)
}

async fn pause_one_repository(index: usize, disable_peer: bool, recover: bool) {
    let (r, mut b) = pause_through_b(index).await;
    if recover {
        r.play(&mut b).await;
    }
    r.p.clock
        .advance(chrono::Duration::seconds(if recover { 3660 } else { 3720 }));
    if disable_peer {
        r.rules(|rules| rules["expected_work"]["jobs"][1 - index]["enabled"] = json!(false))
            .await;
    }
    assert_eq!(r.check_job_at(index).await["missing_tick"], true);
    if recover {
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
    } else {
        assert_eq!(r.transitions("missing_tick"), ["open"]);
    }
}

#[tokio::test]
async fn expected_slots_shared_schedule_backfills_a_skipped_slot() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("a", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    r.p.clock.advance(chrono::Duration::seconds(60));
    suspend(&r, 3420).await;
    assert_eq!(r.check_job().await["state"], "not_due");
    let b = utc_stamp(r.ctx.hub.clock().now() - chrono::Duration::seconds(60));
    r.p.clock.advance(chrono::Duration::seconds(3540));
    r.counted("c", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    assert!(r.transitions("missing_tick").is_empty());
    r.add_counts_repo(|job| job["first_due"] = json!(b)).await;
    for _ in 0..2 {
        r.check_job().await;
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_shared_schedule_backfills_a_stricter_deadline() {
    for edit in [false, true] {
        backfill_stricter_deadline(edit).await;
    }
}

async fn backfill_stricter_deadline(edit: bool) {
    let r = Rig::new().await;
    r.counts().await;
    r.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(600))
        .await;
    r.counted("a", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    let mut b = r.tick("b");
    b.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.play(&mut b).await;
    r.save_count("demo", &b, "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(360));
    assert_eq!(r.check_job().await["state"], "completed");
    assert!(r.transitions("missing_tick").is_empty());
    if edit {
        r.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(180))
            .await;
        assert_eq!(r.check_job().await["state"], "completed");
        assert!(r.transitions("missing_tick").is_empty());
    }
    r.save_count("other", &b, "passed", 0).await;
    r.add_counts_repo(|job| {
        job["first_due"] = b.body["due"].clone();
        job["grace_seconds"] = json!(180);
    })
    .await;
    for _ in 0..2 {
        assert_eq!(r.check_job_at(1).await["state"], "completed");
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_recover_a_run_ending_in_an_unreadable_late_tick() {
    for restore_at_c in [true, false] {
        late_tick_between_misses(TickFault::BothTicks, restore_at_c).await;
    }
    late_tick_between_misses(TickFault::RestoreFirst, true).await;
}

#[tokio::test]
async fn expected_slots_recover_a_run_after_a_failed_tick_listing() {
    for fault in [TickFault::ListingAndFirst, TickFault::Listing] {
        late_tick_between_misses(fault, true).await;
    }
}

enum TickFault {
    BothTicks,
    RestoreFirst,
    ListingAndFirst,
    Listing,
}

async fn late_tick_between_misses(fault: TickFault, restore_at_c: bool) {
    let r = Rig::new().await;
    r.counts().await;
    let a = tick_key(&r.tick("a"));
    r.p.clock.advance(chrono::Duration::hours(1));
    let mut b = r.tick("b");
    b.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.play(&mut b).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    let prefix = "doc.coordinator.tick.counts.";
    let row = match fault {
        TickFault::BothTicks | TickFault::RestoreFirst => {
            r.check_with_faults(&[&a, &tick_key(&b)]).await
        }
        TickFault::ListingAndFirst => r.check_with_faults(&[&a, prefix]).await,
        TickFault::Listing => r.check_without(prefix).await,
    };
    assert_eq!(row["missing_tick"], true);
    assert_eq!(r.transitions("missing_tick"), ["open"]);
    if matches!(fault, TickFault::RestoreFirst) {
        assert_eq!(r.check_without(&tick_key(&b)).await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open"]);
    }
    if restore_at_c {
        assert_eq!(r.check_job().await["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
    }
    recover_isolated_gap(&r, "d").await;
}

async fn recover_isolated_gap(r: &Rig, id: &str) {
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.counted(id, "passed", 0).await;
    two_recovered_gaps(r, "completed").await;
    let ids: Vec<_> = r
        .alerts()
        .into_iter()
        .filter(|a| a["cause"] == "missing_tick")
        .map(|a| a["opening"].clone())
        .collect();
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert_eq!(ids[2], ids[3]);
}

#[tokio::test]
async fn expected_slots_join_an_unseen_miss_to_an_isolated_gap() {
    join_isolated_gap(None).await;
}

#[tokio::test]
async fn expected_slots_shared_schedule_joins_an_isolated_gap_on_restore() {
    for delay in [0, 120] {
        join_isolated_gap(Some((delay, 180))).await;
    }
}

#[tokio::test]
async fn expected_slots_shared_schedule_joins_across_grace_windows() {
    join_isolated_gap(Some((0, 3700))).await;
}

async fn join_isolated_gap(add_repo_after: Option<(i64, u64)>) {
    let r = Rig::new().await;
    r.counts().await;
    let key = tick_key(&r.tick("first"));
    r.p.clock.advance(chrono::Duration::hours(2));
    r.counted("c", "passed", 0).await;
    assert_eq!(r.check_without(&key).await["problem"], "evidence");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    if let Some((seconds, grace)) = add_repo_after {
        r.p.clock.advance(chrono::Duration::seconds(seconds));
        r.add_counts_repo(|job| job["grace_seconds"] = json!(grace))
            .await;
    }
    for _ in 0..2 {
        assert_eq!(r.check_job().await["state"], "completed");
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_shared_schedule_joins_checked_backfill() {
    checked_backfill(false, 180).await;
}

#[tokio::test]
async fn expected_slots_join_checked_gap_beyond_backfill_deadline() {
    checked_backfill(false, 3700).await;
}

#[tokio::test]
async fn expected_slots_join_checked_gap_through_late_recovery() {
    checked_backfill(true, 180).await;
}

async fn checked_backfill(late: bool, grace: u64) {
    let r = Rig::new().await;
    r.counts().await;
    let a = r.tick("a").body["due"].clone();
    r.p.clock.advance(chrono::Duration::hours(1));
    let mut b = r.tick("b");
    b.body["schedule"] = json!("counts");
    r.rules(|rules| rules["expected_work"]["jobs"][0]["first_due"] = b.body["due"].clone())
        .await;
    if late {
        r.p.clock.advance(chrono::Duration::seconds(180));
        r.play(&mut b).await;
    }
    r.p.clock
        .advance(chrono::Duration::seconds(if late { 3360 } else { 3600 }));
    r.counted("c", "passed", 0).await;
    if grace == 180 {
        r.p.clock.advance(chrono::Duration::seconds(120));
    }
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    r.add_counts_repo(|job| {
        job["first_due"] = a;
        job["grace_seconds"] = json!(grace);
    })
    .await;
    for _ in 0..2 {
        r.check_job().await;
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_preserve_isolated_miss_after_grace_change() {
    let r = Rig::new().await;
    r.counts().await;
    let a = tick_key(&r.tick("a"));
    r.counted("a", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    let mut b = r.tick("b");
    b.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    r.play(&mut b).await;
    r.check_without(&a).await;
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    r.set_grace(600).await;
    r.p.clock.advance(chrono::Duration::seconds(360));
    r.check_job().await;
    r.add_counts_repo(|job| {
        job["first_due"] = b.body["due"].clone();
        job["grace_seconds"] = json!(180);
    })
    .await;
    r.check_job().await;
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_merge_staggered_schedules_before_joining_misses() {
    let r = Rig::new().await;
    r.counts().await;
    r.rules(|rules| rules["expected_work"]["jobs"][0]["every_seconds"] = json!(7200))
        .await;
    r.p.clock.advance(chrono::Duration::hours(1));
    r.add_counts_repo(|job| job["first_due"] = r.tick("b").body["due"].clone())
        .await;
    for (delay, id) in [(0, "b"), (7140, "d"), (3540, "e")] {
        r.p.clock.advance(chrono::Duration::seconds(delay));
        r.counted(id, "passed", 0).await;
    }
    r.p.clock.advance(chrono::Duration::seconds(120));
    two_recovered_gaps(&r, "completed").await;
}

#[tokio::test]
async fn expected_slots_replay_checked_staggered_tick_on_backfill() {
    let r = Rig::new().await;
    r.counts().await;
    let a = r.tick("a").body["due"].clone();
    r.p.clock.advance(chrono::Duration::hours(1));
    r.rules(|rules| {
        let job = &mut rules["expected_work"]["jobs"][0];
        job["every_seconds"] = json!(7200);
        job["first_due"] = r.tick("b").body["due"].clone();
    })
    .await;
    r.counted("b", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    r.add_counts_repo(|job| job["first_due"] = a).await;
    r.p.clock.advance(chrono::Duration::seconds(7020));
    r.counted("d", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    r.counted("e", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    two_recovered_gaps(&r, "completed").await;
}

impl Rig {
    async fn set_grace(&self, seconds: u64) {
        self.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(seconds))
            .await;
    }
}

#[tokio::test]
async fn expected_slots_keep_newer_recovery_during_overlapping_grace() {
    overlapping_recovery(true, 0).await;
}

#[tokio::test]
async fn expected_slots_find_stored_tick_on_cold_grace_check() {
    for extra in [0, 3600] {
        overlapping_recovery(false, extra).await;
    }
}

async fn overlapping_recovery(interim: bool, extra: i64) {
    let r = Rig::new().await;
    r.counts().await;
    r.set_grace((4000 + extra) as u64).await;
    r.p.clock.advance(chrono::Duration::hours(1));
    let b = r.tick("b").body["due"].clone();
    r.counted("b", "passed", 0).await;
    if interim {
        r.p.clock.advance(chrono::Duration::seconds(340));
        assert_eq!(r.check_job().await["state"], "completed");
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    }
    r.p.clock.advance(chrono::Duration::seconds(if interim {
        3260
    } else {
        3600 + extra
    }));
    let row = r.check_job().await;
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    assert_eq!(row["due"], b);
    assert_eq!(row["state"], "completed");
}

#[tokio::test]
async fn expected_slots_report_terminal_pass_only_once_during_overlapping_grace() {
    let r = Rig::new().await;
    r.counts().await;
    r.set_grace(4000).await;
    r.counted("a", "failed", 0).await;
    assert_eq!(r.check_job().await["state"], "failed");
    r.p.clock.advance(chrono::Duration::seconds(3540));
    r.counted("b", "passed", 0).await;
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
    r.p.clock.advance(chrono::Duration::seconds(340));
    r.check_job().await;
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_keep_failure_in_grace_until_superseded() {
    let r = Rig::new().await;
    r.counts().await;
    r.set_grace(4000).await;
    r.counted("a", "failed", 0).await;
    let mut states = Vec::new();
    for delay in [0, 3600, 340] {
        r.p.clock.advance(chrono::Duration::seconds(delay));
        states.push(r.check_job().await["state"].clone());
    }
    assert_eq!(r.transitions("failed"), ["open"]);
    assert_eq!(states, ["failed", "failed", "failed"]);
    r.p.clock.advance(chrono::Duration::seconds(3200));
    r.counted("c", "passed", 0).await;
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_revisit_older_tick_after_another_miss() {
    delayed_older_tick("failed").await;
}

#[tokio::test]
async fn expected_slots_report_delayed_unstarted_pass_once() {
    delayed_older_tick("never_started").await;
}

async fn delayed_older_tick(cause: &str) {
    let r = Rig::new().await;
    r.counts().await;
    r.rules(|rules| rules["expected_work"]["jobs"][0]["every_seconds"] = json!(300))
        .await;
    let mut a = r.tick("a");
    a.body["schedule"] = json!("counts");
    a.env.time = r.ctx.hub.clock().now() + chrono::Duration::seconds(60);
    for seconds in [180, 300] {
        r.p.clock.advance(chrono::Duration::seconds(seconds));
        assert_eq!(r.check_job().await["missing_tick"], true);
    }
    inject(&r.p, &mut a);
    r.again(&a).await;
    if cause == "failed" {
        r.save_count("demo", &a, cause, 0).await;
    }
    r.p.clock.advance(chrono::Duration::seconds(120));
    r.counted("c", "passed", 0).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    for _ in 0..2 {
        assert_eq!(r.check_job().await["state"], "completed");
        assert_eq!(r.transitions(cause), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_slots_break_a_gap_across_suspension() {
    for sparse in [false, true] {
        gap_after_suspension(sparse).await;
    }
}

async fn gap_after_suspension(sparse: bool) {
    let (r, _) = missing_first_slot().await;
    if sparse {
        // B and D are the sampled endpoints. Only C is suspended.
        r.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(7200))
            .await;
        r.p.clock.advance(chrono::Duration::seconds(3480));
    }
    suspend(&r, if sparse { 3600 } else { 3480 }).await;
    assert_eq!(r.check_job().await["state"], "not_due");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    let until_last = if sparse { 10740 } else { 7140 };
    r.p.clock.advance(chrono::Duration::seconds(until_last));
    r.counted("last", "passed", 0).await;
    two_recovered_gaps(&r, "completed").await;
}

async fn suspend(r: &Rig, seconds: i64) {
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
        .await;
    assert_eq!(r.check_job().await["state"], "off");
    r.p.clock.advance(chrono::Duration::seconds(seconds));
    r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(true))
        .await;
}

#[tokio::test]
async fn expected_slots_keep_one_gap_across_a_denied_absent_tick() {
    let (r, _) = missing_first_slot().await;
    r.p.clock.advance(chrono::Duration::seconds(3420));
    let key = tick_key(&r.tick("absent"));
    r.p.clock.advance(chrono::Duration::hours(1));
    current_during_denial(&r, &key).await;
}

#[tokio::test]
async fn expected_slots_keep_one_gap_when_its_first_slot_stays_unreadable() {
    let (r, key) = missing_first_slot().await;
    r.p.clock.advance(chrono::Duration::seconds(7020));
    current_during_denial(&r, &key).await;
}

#[tokio::test]
async fn expected_slots_keep_one_gap_when_an_isolated_miss_stays_unreadable() {
    let (r, _, tick) = unreadable_first_tick().await;
    r.p.clock.advance(chrono::Duration::seconds(7020));
    current_during_denial(&r, &tick_key(&tick)).await;
}

#[tokio::test]
async fn expected_slots_keep_the_deadline_despite_a_denied_current_tick() {
    let (r, _) = first_tick().await;
    let due = utc_stamp(r.ctx.hub.clock().now());
    r.p.clock.advance(chrono::Duration::hours(1));
    let key = tick_key(&r.tick("current"));
    r.counted("current", "passed", 0).await;
    for _ in 0..2 {
        let row = r.check_without(&key).await;
        assert_eq!(row["due"], due);
        assert_eq!(row["missing_tick"], true);
        assert_eq!(r.transitions("missing_tick"), ["open"]);
    }
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    // Losing access to the same current tick cannot revive its predecessor.
    let denied = r.check_without(&key).await;
    assert_eq!(denied["problem"], "evidence");
    assert_eq!(denied["missing_tick"], false);
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_check_an_isolated_deadline_during_the_next_grace() {
    let (r, key) = first_tick().await;
    r.p.clock.advance(chrono::Duration::hours(1));
    current_during_denial(&r, &key).await;
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_check_the_latest_deadline_despite_an_unreadable_tick() {
    let (r, _, _) = unreadable_first_tick().await;
    assert_eq!(r.check_job().await["missing_tick"], true);
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
    assert_eq!(r.transitions("missing_tick"), ["open"]);
}

#[tokio::test]
async fn expected_slots_do_not_repeat_a_gap_recovered_during_a_tick_read_error() {
    let (r, key, mut tick) = unreadable_first_tick().await;
    r.play(&mut tick).await;
    assert_eq!(r.check_without(&key).await["missing_tick"], false);
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    assert_eq!(r.check_job().await["missing_tick"], false);
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
}

async fn delayed_tick_during_retry() -> (Rig, &'static str) {
    let r = Rig::new().await;
    let key = r.unfinished(false).await;
    assert_eq!(r.check_job().await["state"], "overdue");
    r.p.clock.advance(chrono::Duration::seconds(3419));
    let mut tick = r.tick("later");
    tick.body["schedule"] = json!("counts");
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_without(key).await["missing_tick"], true);
    r.play(&mut tick).await;
    (r, key)
}

#[tokio::test]
async fn expected_slots_retry_a_pass_without_repeating_a_later_tick_gap() {
    let (r, key) = delayed_tick_during_retry().await;
    assert_eq!(r.check_without(key).await["missing_tick"], false);
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    r.finish_pass(key, "failed").await;
    r.check_job().await;
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_recover_a_delayed_tick_before_the_next_gap_on_retry() {
    for still_denied in [false, true] {
        let (r, key) = delayed_tick_during_retry().await;
        r.finish_pass(key, "failed").await;
        r.p.clock.advance(chrono::Duration::seconds(3540));
        if still_denied {
            assert_eq!(r.check_without(key).await["missing_tick"], true);
            assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
        }
        for _ in 0..2 {
            assert_eq!(r.check_job().await["missing_tick"], true);
            assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
            assert_eq!(r.transitions("failed"), ["open", "recovered"]);
        }
    }
}

#[tokio::test]
async fn expected_slots_keep_work_due_before_suspension() {
    for hours in [0, 2] {
        let r = Rig::new().await;
        r.counts().await;
        let mut tick = r.tick("unfinished");
        tick.body["schedule"] = json!("counts");
        r.play(&mut tick).await;
        let key = r.start_pass().await;
        assert_eq!(r.check_job().await["state"], "running");
        r.p.clock.advance(chrono::Duration::seconds(20));
        r.finish_pass(key, "failed").await;
        r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
            .await;
        assert_eq!(r.check_job().await["state"], "off");
        r.p.clock
            .advance(chrono::Duration::seconds(hours * 3600 + 120));
        r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(true))
            .await;
        r.check_job().await;
        assert_eq!(r.transitions("failed").first(), Some(&json!("open")));
        assert!(r.transitions("missing_tick").is_empty());
    }
}

#[tokio::test]
async fn expected_slots_larger_grace_cannot_reopen_a_resolved_failure() {
    let r = Rig::new().await;
    r.counts().await;
    r.counted("failed", "failed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(3540));
    r.counted("success", "passed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    r.p.clock.advance(chrono::Duration::seconds(3480));
    r.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(3700))
        .await;
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_unreadable_pass_or_tick_cannot_resolve_an_open_cause() {
    let r = Rig::new().await;
    let key = r.unfinished(false).await;
    assert_eq!(r.check_job().await["state"], "overdue");
    assert_eq!(r.check_without(key).await["problem"], "evidence");
    assert_eq!(r.check_job().await["state"], "overdue");
    assert_eq!(r.transitions("overdue"), ["open"]);
    r.finish_pass(key, "passed").await;
    r.p.clock.advance(chrono::Duration::hours(1));
    let gap = r.check_job().await;
    assert_eq!(gap["missing_tick"], true);
    let tick = format!(
        "doc.coordinator.tick.counts.{}",
        gap["due"].as_str().unwrap()
    );
    assert_eq!(r.check_without(&tick).await["problem"], "evidence");
    assert_eq!(r.check_job().await["missing_tick"], true);
    assert_eq!(r.transitions("missing_tick"), ["open"]);
    assert_eq!(r.transitions("overdue"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_an_older_completion_cannot_reopen_a_newer_gap() {
    let r = Rig::new().await;
    let key = r.unfinished(false).await;
    assert_eq!(r.check_job().await["state"], "overdue");
    r.p.clock.advance(chrono::Duration::hours(1));
    assert_eq!(r.check_job().await["missing_tick"], true);
    r.finish_pass(key, "passed").await;
    let row = r.check_without(key).await;
    assert_eq!(row["problem"], "evidence");
    assert_eq!(row["missing_tick"], true);
    assert_eq!(r.check_job().await["missing_tick"], true);
    assert_eq!(r.transitions("evidence"), ["open", "recovered"]);
    assert_eq!(r.transitions("missing_tick"), ["open"]);
}

#[tokio::test]
async fn expected_slots_skip_suspension_and_keep_checked_slots_across_edits() {
    for suspended_hours in [Some(0), Some(2), None] {
        let r = Rig::new().await;
        r.counts().await;
        r.counted("failed", "failed", 1).await;
        r.p.clock.advance(chrono::Duration::seconds(3540));
        r.counted("success", "passed", 1).await;
        r.p.clock.advance(chrono::Duration::seconds(120));
        assert_eq!(r.check_job().await["state"], "completed");
        if let Some(hours) = suspended_hours {
            r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(false))
                .await;
            assert_eq!(r.check_job().await["state"], "off");
            r.p.clock.advance(chrono::Duration::hours(hours));
            r.rules(|rules| rules["expected_work"]["jobs"][0]["enabled"] = json!(true))
                .await;
        } else {
            r.rules(|rules| rules["expected_work"]["jobs"][0]["grace_seconds"] = json!(160))
                .await;
        }
        r.check_job().await;
        assert_eq!(r.transitions("failed"), ["open", "recovered"]);
        assert!(r.transitions("missing_tick").is_empty());
        r.p.clock.advance(chrono::Duration::hours(1));
        assert_eq!(r.check_job().await["missing_tick"], true);
    }
}

#[tokio::test]
async fn expected_slots_retry_unreadable_evidence_without_stopping_other_jobs() {
    let r = Rig::new().await;
    r.counts().await;
    r.rules(|rules| {
        let jobs = rules["expected_work"]["jobs"].as_array_mut().unwrap();
        let mut other = jobs[0].clone();
        other["repo"] = json!("elsewhere");
        jobs.push(other);
    })
    .await;
    r.counted("hidden", "failed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    let key = "doc.coordinator.pass.counts.demo.hidden";
    r.check_without(key).await;
    assert_eq!(r.transitions("evidence"), ["open"]);
    assert_eq!(r.transitions("repository"), ["open"]);
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.counted("visible", "passed", 1).await;
    r.p.clock.advance(chrono::Duration::seconds(120));
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("failed"), ["open", "recovered"]);
    assert_eq!(r.transitions("evidence"), ["open", "recovered"]);
}

#[tokio::test]
async fn expected_slots_find_a_pass_between_two_long_gaps() {
    let r = Rig::new().await;
    r.counts().await;
    r.p.clock.advance(chrono::Duration::hours(24));
    r.counted("middle", "failed", 10).await;
    r.p.clock.advance(chrono::Duration::hours(24));
    for _ in 0..2 {
        assert_eq!(r.check_job().await["state"], "overdue");
        assert_eq!(r.transitions("missing_tick"), ["open", "recovered", "open"]);
        assert_eq!(r.transitions("failed"), ["open", "recovered"]);
    }
}
