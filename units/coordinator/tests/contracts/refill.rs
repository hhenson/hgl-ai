//! More work from triage while places and allowance stand unused (#6826).
use super::room::{assigned, end, label, roomy};
use super::*;
use hgl_ai_coordinator::{Kept, Refiller, Tuning};
use hgl_ai_kit::{Level, Time, clock::utc_stamp};

const DOC: &str = "doc.coordinator.refill";
const READINGS: [&str; 3] = [
    "claude.000000000000",
    "claude.000000000001",
    "codex.000000000002",
];

fn seconds(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}

fn refiller(notes: Arc<dyn Notes>) -> Refiller {
    Refiller::new(notes, dispatch().landing)
}

/// Ask for work of these repositories, on every account.
pub(super) fn asks(rules: &mut Value, repos: &[&str]) {
    rules["repos"] = json!(repos);
    let seats = rules["seat"].as_array_mut().unwrap();
    seats.push(json!({"name":"triage","role":"triage"}));
    rules["refill"] = json!({"enabled":true,"repos":repos,
        "accounts":["claude-a","claude-b","codex-b"],"window":"week","target_pct":90,
        "least_free":1,"most_tasks":3,"every_seconds":60,
        "labels":["class:complex","risk:ordinary"],"unblock":true});
}

/// Half of each account's week has passed, so 45 % is even.
pub(super) async fn used(p: &Player, pct: f64) {
    let resets = utc_stamp(p.connect("usage").clock().now() + seconds(7 * 86_400 / 2));
    for name in READINGS {
        revise(p, "usage", &format!("doc.usage.account.{name}"), |r| {
            r["buckets"] = json!([{"scope":"all","window":"week","used_pct":pct,
                "resets_at":resets}]);
        })
        .await;
    }
}

struct Rig {
    p: Player,
    unit: UnitToml,
    ctx: Ctx,
    label: Message,
}

impl Rig {
    /// Two places are free, and every account is behind.
    async fn new(repos: &[&str]) -> Self {
        let (p, unit, ctx, label) = setup().await;
        roomy(&p, 2).await;
        revise(&p, "rules", "doc.rules.rules", |r| asks(r, repos)).await;
        used(&p, 10.0).await;
        Self {
            p,
            unit,
            ctx,
            label,
        }
    }

    async fn rules(&self, edit: impl FnOnce(&mut Value)) {
        revise(&self.p, "rules", "doc.rules.rules", edit).await;
    }

    /// One look of a watcher that has just started.
    async fn look(&self) -> Option<Time> {
        let hub = self.ctx.hub.as_ref();
        let look = refiller(Arc::new(Inbox));
        let kept = Kept::default();
        look.check(hub, &kept, Tuning::default()).await.unwrap()
    }

    async fn doc(&self) -> Value {
        let doc = self.ctx.hub.doc_get(DOC).await.unwrap();
        doc.map_or(Value::Null, |d| d.value)
    }

    fn sent(&self, kind: &str) -> Vec<Message> {
        let sent = self.p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        sent.filter(|m| m.env.kind == kind).collect()
    }

    fn notes(&self) -> Vec<Message> {
        self.sent("note.triage")
    }

    /// What the operator was told.
    fn told(&self) -> Vec<String> {
        let sent = self.sent("evt.coordinator.decision").into_iter();
        let sent = sent.filter(|m| m.body["rule"] == "refill-short");
        sent.map(|m| m.body["reason"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn play(&self, m: &mut Message) {
        inject(&self.p, m);
        let done = dispatch().handle(&self.ctx, m).await;
        assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.env.id);
    }

    /// Triage's answer to this note.
    fn answer(&self, note: &Message, released: &[u64], held: Value) -> Message {
        let file = "roles/evt.roles.refilled.v1.examples/ok/nothing-found.json";
        let bytes = serde_json::to_vec(&example(file)).unwrap();
        let mut m = Message::decode(&bytes, Place::new("EVT", 0)).unwrap();
        m.env.id = format!("answer-{}", note.env.id);
        m.env.about = note.env.about.clone();
        m.body["note"] = json!(note.env.id);
        m.body["repo"] = json!(note.env.about.as_ref().unwrap().repo);
        let released = released.iter();
        let released = released.map(|n| json!({"issue":n,"class":"complex","risk":"ordinary"}));
        m.body["released"] = released.collect();
        m.body["held"] = held;
        m
    }

    /// The turn that had this note fails.
    async fn fail(&self, note: &Message) {
        let file = "bridge/evt.bridge.turn.v2.examples/ok/ended.json";
        let bytes = serde_json::to_vec(&example(file)).unwrap();
        let mut m = Message::decode(&bytes, Place::new("EVT", 0)).unwrap();
        m.env.id = format!("end-{}", note.env.id);
        m.env.about = None;
        m.body = example("bridge/doc.bridge.seat.v2.examples/ok/control-distil-end.json")["turns"]
            [0]["body"]
            .clone();
        m.body["seat"]["name"] = json!("triage");
        m.body["role"] = json!("triage");
        m.body["notes"] = json!([{"id":note.env.id,"kind":"triage"}]);
        m.body["outcome"] = json!("failed");
        m.body["phase"] = json!("failed");
        m.body["ending"] = json!({"kind":"crashed","exit":1});
        self.play(&mut m).await;
    }

    async fn health(&self) -> (Level, String) {
        let mut checks = dispatch().checks(&self.ctx).await;
        checks.retain(|c| c.name == "refill");
        let check = checks.pop().unwrap();
        (check.level, check.detail)
    }

    fn published(&mut self) {
        let found = self.p.check_published(&self.unit);
        assert_eq!(found, Vec::<String>::new());
    }
}

#[tokio::test]
async fn free_places_on_accounts_that_are_behind_ask_for_work_once() {
    let mut r = Rig::new(&["demo", "other"]).await;
    let now = utc_stamp(r.ctx.hub.clock().now());
    r.look().await;
    let notes = r.notes();
    assert_eq!(notes.len(), 1);
    let note = &notes[0];
    assert!(note.env.id.starts_with("refill-"), "{}", note.env.id);
    assert_eq!((note.env.v, note.env.to.as_deref()), (2, Some("triage")));
    let about = note.env.about.as_ref().unwrap();
    assert_eq!((about.repo.as_deref(), about.issue), (Some("demo"), None));
    let by_class = json!({"simple":0,"standard":0,"complex":2});
    assert_eq!(
        note.body,
        json!({"cause":"refill","refill":{"tasks":2,"by_class":by_class,
            "labels":["class:complex","risk:ordinary"],"unblock":true,"in_hand":[]}})
    );
    let doc = r.doc().await;
    assert_eq!((&doc["free"], &doc["by_class"]), (&json!(2), &by_class));
    assert_eq!(doc["since"], json!(now));
    for login in ["claude-a", "claude-b", "codex-b"] {
        let pace = json!({"used_pct":10.0,"even_pct":45.0});
        assert_eq!(doc["accounts"][login], pace);
    }
    assert_eq!(
        doc["request"],
        json!({"note":note.env.id,"repo":"demo","tasks":2,"at":now})
    );

    // Another look, also of a new start, neither writes nor asks again.
    let writes = r.p.hub.writes().len();
    r.look().await;
    assert_eq!((r.notes().len(), r.p.hub.writes().len()), (1, writes));
    let (level, said) = r.health().await;
    assert_eq!(level, Level::Ok);
    assert!(said.contains(&note.env.id), "{said}");
    r.published();
}

#[tokio::test]
async fn the_next_repository_follows_an_answer_and_the_operator_is_told_once() {
    let mut r = Rig::new(&["demo", "other"]).await;
    r.rules(|rules| rules["queue_priority"] = json!(["other"]))
        .await;
    r.look().await;
    let since = r.doc().await["since"].clone();
    let first = r.notes().remove(0);
    r.play(&mut r.answer(&first, &[], json!([]))).await;
    let doc = r.doc().await;
    assert_eq!(doc["request"], Value::Null);
    assert_eq!(doc["answers"]["other"]["note"], json!(first.env.id));
    r.look().await;
    let notes = r.notes();
    let repos: Vec<_> = notes
        .iter()
        .map(|m| m.env.about.as_ref().unwrap().repo.as_deref().unwrap())
        .collect();
    assert_eq!(repos, ["other", "demo"]);

    let held = json!([{"issue":14,"by":"owner","reason":"Needs a decision."}]);
    r.play(&mut r.answer(&notes[1], &[], held)).await;
    assert!(r.told().is_empty());
    r.look().await;
    r.look().await;
    let told = r.told();
    assert_eq!((told.len(), r.notes().len()), (1, 2));
    for part in [
        "2 places are free",
        "claude-a has used 10% of its week and 45% is even",
        "#14 needs the owner (Needs a decision.)",
    ] {
        assert!(told[0].contains(part), "{part}: {}", told[0]);
    }

    // They are asked again after a time. The operator hears of it only once the
    // places were filled in between.
    r.p.clock.advance(seconds(60));
    for _ in 0..2 {
        r.look().await;
        let last = r.notes().pop().unwrap();
        r.play(&mut r.answer(&last, &[], json!([]))).await;
    }
    r.look().await;
    assert_eq!((r.told().len(), r.notes().len()), (1, 4));
    assert_eq!(r.doc().await["since"], since);
    r.published();
}

#[tokio::test]
async fn a_released_task_counts_until_its_label_is_seen() {
    let r = Rig::new(&["demo", "other"]).await;
    r.look().await;
    let note = r.notes().remove(0);
    r.play(&mut r.answer(&note, &[5, 6], json!([]))).await;
    r.look().await;
    // Both places are spoken for.
    assert_eq!((r.notes().len(), r.told().len()), (1, 0));
    // The labels never came.
    r.p.clock.advance(seconds(60));
    r.look().await;
    assert_eq!(r.notes().len(), 2);
}

#[tokio::test]
async fn a_failed_turn_is_tried_once_more() {
    let r = Rig::new(&["demo"]).await;
    r.look().await;
    r.fail(&r.notes()[0]).await;
    let next = r.look().await;
    assert_eq!((r.notes().len(), r.told().len()), (1, 0));
    assert!(next.is_some());
    r.p.clock.advance(seconds(600));
    r.look().await;
    let notes = r.notes();
    assert_eq!(notes.len(), 2);
    assert_ne!(notes[0].env.id, notes[1].env.id);
    // The first one's late answer is not that of the second.
    r.play(&mut r.answer(&notes[0], &[], json!([]))).await;
    assert_eq!(r.doc().await["request"]["note"], json!(notes[1].env.id));
    r.fail(&notes[1]).await;
    r.look().await;
    let told = r.told();
    assert_eq!((r.notes().len(), told.len()), (2, 1));
    assert!(told[0].contains("demo: no answer in two turns"), "{told:?}");
}

#[tokio::test]
async fn nothing_is_asked_where_the_rules_or_the_figures_do_not_call_for_it() {
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit, f64, bool); 8] = [
        (
            "off",
            |r| r["refill"]["enabled"] = json!(false),
            10.0,
            false,
        ),
        ("no section", |r| r["refill"] = Value::Null, 10.0, false),
        ("a word", |r| r["refill"] = json!("on"), 10.0, false),
        ("not behind", |_| (), 45.0, true),
        (
            "no such window",
            |r| r["refill"]["window"] = json!("5h"),
            10.0,
            true,
        ),
        (
            "few places",
            |r| r["refill"]["least_free"] = json!(3),
            10.0,
            true,
        ),
        ("frozen", |r| r["freezes"] = json!({"demo":{}}), 10.0, true),
        ("not named", |r| r["repos"] = json!(["other"]), 10.0, false),
    ];
    for (case, edit, pct, written) in cases {
        let r = Rig::new(&["demo"]).await;
        r.rules(edit).await;
        used(&r.p, pct).await;
        r.look().await;
        assert_eq!((r.notes().len(), r.told().len()), (0, 0), "{case}");
        let doc = r.doc().await;
        assert_eq!(doc.is_object(), written, "{case} {doc}");
        assert_eq!(doc.get("since"), None, "{case}");
        let level = r.health().await.0;
        let bad = ["not named", "a word"].contains(&case);
        assert_eq!(level, if bad { Level::Warn } else { Level::Ok }, "{case}");
    }
}

#[tokio::test]
async fn a_week_that_has_been_reset_says_nothing_of_the_pace() {
    let r = Rig::new(&["demo"]).await;
    r.p.clock.advance(seconds(4 * 86_400));
    r.look().await;
    assert!(r.notes().is_empty());
    assert_eq!(r.doc().await["accounts"], json!({}));
}

#[tokio::test]
async fn only_the_answer_of_the_seat_that_was_asked_counts() {
    let r = Rig::new(&["demo", "other"]).await;
    r.look().await;
    let note = r.notes().remove(0);
    let edits: [fn(&mut Message); 4] = [
        |m| m.body["note"] = json!("refill-1"),
        |m| m.body["repo"] = json!("other"),
        |m| m.env.seat = Some("designer".into()),
        |m| m.env.role = Some("designer".into()),
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        let mut m = r.answer(&note, &[], json!([]));
        m.env.id = format!("wrong-{i}");
        edit(&mut m);
        r.play(&mut m).await;
        assert_eq!(r.doc().await["request"]["note"], json!(note.env.id), "{i}");
    }
    // It released more than it was asked for: that is no answer, and the
    // repository is not asked again.
    r.play(&mut r.answer(&note, &[5, 6, 7], json!([]))).await;
    let doc = r.doc().await;
    assert_eq!(
        (&doc["request"], &doc["answers"]),
        (&Value::Null, &json!({}))
    );
    r.look().await;
    let notes = r.notes();
    assert_eq!(notes.len(), 2);
    let about = notes[1].env.about.as_ref().unwrap();
    assert_eq!(about.repo.as_deref(), Some("other"));
}

/// The hub goes away just before a note.
struct Away;
#[async_trait::async_trait]
impl Notes for Away {
    async fn send(&self, _: &dyn Hub, _: &hgl_ai_kit::Seat, _: Draft) -> anyhow::Result<u64> {
        anyhow::bail!("the hub is away")
    }
}

#[tokio::test]
async fn a_restart_sends_the_request_that_was_saved() {
    let r = Rig::new(&["demo"]).await;
    let hub = r.ctx.hub.as_ref();
    let cut = refiller(Arc::new(Away));
    let kept = Kept::default();
    let cut = cut.check(hub, &kept, Tuning::default()).await;
    assert!(cut.is_err());
    let saved = r.doc().await["request"]["note"].clone();
    assert!(saved.is_string() && r.notes().is_empty());
    r.look().await;
    r.look().await;
    let notes = r.notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(json!(notes[0].env.id), saved);
}

#[tokio::test]
async fn a_request_that_is_out_when_it_is_switched_off_is_finished() {
    let r = Rig::new(&["demo"]).await;
    r.look().await;
    let note = r.notes().remove(0);
    r.rules(|rules| rules["refill"] = json!({"enabled":false}))
        .await;
    r.look().await;
    let doc = r.doc().await;
    assert_eq!(doc["request"]["note"], json!(note.env.id));
    assert_eq!((doc.get("since"), &doc["accounts"]), (None, &json!({})));
    r.play(&mut r.answer(&note, &[], json!([]))).await;
    r.look().await;
    assert_eq!(r.doc().await["request"], Value::Null);
    assert_eq!((r.notes().len(), r.told().len()), (1, 0));
}

#[tokio::test]
async fn a_task_at_work_takes_its_place_and_is_named() {
    let r = Rig::new(&["demo"]).await;
    let answering = r.p.answer_requests(&r.unit).await;
    let m = label(&r.p, &r.label, 2, ("demo", 77)).await;
    assert_eq!(dispatch().handle(&r.ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&r.p), [77]);
    r.look().await;
    let notes = r.notes();
    assert_eq!(notes[0].body["refill"]["tasks"], json!(1));
    assert_eq!(
        notes[0].body["refill"]["in_hand"],
        json!([{"issue":77,"pr":null,"files":[],"files_complete":false}])
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn each_time_it_is_switched_on_a_new_round_begins() {
    let mut r = Rig::new(&["demo"]).await;
    r.look().await;
    let section = json!({"enabled":false});
    let on = r.ctx.hub.doc_get("doc.rules.rules").await.unwrap();
    let on = on.unwrap().value["refill"].clone();
    // All within one second. The answer to the first note comes while it is off.
    for n in 1..=3 {
        r.rules(|rules| rules["refill"] = section.clone()).await;
        r.look().await;
        assert_eq!(r.doc().await["answers"], json!({}), "{n}");
        let last = r.notes().pop().unwrap();
        if n == 1 {
            r.play(&mut r.answer(&last, &[], json!([]))).await;
        }
        r.rules(|rules| rules["refill"] = on.clone()).await;
        r.look().await;
        assert_eq!((r.notes().len(), r.told().len()), (n + 1, n - 1), "{n}");
        let last = r.notes().pop().unwrap();
        r.play(&mut r.answer(&last, &[], json!([]))).await;
        r.look().await;
        assert_eq!((r.notes().len(), r.told().len()), (n + 1, n), "{n}");
    }
    r.published();
}

#[tokio::test]
async fn an_answer_after_it_is_switched_on_again_counts_for_the_round() {
    let r = Rig::new(&["demo"]).await;
    r.look().await;
    let on = r.ctx.hub.doc_get("doc.rules.rules").await.unwrap();
    let on = on.unwrap().value["refill"].clone();
    r.rules(|rules| rules["refill"]["enabled"] = json!(false))
        .await;
    r.look().await;
    r.rules(|rules| rules["refill"] = on).await;
    r.look().await;
    let note = r.notes().remove(0);
    r.play(&mut r.answer(&note, &[5, 6], json!([]))).await;
    r.look().await;
    // Both places are spoken for.
    assert_eq!((r.notes().len(), r.told().len()), (1, 0));
}

/// Only the pool has its row then, and the bridge has not cleared its worker.
#[tokio::test]
async fn after_a_start_a_task_that_ended_holds_no_place() {
    let r = Rig::new(&["demo"]).await;
    let answering = r.p.answer_requests(&r.unit).await;
    let done = dispatch().handle(&r.ctx, &r.label).await;
    assert_eq!(done, Handled::Done);
    let bind = r.sent("req.bridge.bind").remove(0).body;
    let worker = &bind["worker"];
    let seat = json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],
        "bindings":[bind]});
    let bridge = r.p.connect("bridge.host-a");
    bridge.doc_create(IMPL_DOC, seat).await.unwrap();
    r.look().await;
    assert_eq!(r.doc().await["free"], json!(1));
    let ended = end(&r.label, 9, false);
    assert_eq!(dispatch().handle(&r.ctx, &ended).await, Handled::Done);
    r.look().await;
    assert_eq!(r.doc().await["free"], json!(2));
    assert!(answering.findings().is_empty());
}

/// The watcher of one run of the unit.
struct Watching(tokio::task::JoinHandle<()>);

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn the_watcher_asks_once_time_alone_puts_an_account_behind() {
    let r = Rig::new(&["demo"]).await;
    used(&r.p, 46.0).await;
    let hub = r.ctx.hub.clone();
    let _watching = Watching(tokio::spawn(async move {
        let refiller = refiller(Arc::new(Inbox));
        match refiller
            .watch(hub, Live::default(), Default::default())
            .await {}
    }));
    let written = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
        let mut own = hub.writes().into_iter().filter(|w| w.name == DOC);
        own.next().is_some()
    };
    r.p.hub.until(written).await;
    assert!(r.notes().is_empty());
    // A percent of the target takes less than two hours of the week.
    r.p.clock.advance(seconds(2 * 3600));
    let asked = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
        let mut sent = hub.stored().into_iter().map(|s| s.decode().unwrap());
        sent.any(|m| m.env.kind == "note.triage")
    };
    r.p.hub.until(asked).await;
    assert_eq!(r.notes().len(), 1);
}
