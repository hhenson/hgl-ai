//! Triage passes (#4553): each day by the scheduler's tick, which these tests
//! play, and after enough new issues.
use super::review::routing::altered::Altered;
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
        m.body["ended_at"] = json!(utc_stamp(self.ctx.hub.clock().now()));
        if outcome == "prep-failed" {
            m.body["error"] = json!("could not prepare");
        }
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
    let end = r.end(&first, "clean").await;
    r.again(&end).await;
    let notes = r.notes();
    assert_eq!(notes.len(), 2);
    assert_eq!(
        notes[1].body,
        json!({"cause":"new-issues","since":doc["pass"]["at"],"opened":4})
    );
    r.end(&notes[1], "clean").await;
    assert_eq!(r.notes().len(), 2);
    assert_eq!(r.doc().await["pass"]["ended"]["how"], "done");
    r.play(&mut r.tick("tick-3")).await;
    assert_eq!(r.notes().len(), 3);
    r.published();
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

/// Where the hub has no batch reads, the host file says how many documents are asked for
/// at once, also by the watch of the retries.
#[tokio::test]
async fn the_lists_of_triage_keep_to_the_reads_of_the_host_file() {
    for most in [1, 3] {
        let file = HostFile::new(&format!("triage-reads-{most}"));
        file.set(&format!("document_reads = {most}"));
        let r = Rig::with(json!({"repos":[],"new_issues":4})).await;
        let (mut first, issues) = backlog(&r, [1000, 2000, 3000]).await;
        for mut m in issues {
            r.play(&mut m).await;
        }
        assert_eq!(early(&r).await.len(), 4);
        inject(&r.p, &mut first);
        let altered = Altered::new(&r.ctx);
        let gets = altered.gets.clone();
        let mut ctx = r.ctx.clone();
        ctx.hub = Arc::new(altered);
        let d = file.start(dispatch());
        assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
        assert!(early(&r).await.is_empty());
        assert_eq!(*gets.lock().unwrap(), (0, most));

        // Each has a retry that is due. The watch publishes one only after its whole list.
        for n in 0..4 {
            let at = utc_stamp(r.ctx.hub.clock().now());
            let pass = json!({"note":format!("triage-{n}"),"to":"triage","cause":"daily",
                "at":at,"place":1,"ended":{"at":at,"how":"failed"},"retry_at":at});
            let doc = json!({"repo":format!("other-{n}"),"pass":pass,"opened":[]});
            let key = format!("doc.coordinator.triage.other-{n}");
            r.ctx.hub.doc_create(&key, doc).await.unwrap();
        }
        *gets.lock().unwrap() = (0, 0);
        let live = hgl_ai_coordinator::Live::at(file.0.clone());
        tokio::select! {
            never = hgl_ai_coordinator::watch_retries(ctx.hub.clone(), live) => match never {},
            () = r.p.hub.until(|_| !r.retry_wakes().is_empty()) => (),
        }
        assert_eq!(*gets.lock().unwrap(), (0, most));
    }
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

const POOL: &str = "doc.coordinator.pool";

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

    fn retry_wakes(&self) -> Vec<Message> {
        self.p
            .hub
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .filter(|m| m.body["rule"] == "triage-retry")
            .collect()
    }

    fn seat_notices(&self) -> Vec<Message> {
        self.p
            .hub
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .filter(|m| {
                m.env.kind == "evt.coordinator.decision"
                    && m.body["action"] == "escalate"
                    && matches!(
                        m.body["rule"].as_str(),
                        Some("seat-failures" | "seat-recovered")
                    )
            })
            .collect()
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
    r.p.clock.advance(chrono::Duration::seconds(180));
    for _ in 0..2 {
        let row = r.check_job().await;
        assert_eq!(row["state"], "never_started");
        assert_eq!(row["problem"], "rule");
        let (level, detail) = r.shown().await;
        assert_eq!(level, Level::Warn, "{detail}");
        assert!(detail.contains("never_started"));
    }
    assert_eq!(r.alerts().len(), 1);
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
    // The pass has begun, and it is still late.
    assert_eq!(r.check_job().await["state"], "overdue");
    assert_eq!(r.alerts().len(), 1);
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
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_job().await["missing_tick"], true);
    r.p.clock.advance(chrono::Duration::seconds(3420));
    r.play(&mut r.tick("automatic")).await;
    r.end(&r.notes()[1], "failed").await;
    // Only a pass that succeeds counts.
    assert_eq!(r.check_job().await["state"], "overdue");
    r.p.clock.advance(chrono::Duration::minutes(10));
    let mut watch = Box::pin(hgl_ai_coordinator::watch_retries(
        r.ctx.hub.clone(),
        Default::default(),
    ));
    assert!(futures::poll!(&mut watch).is_pending());
    r.again(&r.retry_wakes().remove(0)).await;
    r.end(&r.notes()[2], "failed").await;
    r.p.clock.advance(chrono::Duration::hours(1));
    r.play(&mut r.tick("next")).await;
    r.end(&r.notes()[3], "clean").await;
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.transitions("missing_tick"), ["open", "recovered"]);
    assert_eq!(r.alerts().len(), 2);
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
    r.rules(|rules| rules["expected_work"]["jobs"] = json!([]))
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
    r.p.clock.advance(chrono::Duration::seconds(180));
    let row = r.check_job().await;
    assert_eq!(row["problem"], "repository");
    assert_eq!(row["state"], "never_started");
    assert_eq!(r.shown().await.0, Level::Warn);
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
    r.p.clock.advance(chrono::Duration::seconds(180));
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
    /// `other` has the same schedule as `demo`.
    async fn add_counts_repo(&self) {
        self.rules(|rules| {
            rules["repos"] = json!(["demo", "other"]);
            let jobs = rules["expected_work"]["jobs"].as_array_mut().unwrap();
            let mut job = jobs[0].clone();
            job["repo"] = json!("other");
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

    async fn counts_tick(&self, id: &str) -> Message {
        let mut tick = self.tick(id);
        tick.body["schedule"] = json!("counts");
        self.play(&mut tick).await;
        tick
    }

    async fn save_count(&self, repo: &str, tick: &Message, result: &str, seconds: i64) {
        let id = &tick.env.id;
        let at = utc_stamp(tick.env.time + chrono::Duration::seconds(seconds));
        let pass = json!({"repo":repo,"tick":id,"started_at":utc_stamp(tick.env.time),
            "ended":{"at":at,"result":result,"count":3}});
        let key = format!("doc.coordinator.pass.counts.{repo}.{id}");
        self.ctx.hub.doc_create(&key, pass).await.unwrap();
    }

    async fn later(&self, seconds: i64) {
        self.p.clock.advance(chrono::Duration::seconds(seconds));
        self.check_job().await;
    }

    async fn set(&self, field: &str, value: Value) {
        self.rules(|rules| rules["expected_work"]["jobs"][0][field] = value)
            .await;
    }

    /// The causes that stand now.
    fn standing(&self) -> Vec<String> {
        let alerts = self.alerts();
        let over = |a: &&Value| {
            let ends = |b: &&Value| b["opening"] == a["opening"] && b["state"] == "recovered";
            a["state"] == "open" && !alerts.iter().any(|b| ends(&b))
        };
        let open = alerts.iter().filter(over);
        open.map(|a| a["cause"].as_str().unwrap().into()).collect()
    }

    fn transitions(&self, cause: &str) -> Vec<Value> {
        self.alerts()
            .into_iter()
            .filter(|a| a["cause"] == cause)
            .map(|a| a["state"].clone())
            .collect()
    }
}

impl Rig {
    async fn check_without(&self, key: &str) -> Value {
        self.check_with_faults(&[key]).await
    }

    fn without(&self, keys: &[&str]) -> super::faulty_read_hub::FaultyReadHub {
        let denied = |key: &str| hgl_ai_kit::HubError::Denied {
            subject: key.into(),
            who: "coordinator".into(),
        };
        super::faulty_read_hub::FaultyReadHub {
            inner: self.ctx.hub.clone(),
            list_error: None,
            extra_keys: Vec::new(),
            faults: keys.iter().map(|&k| (k.to_owned(), denied(k))).collect(),
        }
    }

    async fn check_with_faults(&self, keys: &[&str]) -> Value {
        let faulty = self.without(keys);
        let check = Monitor::default()
            .check(&faulty, &Default::default(), Default::default())
            .await;
        // Only the queue can fail a check, after the rows are saved.
        assert_eq!(check.is_err(), keys.contains(&POOL), "{check:?}");
        self.ctx
            .hub
            .doc_get("doc.coordinator.work")
            .await
            .unwrap()
            .unwrap()
            .value["jobs"][0]
            .clone()
    }
}

#[tokio::test]
async fn expected_work_preserve_an_automatic_pass_after_a_manual_one() {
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
async fn expected_work_do_not_invent_a_count_for_an_old_uncounted_pass() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.play(&mut r.tick("automatic")).await;
    revise(&r.p, "coordinator", DOC, |d| {
        d["pass"].as_object_mut().unwrap().remove("opened");
    })
    .await;
    r.end(&r.notes()[0], "clean").await;
    let row = r.check_job().await;
    assert_eq!(row["state"], "not_due");
    assert!(row.get("count").is_none());
}

#[tokio::test]
async fn expected_work_reject_a_terminal_time_before_start_even_during_grace() {
    let r = Rig::new().await;
    r.counts().await;
    let tick = r.counts_tick("backwards").await;
    r.save_count("demo", &tick, "passed", -1).await;
    let row = r.check_job().await;
    assert_eq!(row["problem"], "evidence");
    assert_eq!(row["state"], "not_due");
}

#[tokio::test]
async fn expected_work_require_distinct_report_rows() {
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
async fn expected_work_check_the_entire_draft_after_an_alert_cut() {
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

#[tokio::test]
async fn expected_work_late_on_every_row_is_one_alert_of_the_schedule() {
    for (tick, cause) in [(false, "missing_tick"), (true, "schedule")] {
        let r = Rig::new().await;
        r.counts().await;
        r.add_counts_repo().await;
        if tick {
            r.counts_tick("first").await;
        }
        r.later(180).await;
        r.later(3420).await;
        let tick = r.counts_tick("second").await;
        assert_eq!(r.transitions(cause), ["open"]);
        // It stands until each of its rows has a newer pass.
        r.save_count("demo", &tick, "passed", 1).await;
        r.later(10).await;
        assert_eq!(r.transitions(cause), ["open"]);
        r.save_count("other", &tick, "passed", 1).await;
        r.later(10).await;
        assert_eq!(r.transitions(cause), ["open", "recovered"]);
        assert_eq!(r.alerts().len(), 2);
    }
}

#[tokio::test]
async fn expected_work_late_on_one_row_names_that_row() {
    let r = Rig::new().await;
    r.counts().await;
    r.add_counts_repo().await;
    let tick = r.counts_tick("first").await;
    r.save_count("other", &tick, "passed", 1).await;
    r.later(180).await;
    r.later(60).await;
    let alerts = r.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["cause"], "never_started");
    assert_eq!(alerts[0]["repo"], "demo");
}

#[tokio::test]
async fn expected_work_does_not_report_a_miss_that_is_over() {
    let r = Rig::new().await;
    r.counts().await;
    r.check_job().await;
    r.p.clock.advance(chrono::Duration::hours(3));
    let tick = r.counts_tick("fourth").await;
    r.save_count("demo", &tick, "passed", 1).await;
    r.later(10).await;
    assert_eq!(r.alerts(), [] as [Value; 0]);
}

#[tokio::test]
async fn expected_work_is_not_late_while_disabled_or_paused() {
    for paused in [false, true] {
        let r = Rig::new().await;
        r.counts().await;
        let switch = async |on: bool| {
            if paused {
                let places = if on { 3 } else { 0 };
                r.rules(|rules| rules["tasks_in_hand"] = json!(places))
                    .await;
            } else {
                r.set("enabled", json!(on)).await;
            }
        };
        let expected = |r: &Rig| r.transitions("missing_tick");
        switch(false).await;
        r.later(7200).await;
        switch(true).await;
        // The clock starts again here.
        r.later(0).await;
        r.later(3779).await;
        assert_eq!(expected(&r), [] as [&str; 0]);
        r.later(1).await;
        assert_eq!(expected(&r), ["open"]);
        // Only a newer pass closes it.
        switch(false).await;
        r.later(60).await;
        switch(true).await;
        r.later(60).await;
        assert_eq!(expected(&r), ["open"]);
        let tick = r.counts_tick("newer").await;
        r.save_count("demo", &tick, "passed", 1).await;
        r.later(10).await;
        assert_eq!(expected(&r), ["open", "recovered"]);
    }
}

#[tokio::test]
async fn expected_work_reports_a_failing_read_once_and_decides_nothing_by_it() {
    let r = Rig::new().await;
    r.counts().await;
    r.add_counts_repo().await;
    let tick = r.counts_tick("first").await;
    r.save_count("demo", &tick, "passed", 1).await;
    r.save_count("other", &tick, "passed", 1).await;
    r.later(10).await;
    r.p.clock.advance(chrono::Duration::seconds(3590));
    let tick = r.counts_tick("second").await;
    r.save_count("other", &tick, "passed", 1).await;
    let key = "doc.coordinator.pass.counts.demo.second";
    for seconds in [0, 180, 0, 1, 60] {
        r.p.clock.advance(chrono::Duration::seconds(seconds));
        assert_eq!(r.check_without(key).await["problem"], "evidence");
    }
    // The other row is read all the same, and `demo` is not called late.
    assert_eq!(r.check_job_at(1).await["state"], "completed");
    assert_eq!(r.transitions("overdue"), ["open"]);
    assert_eq!(r.transitions("evidence"), ["open", "recovered"]);
    r.save_count("demo", &tick, "passed", 1).await;
    r.later(10).await;
    assert_eq!(r.transitions("overdue"), ["open", "recovered"]);
    assert_eq!(r.alerts().len(), 4);
}

#[tokio::test]
async fn expected_work_staggered_rows_end_as_one_alert() {
    // No tick at all: `demo` is late first.
    let r = Rig::new().await;
    r.counts().await;
    r.add_counts_repo().await;
    r.set("grace_seconds", json!(60)).await;
    r.later(60).await;
    assert_eq!(r.standing(), ["never_started"]);
    r.later(120).await;
    assert_eq!(r.standing(), ["missing_tick"]);
    r.later(60).await;
    assert_eq!(r.alerts().len(), 3);

    // Only the row with the shorter grace misses its second tick.
    let r = Rig::new().await;
    r.counts().await;
    r.add_counts_repo().await;
    r.set("grace_seconds", json!(60)).await;
    r.counts_tick("first").await;
    r.later(3660).await;
    assert_eq!(r.standing(), ["schedule"]);
    r.later(120).await;
    assert_eq!(r.alerts().len(), 1);
}

#[tokio::test]
async fn expected_work_resumed_row_with_an_old_alert_is_not_late() {
    let r = Rig::new().await;
    r.counts().await;
    r.add_counts_repo().await;
    let tick = r.counts_tick("first").await;
    r.save_count("other", &tick, "passed", 1).await;
    r.later(180).await;
    assert_eq!(r.standing(), ["never_started"]);
    r.set("enabled", json!(false)).await;
    r.later(3000).await;
    r.set("enabled", json!(true)).await;
    r.later(600).await;
    // `other` is late, `demo` is not: each has its own alert.
    assert_eq!(r.check_job().await["state"], "not_due");
    assert_eq!(r.standing(), ["never_started", "overdue"]);
    // Denied reads cannot make the resumed row late.
    let row = r.check_without("doc.coordinator.tick.counts").await;
    assert_eq!(
        (&row["state"], &row["missing_tick"]),
        (&json!("not_due"), &json!(false))
    );
}

#[tokio::test]
async fn expected_work_triage_pass_belongs_to_the_schedule_that_began_it() {
    async fn rename(r: &Rig, to: &str) {
        r.rules(|rules| {
            rules["triage"]["schedule"] = json!(to);
            rules["expected_work"]["jobs"][0]["schedule"] = json!(to);
            rules["schedules"][to] = rules["schedules"]["triage"].clone();
            rules["schedules"][to]["name"] = json!(to);
        })
        .await;
    }
    let r = Rig::new().await;
    r.expect_daily().await;
    r.play(&mut r.tick("first")).await;
    // The rules name another schedule only while the pass ends.
    rename(&r, "later").await;
    r.end(&r.notes()[0], "clean").await;
    rename(&r, "triage").await;
    assert_eq!(r.check_job().await["state"], "completed");
    rename(&r, "later").await;
    r.later(180).await;
    let row = r.check_job().await;
    assert_eq!(row["state"], "never_started", "{row}");
    assert_eq!(r.standing(), ["missing_tick"]);
}

#[tokio::test]
async fn expected_work_of_another_unit_needs_its_own_pass() {
    let r = Rig::new().await;
    r.counts().await;
    let tick = r.counts_tick("first").await;
    r.save_count("demo", &tick, "passed", 1).await;
    r.later(10).await;
    assert_eq!(r.check_job().await["state"], "completed");
    r.set("unit", json!("tester")).await;
    r.later(170).await;
    assert_eq!(r.check_job().await["state"], "never_started");
    assert_eq!(r.standing(), ["never_started"]);
    // A pass of the unit now expected counts, also for the same tick.
    r.set("unit", json!("coordinator")).await;
    assert_eq!(r.check_job().await["count"], 3);
    assert!(r.standing().is_empty());
}

#[tokio::test]
async fn expected_work_checks_the_times_of_a_daily_pass() {
    for (start, end) in [
        (json!(-5), json!(-1)),
        (json!(7200), json!(7201)),
        (json!(0), json!(7200)),
        (json!("20261399T000000Z"), json!("20261399T000000Z")),
    ] {
        let r = Rig::new().await;
        r.counts().await;
        let tick = r.counts_tick("first").await;
        let at = |v: &Value| match v.as_i64() {
            Some(s) => json!(utc_stamp(tick.env.time + chrono::Duration::seconds(s))),
            None => v.clone(),
        };
        let pass = json!({"repo":"demo","tick":"first","started_at":at(&start),
            "ended":{"at":at(&end),"result":"passed","count":3}});
        let key = "doc.coordinator.pass.counts.demo.first";
        r.ctx.hub.doc_create(key, pass).await.unwrap();
        r.p.clock.advance(chrono::Duration::seconds(10));
        let row = r.check_job().await;
        assert_eq!(row["problem"], "evidence", "{start} {end}");
        assert_eq!(row["state"], "not_due", "{start} {end}");
    }
}

#[tokio::test]
async fn expected_work_finds_a_pass_behind_many_later_ticks() {
    let r = Rig::new().await;
    r.counts().await;
    r.set("grace_seconds", json!(9 * 3600)).await;
    let tick = r.counts_tick("0").await;
    r.save_count("demo", &tick, "passed", 1).await;
    for n in 1..10 {
        r.p.clock.advance(chrono::Duration::hours(1));
        r.counts_tick(&n.to_string()).await;
    }
    assert_eq!(r.check_job().await["state"], "completed");
    assert_eq!(r.alerts(), [] as [Value; 0]);
    r.later(3600).await;
    assert_eq!(r.standing(), ["overdue"]);
}

/// The ticks kept no longer reach back to it.
#[tokio::test]
async fn expected_work_that_began_before_the_kept_ticks_is_overdue() {
    let r = Rig::new().await;
    r.counts().await;
    let tick = r.counts_tick("0").await;
    r.save_count("demo", &tick, "failed", 1).await;
    for n in 1..10 {
        r.p.clock.advance(chrono::Duration::hours(1));
        r.counts_tick(&n.to_string()).await;
    }
    assert_eq!(r.check_job().await["state"], "overdue");
    assert_eq!(r.standing(), ["overdue"]);
}

/// The stop comes after the tick is noted for its pass, and before that is saved.
#[tokio::test]
async fn expected_work_whose_pass_was_not_saved_never_started() {
    let r = Rig::new().await;
    r.expect_daily().await;
    let mut tick = r.tick("first");
    tick.env.time = r.ctx.hub.clock().now();
    inject(&r.p, &mut tick);
    cut(&r, DOC, &tick).await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_job().await["state"], "never_started");
    r.again(&tick).await;
    assert_eq!(r.check_job().await["state"], "overdue");
}

/// The first check comes after both.
#[tokio::test]
async fn expected_work_whose_first_pass_failed_is_overdue_after_a_stop() {
    for retried in [false, true] {
        let r = Rig::new().await;
        r.expect_daily().await;
        r.play(&mut r.tick("first")).await;
        if retried {
            r.end(&r.notes()[0], "failed").await;
            let mut watch = Box::pin(hgl_ai_coordinator::watch_retries(
                r.ctx.hub.clone(),
                Default::default(),
            ));
            assert!(futures::poll!(&mut watch).is_pending());
            r.p.clock.advance(chrono::Duration::minutes(10));
            assert!(futures::poll!(&mut watch).is_pending());
            r.again(&r.retry_wakes().remove(0)).await;
            // The pass has the place of the retry now.
            r.end(&r.notes()[1], "failed").await;
        } else {
            r.end(&r.notes()[0], "quota").await;
        }
        r.p.clock.advance(chrono::Duration::hours(1));
        let mut tick = r.tick("second");
        tick.env.time = r.ctx.hub.clock().now();
        inject(&r.p, &mut tick);
        cut(&r, DOC, &tick).await;
        r.p.clock.advance(chrono::Duration::seconds(180));
        assert_eq!(r.check_job().await["state"], "overdue", "{retried}");
    }
}

#[tokio::test]
async fn expected_work_counts_no_pass_that_new_issues_started() {
    let r = Rig::new().await;
    r.expect_daily().await;
    let mut tick = r.tick("first");
    tick.env.time = r.ctx.hub.clock().now();
    inject(&r.p, &mut tick);
    cut(&r, DOC, &tick).await;
    for number in 1..=3 {
        r.open(number).await;
    }
    assert_eq!(r.notes().len(), 1);
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_job().await["state"], "never_started");
}

#[tokio::test]
async fn expected_work_takes_no_pass_of_a_tick_that_it_never_saw() {
    let r = Rig::new().await;
    r.counts().await;
    r.counts_tick("first").await;
    let pass = json!({"repo":"demo","tick":"unseen","started_at":"20991231T000000Z"});
    let key = "doc.coordinator.pass.counts.demo.unseen";
    r.ctx.hub.doc_create(key, pass).await.unwrap();
    r.later(180).await;
    assert_eq!(r.check_job().await["state"], "never_started");
}

#[tokio::test]
async fn expected_work_keeps_the_tick_of_a_pass_that_cannot_be_read() {
    let r = Rig::new().await;
    r.counts().await;
    let tick = r.counts_tick("0").await;
    // It ends before it starts.
    r.save_count("demo", &tick, "failed", -1).await;
    for n in 1..10 {
        r.p.clock.advance(chrono::Duration::hours(1));
        r.counts_tick(&n.to_string()).await;
    }
    let row = r.check_job().await;
    assert_eq!(row["problem"], "evidence", "{row}");
    let key = "doc.coordinator.pass.counts.demo.0";
    let at = utc_stamp(tick.env.time);
    revise(&r.p, "coordinator", key, |v| v["ended"]["at"] = json!(at)).await;
    assert_eq!(r.check_job().await["state"], "overdue");
}

#[tokio::test]
async fn expected_work_failed_read_keeps_the_last_decision() {
    let r = Rig::new().await;
    r.counts().await;
    let tick = r.counts_tick("first").await;
    r.save_count("demo", &tick, "passed", 1).await;
    r.later(10).await;
    r.p.clock.advance(chrono::Duration::seconds(3590));
    r.counts_tick("second").await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    let ticks = "doc.coordinator.tick.counts";
    let row = r.check_without(ticks).await;
    assert_eq!(
        (&row["state"], &row["missing_tick"]),
        (&json!("not_due"), &json!(false))
    );
    r.later(0).await;
    assert_eq!(r.standing(), ["overdue"]);
    // Denied from here: a late row stays late, until a pause.
    assert_eq!(r.check_without(ticks).await["state"], "overdue");
    for enabled in [false, true] {
        r.rules(|rules| rules["tasks_in_hand"] = json!(if enabled { 3 } else { 0 }))
            .await;
        assert_eq!(r.check_without(ticks).await["state"], "not_due");
    }
    assert_eq!(r.transitions("overdue"), ["open"]);
}

#[tokio::test]
async fn expected_work_is_decided_while_the_queue_cannot_be_read() {
    let r = Rig::new().await;
    r.counts().await;
    r.p.clock.advance(chrono::Duration::seconds(180));
    assert_eq!(r.check_without(POOL).await["state"], "never_started");
    assert_eq!(r.standing(), ["missing_tick"]);
    let tick = r.counts_tick("first").await;
    let key = "doc.coordinator.pass.counts.demo.first";
    for seconds in [0, 181] {
        r.p.clock.advance(chrono::Duration::seconds(seconds));
        r.check_with_faults(&[POOL, key]).await;
    }
    assert_eq!(r.standing(), ["missing_tick", "evidence"]);
    assert_eq!(tick.env.id, "first");
}

#[tokio::test]
async fn expected_work_reports_conflicting_entries_in_any_order() {
    for enabled in [[true, false], [false, true], [false, false]] {
        let r = Rig::new().await;
        r.expect_daily().await;
        r.rules(|rules| {
            let jobs = rules["expected_work"]["jobs"].as_array_mut().unwrap();
            jobs.push(jobs[0].clone());
            for (job, on) in jobs.iter_mut().zip(enabled) {
                job["enabled"] = json!(on);
            }
        })
        .await;
        let row = r.check_job().await;
        assert_eq!(row["problem"], "rule", "{enabled:?}");
        assert_eq!(row["state"], "not_due", "{enabled:?}");
        let checks = dispatch().checks(&r.ctx).await;
        let work = checks.iter().find(|c| c.name == "expected-work").unwrap();
        assert_eq!(work.level, Level::Warn);
        assert_eq!(work.detail, "demo triage not_due (missing or invalid rule)");
        r.later(180).await;
        assert_eq!(r.standing().len(), usize::from(enabled != [false, false]));
    }
}

#[tokio::test]
async fn expected_work_source_and_unit_both_name_the_producer() {
    let r = Rig::new().await;
    r.expect_daily().await;
    r.play(&mut r.tick("first")).await;
    r.end(&r.notes()[0], "clean").await;
    assert_eq!(r.check_job().await["state"], "completed");
    r.rules(|rules| {
        let job = &mut rules["expected_work"]["jobs"][0];
        job["source"] = json!("daily");
        job["unit"] = json!("triage");
    })
    .await;
    r.later(180).await;
    assert_eq!(r.check_job().await["state"], "never_started");
    assert_eq!(r.standing(), ["never_started"]);
}

#[tokio::test]
async fn expected_work_after_a_pause_shows_no_expired_count() {
    let r = Rig::new().await;
    r.counts().await;
    let tick = r.counts_tick("first").await;
    r.save_count("demo", &tick, "passed", 1).await;
    r.later(10).await;
    assert_eq!(r.check_job().await["count"], 3);
    r.later(3770).await;
    assert_eq!(r.check_job().await["state"], "overdue");
    for places in [0, 3] {
        r.rules(|rules| rules["tasks_in_hand"] = json!(places))
            .await;
        r.later(86400 * (1 - places / 3)).await;
        let row = r.check_job().await;
        assert_eq!(row["state"], "not_due", "{row}");
        assert!(row.get("count").is_none(), "{row}");
    }
    assert_eq!(r.standing(), ["missing_tick"]);
}

#[tokio::test]
async fn expected_work_keeps_its_cadence_while_the_queue_cannot_be_read() {
    use futures::StreamExt;
    let r = Rig::new().await;
    r.expect_daily().await;
    r.p.clock.advance(chrono::Duration::seconds(175));
    let mut reports = r.ctx.hub.doc_watch("doc.coordinator.work").await.unwrap();
    let watch = tokio::spawn(hgl_ai_coordinator::expected::watch(
        Monitor::default(),
        Arc::new(r.without(&[POOL])),
        Default::default(),
        Default::default(),
    ));
    let first = reports.next().await.unwrap().unwrap();
    assert_eq!(first.value["jobs"][0]["state"], "not_due");
    // The rules ask for a check every 10 seconds.
    r.p.clock.advance(chrono::Duration::seconds(10));
    r.p.hub.until(|_| !r.alerts().is_empty()).await;
    assert_eq!(r.standing(), ["missing_tick"]);
    watch.abort();
}

#[tokio::test]
async fn a_failed_pass_waits_then_retries_once() {
    let mut r = Rig::new().await;
    r.play(&mut r.tick("first-tick")).await;
    let first = r.notes().remove(0);
    r.end(&first, "failed").await;
    r.play(&mut r.tick("early-tick")).await;

    let mut watch = Box::pin(hgl_ai_coordinator::watch_retries(
        r.ctx.hub.clone(),
        Default::default(),
    ));
    assert!(futures::poll!(&mut watch).is_pending());
    r.p.clock.advance(chrono::Duration::minutes(7));
    assert!(futures::poll!(&mut watch).is_pending());
    assert!(r.retry_wakes().is_empty());
    assert_eq!(r.notes().len(), 1);

    r.p.hub.cut("evt.coordinator.decision", 0);
    r.p.clock.advance(chrono::Duration::minutes(1));
    assert!(futures::poll!(&mut watch).is_pending());
    assert!(r.retry_wakes().is_empty());

    r.p.clock.advance(chrono::Duration::seconds(5));
    assert!(futures::poll!(&mut watch).is_pending());
    let wake = r.retry_wakes().remove(0);
    // Use the actual decision and its EVT place.
    r.again(&wake).await;
    r.again(&wake).await;
    let retry = r.notes().remove(1);
    assert_eq!(retry.body, first.body);
    r.end(&retry, "failed").await;
    r.p.clock.advance(chrono::Duration::minutes(10));
    assert!(futures::poll!(&mut watch).is_pending());
    assert_eq!(r.retry_wakes().len(), 1);
    assert_eq!(r.notes().len(), 2);

    r.play(&mut r.tick("next-hour")).await;
    assert_eq!(r.notes().len(), 3);
    r.published();
}

#[tokio::test]
async fn a_series_reports_once_and_only_a_clean_turn_recovers_it() {
    let mut r = Rig::new().await;
    let mut note = r.tick("unused-note");
    note.env.id = "outside-triage".into();

    let first = r.end(&note, "failed").await;
    note.env.id = "quota-before-notice".into();
    r.end(&note, "quota").await;
    note.env.id = "second-failure".into();
    r.end(&note, "failed").await;
    assert!(r.seat_notices().is_empty());

    note.env.id = "third-failure".into();
    let third = r.end(&note, "prep-failed").await;
    r.again(&third).await;
    assert_eq!(r.seat_notices().len(), 1);
    let opened = r.seat_notices().remove(0);
    assert_eq!(opened.body["state"], "applied");
    assert_eq!(opened.body["rule"], "seat-failures");
    let since = first.body["ended_at"].as_str().unwrap();
    assert_eq!(
        opened.body["reason"],
        format!("triage failed 3 turns since {since}: could not prepare")
    );

    note.env.id = "fourth-failure".into();
    r.end(&note, "failed").await;
    note.env.id = "quota-after-notice".into();
    r.end(&note, "quota").await;
    assert_eq!(r.seat_notices().len(), 1);
    note.env.id = "recovery".into();
    r.end(&note, "clean").await;
    assert_eq!(r.seat_notices().len(), 2);
    let recovered = &r.seat_notices()[1];
    assert_eq!(recovered.body["rule"], "seat-recovered");
    assert_eq!(recovered.env.id, format!("{}-over", opened.env.id));
    assert!(
        recovered.body["reason"]
            .as_str()
            .unwrap()
            .starts_with("triage recovered at ")
    );

    note.env.id = "new-series".into();
    r.end(&note, "failed").await;
    assert_eq!(r.seat_notices().len(), 2);
    r.published();
}

fn ended_without_seat() -> Value {
    example("coordinator/doc.coordinator.triage.v1.examples/ok/another-cause-and-end.json")
}

#[tokio::test]
async fn an_ended_pass_without_a_seat_allows_another_repository_to_start() {
    let r = Rig::with(json!({"repos":["other"],"new_issues":1})).await;
    let ended = ended_without_seat();
    r.ctx.hub.doc_create(DOC, ended.clone()).await.unwrap();
    r.play(&mut r.tick("another-repo")).await;
    assert_eq!(r.ctx.hub.doc_get(DOC).await.unwrap().unwrap().value, ended);
    assert!(
        r.ctx
            .hub
            .doc_get("doc.coordinator.triage.other")
            .await
            .unwrap()
            .unwrap()
            .value["pass"]["to"]
            .is_string()
    );
}

#[tokio::test]
async fn an_unfinished_pass_without_a_seat_names_the_bad_document() {
    let r = Rig::new().await;
    let mut bad = ended_without_seat();
    bad["pass"].as_object_mut().unwrap().remove("ended");
    r.ctx.hub.doc_create(DOC, bad).await.unwrap();
    let mut m = r.issue("demo", 42, "issue-opened");
    inject(&r.p, &mut m);
    let Handled::Stuck(why) = dispatch().handle(&r.ctx, &m).await else {
        panic!("accepted an unfinished pass without a seat");
    };
    assert!(why.contains(DOC) && why.contains("to"), "{why}");
}
