//! `override step TASK assign`: the operator starts a named task, or gives
//! the worker that a task has one more turn (#3644).
use super::room::{assigned, end, full, full_with};
use super::*;
use hgl_ai_coordinator::{Tuning, step};
use hgl_ai_kit::{
    command,
    way::{Override, WayOutcome},
};

const TURN: &str = "20261218T170000Z-host-a-impl-hgl-ai-2385-1-1";
const WHY: &str = "the builder is back";

pub(super) fn request(id: &str, issue: u64, value: Value) -> Message {
    let e = json!({
        "env":{"id":id,"kind":"req.coordinator.override","v":2,"time":"20261218T170000Z",
            "sender":"operator","until":"20261218T170500Z"},
        "body":{"way":"step","item":{"repo":"hgl-ai","issue":issue},"value":value,"reason":WHY}
    });
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("REQ", 1)).unwrap()
}

pub(super) fn assign() -> Value {
    json!({"step":"assign"})
}

pub(super) async fn take(ctx: &Ctx, m: &Message) -> WayOutcome {
    let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
    dispatch().way(ctx, m, &ov).await
}

pub(super) fn refusal(outcome: WayOutcome) -> String {
    match outcome {
        WayOutcome::Refused(why) => why,
        WayOutcome::Done(done) => panic!("{done:?}"),
    }
}

pub(super) fn set_aside(outcome: WayOutcome) -> Vec<String> {
    match outcome {
        WayOutcome::Done(done) => done.set_aside,
        WayOutcome::Refused(why) => panic!("{why}"),
    }
}

fn sent(p: &Player, kind: &str) -> Vec<Message> {
    let all = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    all.filter(|m| m.env.kind == kind).collect()
}

/// The first task has its worker, whose first note came to an end.
async fn idle() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    {
        let answering = p.answer_requests(&unit).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert!(answering.findings().is_empty());
    }
    written(&p).await;
    let note = &sent(&p, "note.assign")[0];
    over(&p, note).await;
    (p, unit, ctx, m)
}

/// The bridge's document of the last bind.
async fn written(p: &Player) {
    let bind = sent(p, "req.bridge.bind").pop().unwrap().body;
    let mut binding = bind.clone();
    let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
    let doc = json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],
        "bindings":[binding]});
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(IMPL_DOC, doc).await.unwrap();
}

/// The bridge's record of a note whose turn started.
pub(super) async fn over(p: &Player, note: &Message) {
    let doc = json!({"note":note.env.id,"seq":note.place.seq,"seat":note.env.recipient(),
        "end":{"kind":"turn","turn":TURN,"at":"20261218T170000Z"}});
    let key = format!("doc.bridge.note.{}", note.env.id);
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(&key, doc).await.unwrap();
}

#[tokio::test]
async fn a_named_task_starts_ahead_of_the_others_over_a_full_count() {
    let (mut p, unit, ctx, m) = full().await;
    let answering = p.answer_requests(&unit).await;
    let ask = request("ov-1", 66, assign());
    let aside = set_aside(take(&ctx, &ask).await);
    assert_eq!(aside, ["tasks in hand: 1 of 1 (hgl-ai#2385)"]);
    assert_eq!(assigned(&p), [2385, 66]);

    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.body["rule"], "override");
    assert_eq!(decision.body["override"], json!({"request":"ov-1"}));
    assert_eq!(decision.body["binding"]["worker"]["issue"], 66);
    let why = decision.body["reason"].as_str().unwrap();
    assert!(why.contains("tasks in hand: 1 of 1"), "{why}");
    assert!(why.ends_with(&format!("the operator: {WHY}")), "{why}");
    let note = sent(&p, "note.assign").pop().unwrap();
    assert_eq!(note.env.about.unwrap().step, Some(decision.env.id));
    assert_eq!(note.body["class"], "complex");
    assert!(note.body["text"].as_str().unwrap().contains(WHY));

    // The same request again is the same step.
    let before = p.hub.stored().len();
    assert_eq!(set_aside(take(&ctx, &ask).await), aside);
    assert_eq!(p.hub.stored().len(), before);
    // It counts now: the end of the first makes no room for the third.
    let end = end(&m, 9, true);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 66]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// Another task's bind found the bridge of the first choice silent (#4239).
#[tokio::test]
async fn a_step_that_names_no_account_takes_a_host_that_answers() {
    let (p, unit, ctx, m) = full().await;
    let first = end(&m, 9, true);
    let outcome = with_silence(dispatch(), &p, &ctx, &first, "host-a").await;
    assert_eq!(outcome, Handled::Done);
    let waits = sent(&p, "req.bridge.bind").pop().unwrap();
    assert_eq!(waits.body["worker"]["issue"], 77);
    assert_eq!(waits.body["host"], "host-a");

    let answering = p.answer_requests(&unit).await;
    set_aside(take(&ctx, &request("ov-1", 66, assign())).await);
    let bind = sent(&p, "req.bridge.bind").pop().unwrap();
    assert_eq!(bind.body["worker"]["issue"], 66);
    assert_eq!(bind.body["host"], "host-b");
    assert_eq!(assigned(&p), [2385, 66]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn labels_holds_limits_and_the_queue_do_not_stand_against_a_step() {
    let (p, unit, ctx, _) = full_with("hgl-ai").await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["start_labels"] = json!({"hgl-ai":["unit:state"]});
        r["dispatch_hold"]["holds"] = json!([{"id":1,"covers":{"kind":"fleet"},
            "reason":"night","by":"operator","at":"20261218T120000Z"}]);
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(0);
        }
    })
    .await;
    revise(&p, "state", "doc.state.task.hgl-ai.77", |r| {
        r.as_object_mut().unwrap().remove("queue");
    })
    .await;
    let aside = set_aside(take(&ctx, &request("ov-1", 77, assign())).await).join("\n");
    for part in [
        "not in the queue",
        "start_labels",
        "tasks in hand",
        "dispatch hold",
        "account limit",
    ] {
        assert!(aside.contains(part), "{part}: {aside}");
    }
    assert_eq!(assigned(&p), [2385, 77]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_idle_worker_gets_one_more_turn_and_keeps_its_binding() {
    let (mut p, unit, ctx, _) = idle().await;
    let bound = ctx.hub.doc_get(IMPL_DOC).await.unwrap().unwrap();
    let first = sent(&p, "note.assign").pop().unwrap();
    let ask = request("ov-1", 2385, assign());
    assert_eq!(set_aside(take(&ctx, &ask).await), Vec::<String>::new());

    assert_eq!(sent(&p, "req.bridge.bind").len(), 1);
    let now = ctx.hub.doc_get(IMPL_DOC).await.unwrap().unwrap();
    assert_eq!(now.revision, bound.revision);
    let notes = sent(&p, "note.assign");
    let note = notes.last().unwrap();
    assert_eq!(
        (notes.len(), note.env.recipient()),
        (2, first.env.recipient())
    );
    assert!(note.body["text"].as_str().unwrap().contains(WHY));
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.body["worker"], json!(note.env.recipient()));
    assert_eq!(decision.body["note"]["id"], note.env.id);
    assert_eq!(decision.body["note"]["seq"], note.place.seq);
    assert_eq!(decision.body["override"], json!({"request":"ov-1"}));
    assert_eq!(note.env.about.as_ref().unwrap().step, Some(decision.env.id));

    // The same request gives no second note, and another waits for this one.
    assert_eq!(set_aside(take(&ctx, &ask).await), Vec::<String>::new());
    let again = request("ov-2", 2385, assign());
    let why = refusal(take(&ctx, &again).await);
    assert!(why.contains(&note.env.id), "{why}");
    assert_eq!(sent(&p, "note.assign").len(), 2);
    over(&p, note).await;
    let third = request("ov-3", 2385, assign());
    set_aside(take(&ctx, &third).await);
    assert_eq!(sent(&p, "note.assign").len(), 3);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_account_that_is_named_binds_the_worker_again() {
    let (mut p, unit, ctx, _) = idle().await;
    let old = sent(&p, "req.bridge.bind").pop().unwrap().body;
    let answering = p.answer_requests(&unit).await;
    let value = json!({"step":"assign","account":"codex-b"});
    set_aside(take(&ctx, &request("ov-1", 2385, value)).await);
    let bind = sent(&p, "req.bridge.bind").pop().unwrap().body;
    assert_eq!(
        (&bind["number"], &bind["account"]),
        (&json!(2), &json!("codex-b"))
    );
    assert_eq!(bind["model"], "gpt-6.2-sol");
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.env.id, bind["step"]);
    assert_eq!(decision.body["supersedes"], old["step"]);
    assert_eq!(sent(&p, "note.assign").len(), 2);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_step_is_refused_with_what_stands_in_the_way() {
    let (p, _, ctx, m) = idle().await;
    let before = p.hub.stored().len();
    let bridge = async |edit: fn(&mut Value)| revise(&p, "bridge.host-a", IMPL_DOC, edit).await;
    let assigning = request("ov-1", 2385, assign());
    bridge(|d| d["turn"] = json!({"id":TURN})).await;
    let why = refusal(take(&ctx, &assigning).await);
    assert!(why.contains(TURN), "{why}");
    bridge(|d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;

    for (value, part) in [
        (json!({"step":"debug"}), "\"debug\" is not served yet"),
        (
            json!({"step":"assign","to":"impl-2"}),
            "\"to\" is not served yet",
        ),
        (
            json!({"step":"assign","over":true}),
            "--over needs --account",
        ),
        (
            json!({"step":"closed","account":"codex-b"}),
            "\"account\" is not served yet",
        ),
        (
            json!({"step":"assign","carried":"a".repeat(40),"wrote":["gpt"]}),
            "\"carried\" is not served yet",
        ),
        (json!({"step":"assign","model":"m"}), "not an override"),
        (
            json!({"step":"assign","account":"claude-z"}),
            "the mix gives no model for this class on claude-z",
        ),
        (
            json!({"step":"assign","account":"codex-b","model":"other"}),
            "the mix gives no other on codex-b",
        ),
    ] {
        let why = refusal(take(&ctx, &request("ov-2", 2385, value)).await);
        assert!(why.contains(part), "{part}: {why}");
    }
    let mut unblock = request("ov-3", 2385, assign());
    unblock.body["way"] = json!("unblock");
    unblock.body["item"]["at"] = json!(3);
    unblock.body.as_object_mut().unwrap().remove("value");
    let why = refusal(take(&ctx, &unblock).await);
    assert!(why.contains("\"unblock\" is not served yet"), "{why}");
    let mut other = request("ov-4", 2385, assign());
    other.env.sender = "forge".into();
    assert!(refusal(take(&ctx, &other).await).contains("only the operator"));
    let mut older = request("ov-4", 2385, assign());
    older.env.v = 1;
    assert!(refusal(take(&ctx, &older).await).contains("not an override"));
    let why = refusal(take(&ctx, &request("ov-5", 999, assign())).await);
    assert!(why.contains("no such task"), "{why}");

    // Two complexity labels are no class.
    let mut unclear = label_of(&p, &m, 77).await;
    unclear.body["names"] = json!(["ready", "complexity:simple", "complexity:complex"]);
    assert_eq!(dispatch().handle(&ctx, &unclear).await, Handled::Done);
    let why = refusal(take(&ctx, &request("ov-6", 77, assign())).await);
    assert!(why.contains("no class"), "{why}");
    assert_eq!(p.hub.stored().len(), before);

    let ended = end(&m, 9, false);
    assert_eq!(dispatch().handle(&ctx, &ended).await, Handled::Done);
    let why = refusal(take(&ctx, &request("ov-7", 2385, assign())).await);
    assert!(why.contains("the task is over"), "{why}");
}

/// The worker's turn is shown on a host that is gone for good (#4308).
#[tokio::test]
async fn a_worker_on_a_host_that_is_gone_is_bound_on_another_over_its_turn() {
    let (mut p, unit, ctx, _) = idle().await;
    revise(&p, "bridge.host-a", IMPL_DOC, |d| {
        d["turn"] = json!({"id":TURN});
    })
    .await;
    let value = json!({"step":"assign","account":"codex-b"});
    let why = refusal(take(&ctx, &request("ov-1", 2385, value.clone())).await);
    assert!(why.contains(TURN) && why.contains("--over"), "{why}");
    assert_eq!(sent(&p, "note.assign").len(), 1);

    let answering = p.answer_requests(&unit).await;
    let mut over = value;
    over["over"] = json!(true);
    let ask = request("ov-2", 2385, over);
    let aside = set_aside(take(&ctx, &ask).await).join("\n");
    assert!(aside.contains(TURN), "{aside}");
    let bind = sent(&p, "req.bridge.bind").pop().unwrap().body;
    assert_eq!(bind["over"], true);
    assert_eq!(
        (&bind["number"], &bind["host"]),
        (&json!(2), &json!("host-b"))
    );
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.env.id, bind["step"]);
    assert_eq!(
        decision.body["override"],
        json!({"request":"ov-2","over":true})
    );
    assert_eq!(sent(&p, "note.assign").len(), 2);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The merge of the first task's pull request, which the lander never records,
/// keeps its place in N from the tasks that wait (#4308).
#[tokio::test]
async fn a_merge_with_no_record_is_closed_and_the_next_task_starts() {
    let (mut p, unit, ctx, m) = full().await;
    let answering = p.answer_requests(&unit).await;
    let pull = |seq: u64, file: &str, issue: Option<u64>| {
        let e = example(&format!("forge/evt.forge.pr.v1.examples/ok/{file}.json"));
        let e = serde_json::to_vec(&e).unwrap();
        let mut pull = Message::decode(&e, Place::new("EVT", seq)).unwrap();
        let about = pull.env.about.as_mut().unwrap();
        (about.pr, about.issue) = (Some(40), issue);
        about.head = Some("0e9d8c7b6a5f4e3d2c1b0a99887766554433221f".into());
        pull
    };
    let close = |id: &str| request(id, 2385, json!({"step":"closed"}));
    let opened = pull(5, "opened-with-files", Some(2385));
    assert_eq!(dispatch().handle(&ctx, &opened).await, Handled::Done);
    let why = refusal(take(&ctx, &close("ov-1")).await);
    assert!(why.contains("close it first"), "{why}");
    let shut = end(&m, 6, false);
    assert_eq!(dispatch().handle(&ctx, &shut).await, Handled::Done);
    let why = refusal(take(&ctx, &close("ov-2")).await);
    assert!(why.contains("#40 is open"), "{why}");
    let merged = pull(7, "merged", None);
    assert_eq!(dispatch().handle(&ctx, &merged).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(sent(&p, "note.closed").is_empty());

    for _ in 0..2 {
        let aside = set_aside(take(&ctx, &close("ov-3")).await);
        assert_eq!(aside, ["the lander has no record of the merge of #40"]);
        assert_eq!(assigned(&p), [2385, 77]);
        assert_eq!(sent(&p, "note.closed").len(), 1);
    }
    assert!(sent(&p, "note.landed").is_empty());
    let why = refusal(take(&ctx, &close("ov-4")).await);
    assert!(why.contains("the task is over"), "{why}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

async fn label_of(p: &Player, m: &Message, issue: u64) -> Message {
    super::room::label(p, m, 2, ("hgl-ai", issue)).await
}

#[tokio::test]
async fn a_bridge_that_refuses_the_bind_refuses_the_step_and_the_task_waits_on() {
    let (mut p, unit, ctx, m) = full().await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let why = refusal(take(&ctx, &request("ov-1", 77, assign())).await);
    assert_eq!(why, "tree in use");
    assert_eq!(assigned(&p), [2385]);
    drop(answering);
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let _answering = p.answer_requests(&unit).await;
    let end = end(&m, 9, true);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);
}

/// The note does not go out, or goes out and the unit stops at once.
pub(super) struct CutNote(pub(super) bool);
#[async_trait::async_trait]
impl Notes for CutNote {
    async fn send(
        &self,
        hub: &dyn Hub,
        seat: &hgl_ai_kit::Seat,
        note: Draft,
    ) -> anyhow::Result<u64> {
        if self.0 {
            Inbox.send(hub, seat, note).await?;
        }
        Err(hgl_ai_kit::HubError::Unreachable {
            url: "memory".into(),
            reason: "cut at the note".into(),
        }
        .into())
    }
}

/// Stop at each write in turn, then take the same request again.
#[tokio::test]
async fn a_restart_at_any_write_finishes_the_step_once() {
    let once = HostFile::new("step");
    once.set("step_tries = 1");
    for (bound, point, after) in [
        (false, POOL, 0),
        // Between the bind and its decision.
        (false, "evt.coordinator.decision", 0),
        (false, "note", 0),
        (false, "note", 1),
        (false, POOL, 1),
        (false, "doc.coordinator.steps", 0),
        (false, "doc.coordinator.steps", 1),
        (true, "doc.coordinator.steps", 1),
        (true, POOL, 0),
        (true, "note", 0),
        (true, "note", 1),
        (true, "evt.coordinator.decision", 0),
        (true, POOL, 1),
    ] {
        let at = format!("{bound} {point} {after}");
        let (p, unit, ctx, _) = if bound { idle().await } else { full().await };
        let answering = p.answer_requests(&unit).await;
        let issue = if bound { 2385 } else { 66 };
        let count = |kind| sent(&p, kind).len();
        let decided = count("evt.coordinator.decision");
        let binds = count("req.bridge.bind");
        let ask = request("ov-1", issue, assign());
        let mut d = once.start(dispatch());
        if point == "note" {
            d.notes = Arc::new(CutNote(after == 1));
        } else {
            p.hub.cut(point, after);
        }
        let ov: Override = serde_json::from_value(ask.body.clone()).unwrap();
        let why = refusal(d.way(&ctx, &ask, &ov).await);
        assert!(why.contains("no outcome after 1 tries"), "{at}: {why}");
        set_aside(take(&ctx, &ask).await);
        set_aside(take(&ctx, &ask).await);
        assert_eq!(assigned(&p), [2385, issue], "{at}");
        assert_eq!(count("evt.coordinator.decision"), decided + 1, "{at}");
        let steps: std::collections::BTreeSet<_> = sent(&p, "req.bridge.bind")
            .iter()
            .map(|m| m.body["step"].to_string())
            .collect();
        assert_eq!(steps.len(), binds + usize::from(!bound), "{at}");
        assert!(answering.findings().is_empty());
    }
}

/// A request for the second task whose binds get no answer.
async fn unanswered() -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx, _) = full().await;
    let ask = request("ov-1", 66, assign());
    let (outcome, ()) = tokio::join!(take(&ctx, &ask), async {
        for n in 1..=3 {
            // The first bind of the test was answered.
            p.hub
                .until(|_| sent(&p, "req.bridge.bind").len() == n + 1)
                .await;
            let bind = sent(&p, "req.bridge.bind").pop().unwrap();
            p.clock.set(bind.env.until.unwrap());
        }
    });
    let why = refusal(outcome);
    assert!(why.contains("no outcome after 3 tries"), "{why}");
    assert_eq!(assigned(&p), [2385]);
    (p, unit, ctx)
}

#[tokio::test]
async fn the_next_step_for_the_task_finishes_a_bind_with_no_answer() {
    let (p, unit, ctx) = unanswered().await;
    let answering = p.answer_requests(&unit).await;
    let why = refusal(take(&ctx, &request("ov-2", 66, assign())).await);
    assert!(why.contains("is finished now"), "{why}");
    assert_eq!(assigned(&p), [2385, 66]);
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.body["override"], json!({"request":"ov-1"}));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_bind_with_no_answer_is_finished_when_the_bridge_states_it() {
    let (p, unit, ctx) = unanswered().await;
    // The first of them was written after all.
    let mut binding = sent(&p, "req.bridge.bind").pop().unwrap().body;
    let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
    let bridge = p.connect("bridge.host-a");
    let doc = json!({"seat":worker,"repo":"hgl-ai","issue":66,"bindings":[binding]});
    let key = "doc.bridge.seat.worker.impl.hgl-ai.66";
    bridge.doc_create(key, doc).await.unwrap();
    let mut bound = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json");
    bound["body"]["seat"] = worker;
    bound["body"]["task"] = json!({"repo":"hgl-ai","issue":66});
    let bound = Message::decode(&serde_json::to_vec(&bound).unwrap(), Place::new("EVT", 9));
    let answering = p.answer_requests(&unit).await;
    assert_eq!(
        dispatch().handle(&ctx, &bound.unwrap()).await,
        Handled::Done
    );
    assert_eq!(assigned(&p), [2385, 66]);
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.body["override"], json!({"request":"ov-1"}));
    assert!(answering.findings().is_empty());
}

/// The bridge of host-b makes the open bind void, which is the request after
/// `n` others.
pub(super) async fn makes_void(p: &Player, open: &Value, n: usize) {
    let bridge = p.connect("bridge.host-b");
    p.hub.until(|_| sent(p, "req.bridge.bind").len() > n).await;
    let void = sent(p, "req.bridge.bind")[n].clone();
    assert_eq!(void.body["void"], true);
    assert_eq!(void.body["host"], "host-b");
    assert_eq!(void.body["number"], open["number"]);
    let worker = &open["worker"];
    let seat: hgl_ai_kit::Seat = serde_json::from_value(worker.clone()).unwrap();
    let doc = json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],
        "bindings":[],"voided":[open["number"]]});
    let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
    bridge.doc_create(&key, doc).await.unwrap();
    let done = Reply::done().body(&void.env.id);
    bridge.answer(&void, done).await.unwrap();
}

/// The step is refused once the bind is void, also in a later try than the one
/// that made it so, and when the request is given again after a stop (#4435).
#[tokio::test]
async fn a_refusal_names_the_bind_that_was_made_void_before_it() {
    for cut in [None, Some("doc.coordinator.steps")] {
        let (p, _, ctx) = unanswered().await;
        let binds = sent(&p, "req.bridge.bind");
        let open = binds.last().unwrap().body.clone();
        let decided = sent(&p, "evt.coordinator.decision").len();
        if let Some(point) = cut {
            // The first write to it follows the save of the row.
            p.hub.cut(point, 0);
        }
        let value = json!({"step":"assign","account":"codex-b","model":"other","over":true});
        let ask = request("ov-2", 66, value);
        let (outcome, ()) = tokio::join!(take(&ctx, &ask), makes_void(&p, &open, binds.len()));
        let why = refusal(outcome);
        assert!(
            why.contains("the mix gives no other on codex-b"),
            "{cut:?}: {why}"
        );
        let void = format!(
            "already set aside: the open bind {} on host-a, whose bridge does not answer: its \
             number is void",
            open["number"]
        );
        assert!(why.ends_with(&void), "{cut:?}: {why}");
        // The kit gives a request with no record to a new process: only the
        // row can tell it of the bind.
        assert_eq!(refusal(take(&ctx, &ask).await), why, "{cut:?}");
        // It is told to no other request.
        let mut other = ask.clone();
        other.env.id = "ov-3".into();
        let theirs = refusal(take(&ctx, &other).await);
        assert!(!theirs.contains("already set aside"), "{cut:?}: {theirs}");
        // Nothing was bound, and no decision says that it was.
        assert_eq!(sent(&p, "req.bridge.bind").len(), binds.len() + 1);
        assert_eq!(sent(&p, "evt.coordinator.decision").len(), decided);
        assert_eq!(assigned(&p), [2385]);
    }
}

/// Host B makes A's open bind void and answers the replacement request.
async fn takeover(p: &Player, ctx: &Ctx, reply: Reply) -> (Message, WayOutcome) {
    let open = sent(p, "req.bridge.bind").pop().unwrap().body;
    assert_eq!(open["host"], "host-a");
    let n = sent(p, "req.bridge.bind").len();
    let value = json!({"step":"assign","account":"codex-b","over":true});
    let ask = request("ov-2", 66, value);
    let bridge = p.connect("bridge.host-b");
    let (outcome, ()) = tokio::join!(take(ctx, &ask), async {
        makes_void(p, &open, n).await;
        p.hub
            .until(|_| sent(p, "req.bridge.bind").len() > n + 1)
            .await;
        let bind = sent(p, "req.bridge.bind")[n + 1].clone();
        assert_eq!(bind.body["host"], "host-b");
        assert_eq!(bind.body["number"], 2);
        assert_eq!(bind.body["over"], true);
        bridge
            .answer(&bind, reply.body(&bind.env.id))
            .await
            .unwrap();
    });
    (ask, outcome)
}

/// The host of an open bind is gone for good. The bridge of another makes its
/// number void, and the worker is bound there (#4308).
#[tokio::test]
async fn a_bind_with_no_answer_is_made_void_by_the_host_that_takes_over() {
    let (mut p, unit, ctx) = unanswered().await;
    let (_, outcome) = takeover(&p, &ctx, Reply::done()).await;
    let aside = set_aside(outcome).join("\n");
    assert!(aside.contains("its number is void"), "{aside}");
    assert_eq!(assigned(&p), [2385, 66]);
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(
        decision.body["override"],
        json!({"request":"ov-2","over":true})
    );
    assert_eq!(open_steps(&ctx).await.0, hgl_ai_kit::Level::Ok);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_refused_takeover_still_names_the_void_after_reopening() {
    let (p, unit, ctx) = unanswered().await;
    let (ask, outcome) = takeover(&p, &ctx, Reply::refused("tree in use")).await;
    let why = refusal(outcome);
    assert_eq!(
        why,
        "tree in use; already set aside: the open bind 1 on host-a, \
        whose bridge does not answer: its number is void"
    );
    let before = bind_requests(&p).len();
    let ready = p.answer_requests(&unit).await;
    // The kit has not recorded ov-2 yet. Close and reopen the issue
    // before it gives the same request to a new process.
    let m = Message::decode(
        &serde_json::to_vec(&*LABELLED).unwrap(),
        Place::new("EVT", 1),
    )
    .unwrap();
    let mut closed = end(&m, 20, false);
    closed.body["number"] = json!(66);
    let mut opened = end(&m, 21, false);
    opened.body = json!({"kind":"issue-opened","number":66});
    for event in [&closed, &opened] {
        assert_eq!(dispatch().handle(&ctx, event).await, Handled::Done);
    }
    // Offering the room to task 77 can move 66 out of the pool.
    let row = row::of(&ctx, "hgl-ai", 66).await;
    assert_eq!(row["task"]["issue"], 66);
    assert_eq!(row["closing"]["started"], opened.place.seq);
    assert!(row.get("voided").is_none());
    assert_eq!(refusal(take(&ctx, &ask).await), why);
    assert_eq!(bind_requests(&p).len(), before);
    assert_eq!(assigned(&p), [2385]);
    assert!(ready.findings().is_empty());
}

pub(super) const RETRY: chrono::Duration = chrono::Duration::seconds(300);

/// The wakes of open steps, once the coordinator's watch has published this
/// many.
pub(super) async fn watched(p: &Player, ctx: &Ctx, n: usize) -> Vec<Message> {
    let again = || {
        let mut found = sent(p, "evt.coordinator.decision");
        found.retain(|m| m.body["rule"] == "step-again");
        found
    };
    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    p.hub.until(|_| again().len() >= n).await;
    watch.abort();
    again()
}

async fn open_steps(ctx: &Ctx) -> (hgl_ai_kit::Level, String) {
    let mut checks = dispatch().checks(ctx).await;
    checks.retain(|c| c.name == "open-steps");
    let check = checks.pop().unwrap();
    (check.level, check.detail)
}

/// Nothing else happens on the hub: no event of the task, no other end.
#[tokio::test]
async fn a_bind_with_no_answer_is_tried_again_by_the_timer_and_shown_until_then() {
    use hgl_ai_kit::Level;
    let (p, unit, ctx) = unanswered().await;
    let (level, detail) = open_steps(&ctx).await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("1 waiting"), "{detail}");

    // Still nobody: the event is done, so nothing else is held up.
    p.clock.advance(RETRY);
    let first = watched(&p, &ctx, 1).await.remove(0);
    let binds = sent(&p, "req.bridge.bind").len();
    let d = dispatch();
    let (end, ()) = tokio::join!(d.handle(&ctx, &first), async {
        p.hub
            .until(|_| sent(&p, "req.bridge.bind").len() > binds)
            .await;
        p.clock.advance(chrono::Duration::seconds(30));
    });
    assert_eq!(end, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert_eq!(open_steps(&ctx).await.0, Level::Warn);

    let answering = p.answer_requests(&unit).await;
    p.clock.advance(RETRY);
    let second = watched(&p, &ctx, 2).await.remove(1);
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [2385, 66]);
    assert_eq!(open_steps(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_late_refusal_is_told_and_frees_the_place_for_the_others() {
    for cut in [false, true] {
        late_refusal(cut).await;
    }
}

/// With `cut`, the unit stops before the refusal is on record.
async fn late_refusal(cut: bool) {
    let (mut p, unit, ctx) = unanswered().await;
    // The step holds the second place.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(2);
    })
    .await;
    // The bridge had none of its binds, and made the number void.
    let bind = sent(&p, "req.bridge.bind").pop().unwrap().body;
    let doc = json!({"seat":bind["worker"],"repo":"hgl-ai","issue":66,"bindings":[],
        "voided":[bind["number"]]});
    let bridge = p.connect("bridge.host-a");
    let key = "doc.bridge.seat.worker.impl.hgl-ai.66";
    bridge.doc_create(key, doc).await.unwrap();
    let refused = Reply::refused("tree in use");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
    let _answering = p.answer_requests(&unit).await;
    p.clock.advance(RETRY);
    let again = watched(&p, &ctx, 1).await.remove(0);
    if cut {
        p.hub.cut("evt.coordinator.decision", 0);
        let first = dispatch().handle(&ctx, &again).await;
        assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
    }
    assert_eq!(dispatch().handle(&ctx, &again).await, Handled::Done);
    let mut told = sent(&p, "evt.coordinator.decision");
    told.retain(|m| m.body["reason"] == "bind refused: tree in use");
    assert_eq!(told[0].body["rule"], "queue-assign");
    assert_eq!(told[1].body["rule"], "queue-bind-refused");
    let told: Vec<_> = told.iter().map(|m| m.env.about.as_ref()).collect();
    let told: Vec<_> = told.iter().map(|a| a.unwrap().issue.unwrap()).collect();
    // The step's own task, then the first of those that wait.
    assert_eq!(told[..2], [66, 77]);
    assert_eq!(open_steps(&ctx).await.0, hgl_ai_kit::Level::Ok);
}

#[tokio::test]
async fn a_hold_and_the_label_that_keeps_an_issue_out_are_named() {
    let (p, _, ctx, _) = idle().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([{"id":1,"covers":{"kind":"fleet"},
            "reason":"night","by":"operator","at":"20261218T120000Z"}]);
    })
    .await;
    let aside = set_aside(take(&ctx, &request("ov-1", 2385, assign())).await);
    assert_eq!(aside, ["dispatch hold: the note waits until it ends"]);
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    let why = decision.body["reason"].as_str().unwrap();
    assert!(why.contains("the note waits until it ends"), "{why}");

    // State leaves the first out of the queue, and keeps the second in it.
    for (name, queued, why) in [
        (
            "needs-owner",
            false,
            "it is not in the queue: its label needs-owner",
        ),
        (
            "bundled",
            true,
            "its label bundled: its bundle is assigned instead",
        ),
    ] {
        let (p, unit, ctx, m) = full().await;
        let answering = p.answer_requests(&unit).await;
        let mut out = m.clone();
        out.place.seq = 8;
        out.env.id = "labelled-66-again".into();
        out.body["number"] = json!(66);
        let names = out.body["names"].as_array_mut().unwrap();
        names.push(json!(name));
        revise(&p, "state", "doc.state.task.hgl-ai.66", |r| {
            if !queued {
                r.as_object_mut().unwrap().remove("queue");
            }
            assert_eq!(r["queue"].is_object(), queued);
            r["folded"] = json!({"place":8,"id":"labelled-66-again"});
        })
        .await;
        assert_eq!(dispatch().handle(&ctx, &out).await, Handled::Done);
        let aside = set_aside(take(&ctx, &request("ov-1", 66, assign())).await);
        assert_eq!(aside[0], why);
        assert!(answering.findings().is_empty());
    }
}

struct Asks(Arc<dyn Hub>, tokio::runtime::Handle, Tuning);

impl command::Command for Asks {
    fn unit(&self) -> &str {
        "coordinator"
    }
    fn version(&self) -> &str {
        "test"
    }
    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        let asked = step::asked(ctx)?.expect("a step");
        self.1.block_on(step::send(self.0.as_ref(), asked, &self.2))
    }
}

/// The command and the service, with the kit's own answer to the same
/// request asked twice.
#[tokio::test]
async fn the_command_asks_once_for_one_id_and_says_what_came_of_it() {
    let (p, unit, ctx, _) = full().await;
    let answering = p.answer_requests(&unit).await;
    let now = ctx.hub.clock().now();
    let d = dispatch();
    let kept = d.kept.clone();
    let service = Service::new("coordinator", "v1", ctx.hub.clone());
    let running = d.start(service.boot(now, None).started(now));
    let running = running.await.unwrap();
    let hub = p.connect("operator");
    let ask = async |args: &str| {
        let args: Vec<String> = args.split(' ').map(str::to_owned).collect();
        let tuning = Tuning {
            override_request_seconds: 40,
            ..Tuning::default()
        };
        let cmd = Asks(hub.clone(), tokio::runtime::Handle::current(), tuning);
        let run = move || {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = command::run(&cmd, &args, &mut std::io::empty(), &mut out, &mut err);
            let text = |b| String::from_utf8(b).unwrap();
            (code, text(out) + &text(err))
        };
        tokio::task::spawn_blocking(run).await.unwrap()
    };
    let step = "coordinator override step hgl-ai#66 assign --reason now --id ov-1";
    let aside = "  set aside: tasks in hand: 1 of 1 (hgl-ai#2385)\n";
    assert_eq!(ask(step).await, (0, format!("done ov-1\n{aside}")));
    // The repeated answer carries the list, so its record need not be readable.
    p.hub.reads("operator", &["doc.rules.>".into()]);
    assert_eq!(ask(step).await, (0, format!("done before ov-1\n{aside}")));
    assert!(p.hub.refused_reads().is_empty());
    assert_eq!(assigned(&p), [2385, 66]);
    let (code, said) =
        ask("override step hgl-ai#999 assign --reason now --id ov-2 --wait 50").await;
    assert_eq!(code, 1);
    assert!(
        said.contains("refused ov-2: state has no such task"),
        "{said}"
    );
    // The host file's wait, and the one that is given.
    let stored = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let asked: Vec<_> = stored
        .filter(|m| ["ov-1", "ov-2"].contains(&m.env.id.as_str()))
        .filter(|m| m.env.kind == "req.coordinator.override")
        .map(|m| (m.env.until.unwrap() - m.env.time).num_seconds())
        .collect();
    assert_eq!((asked.first(), asked.last()), (Some(&40), Some(&50)));
    // The live rules go over the host file, and `--wait` over both.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"] = json!({"override_request_seconds": 90});
    })
    .await;
    for (id, given, seconds) in [("ov-7", "", 90), ("ov-8", " --wait 50", 50)] {
        let (code, said) = ask(&format!(
            "override step hgl-ai#999 assign --reason now --id {id}{given}"
        ))
        .await;
        assert_eq!(code, 1, "{said}");
        let mut stored = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        let m = stored
            .find(|m| m.env.id == id && m.env.kind == "req.coordinator.override")
            .unwrap();
        assert_eq!((m.env.until.unwrap() - m.env.time).num_seconds(), seconds);
    }
    let head = "0123456789abcdef0123456789abcdef01234567";
    let review = format!("override step hgl-ai#999 review --pr 3 --head {head} --reason now");
    let (code, said) = ask(&format!("{review} --id ov-3")).await;
    assert_eq!(code, 1);
    assert!(
        said.contains("refused ov-3: state has no such task"),
        "{said}"
    );

    let read = format!("override step hgl-ai#999 read --pr 3 --head {head} --reason now");
    let (code, said) = ask(&format!("{read} --id ov-read")).await;
    assert_eq!(code, 1);
    assert!(
        said.contains("refused ov-read: state has no such task"),
        "{said}"
    );
    let sent = sent(&p, "req.coordinator.override");
    let read = sent.iter().find(|m| m.env.id == "ov-read").unwrap();
    assert_eq!(read.env.v, 4);
    assert_eq!(read.body["value"]["step"], "read");
    assert_eq!(read.body["item"]["pr"], 3);
    assert_eq!(read.body["item"]["head"], head);

    let (code, said) = ask("override step hgl-ai#77 closed --reason now --id ov-4").await;
    assert_eq!(code, 1);
    assert!(said.contains("close it first"), "{said}");

    // The kit judges these two: nothing holds the unit up here.
    for (way, id) in [("skip", "ov-5"), ("unskip", "ov-6")] {
        let (code, said) = ask(&format!("override {way} event-1 --reason now --id {id}")).await;
        assert_eq!(code, 1, "{said}");
        assert!(said.contains(&format!("refused {id}: ")), "{said}");
    }

    let before = p.hub.stored().len();
    for (option, limit) in [("reason", 4096), ("thread", 128)] {
        let text = "é".repeat(limit + 1);
        let args = format!("override step hgl-ai#66 read --pr 3 --head {head} --{option} {text}");
        let args = if option == "thread" {
            format!("{args} --reason now")
        } else {
            args
        };
        let (code, said) = ask(&args).await;
        assert_eq!(code, 2, "{said}");
        assert!(said.contains(&format!("read --{option}")), "{said}");
        assert!(said.contains(&limit.to_string()), "{said}");
    }
    let on_an_account = format!("{review} --account codex-b");
    for args in [
        on_an_account.as_str(),
        "override step hgl-ai#66 review --reason r",
        "override step hgl-ai#66 read --reason r",
        "override step hgl-ai#66 read --pr 3 --head abc --reason r",
        "override step hgl-ai#66 review --pr 3 --head abc --reason r",
        "override step hgl-ai#66 assign --pr 3 --reason r",
        "override",
        "override unblock hgl-ai#66 --at 3 --reason r",
        "override step hgl-ai#66 debug --reason r",
        "override step hgl-ai assign --reason r",
        "override step hgl-ai#66 assign",
        "override step hgl-ai#66 assign --reason r --over",
        "override step hgl-ai#66 assign --over --account codex-b --over --reason r",
        "override step hgl-ai#66 closed",
        "override skip event-1",
        "override skip event-1 --reason r --reason s",
        "override skip --reason r",
        "override step hgl-ai#66 closed --reason r --account codex-b",
        "override step hgl-ai#66 closed --reason r --over",
        "override step hgl-ai#66 assign --reason r --model m",
        "override step hgl-ai#66 assign --reason r --wait 0",
        "override step hgl-ai#66 assign --reason r --reason s",
    ] {
        let (code, said) = ask(args).await;
        assert_eq!(code, 2, "{args}: {said}");
        assert!(
            said.contains("usage: hgl-ai coordinator override step"),
            "{said}"
        );
    }
    assert_eq!(p.hub.stored().len(), before);
    assert!(answering.findings().is_empty());
    running.stop().await.unwrap();
    assert_touch_clean(&kept);
}

/// The first task's worker, with the note that no turn has taken yet.
async fn unread() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    {
        let answering = p.answer_requests(&unit).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert!(answering.findings().is_empty());
    }
    written(&p).await;
    // The example holds claude-b, and codex-b alone gives the last review. Without
    // the hold claude-b has room.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([]);
    })
    .await;
    let note = sent(&p, "note.assign").pop().unwrap();
    (p, unit, ctx, note)
}

/// The bridge writes the last bind, as in [`written`], after the one before.
async fn rebound(p: &Player) {
    let mut binding = sent(p, "req.bridge.bind").pop().unwrap().body;
    binding.as_object_mut().unwrap().remove("worker");
    revise(p, "bridge.host-a", IMPL_DOC, |d| {
        d["bindings"].as_array_mut().unwrap().push(binding);
    })
    .await;
}

/// This account's window is full, and ends so many minutes from now.
pub(super) async fn full_for(p: &Player, ctx: &Ctx, login: &str, minutes: i64) {
    let end = ctx.hub.clock().now() + chrono::Duration::minutes(minutes);
    let end = hgl_ai_kit::clock::utc_stamp(end);
    for key in ctx.hub.doc_keys("doc.usage.account.").await.unwrap() {
        let doc = ctx.hub.doc_get(&key).await.unwrap().unwrap();
        if doc.value["login"] == login {
            let spent = json!([{"scope":"all","window":"5h","used_pct":100,"resets_at":end}]);
            return revise(p, "usage", &key, |r| r["buckets"] = spent).await;
        }
    }
    panic!("no reading of {login}");
}

/// The bridge says that the allowance of this implementor's account is spent.
pub(super) fn limited(seq: u64, repo: &str, issue: u64, account: &str) -> Message {
    let mut e = example("bridge/evt.bridge.seat.v1.examples/ok/idle.json");
    e["env"]["id"] = json!(format!("limited-{seq}"));
    e["body"]["seat"]["repo"] = json!(repo);
    e["body"]["seat"]["issue"] = json!(issue);
    e["body"]["task"] = json!({"repo":repo,"issue":issue});
    e["body"]["account"] = json!(account);
    e["body"]["state"] = json!("limited");
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("EVT", seq)).unwrap()
}

#[tokio::test]
async fn a_note_that_waits_goes_with_the_worker_to_the_named_account() {
    for over in [false, true] {
        let (mut p, unit, ctx, note) = unread().await;
        let old = sent(&p, "req.bridge.bind").pop().unwrap().body;
        let answering = p.answer_requests(&unit).await;
        // Without an account it is still in the way.
        let why = refusal(take(&ctx, &request("ov-1", 2385, assign())).await);
        assert!(why.contains(&note.env.id), "{why}");

        let mut value = json!({"step":"assign","account":"codex-b"});
        if over {
            value["over"] = json!(true);
        }
        let ask = request("ov-2", 2385, value);
        for _ in 0..2 {
            set_aside(take(&ctx, &ask).await);
            let binds = sent(&p, "req.bridge.bind");
            assert_eq!(binds.len(), 2);
            assert_eq!(binds[1].body["number"], 2);
            assert_eq!(binds[1].body["account"], "codex-b");
            // The bridge there gives the same note.
            assert_eq!(sent(&p, "note.assign").len(), 1);
        }
        let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
        assert_eq!(decision.body["rule"], "override");
        assert_eq!(decision.body["supersedes"], old["step"]);
        let why = decision.body["reason"].as_str().unwrap();
        assert!(why.contains(&note.env.id) && why.contains(WHY), "{why}");

        // It is the worker's last note still.
        rebound(&p).await;
        let why = refusal(take(&ctx, &request("ov-3", 2385, assign())).await);
        assert!(why.contains(&note.env.id), "{why}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_worker_whose_note_would_wait_long_goes_to_an_account_with_room() {
    let (mut p, unit, ctx, note) = unread().await;
    let old = sent(&p, "req.bridge.bind").pop().unwrap().body;
    assert_eq!(old["account"], "claude-a");
    let answering = p.answer_requests(&unit).await;
    let says = async |seq| {
        let m = limited(seq, "hgl-ai", 2385, "claude-a");
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        sent(&p, "req.bridge.bind").len()
    };
    // The setting is half an hour.
    full_for(&p, &ctx, "claude-a", 30).await;
    assert_eq!(says(50).await, 1);
    full_for(&p, &ctx, "claude-a", 31).await;
    for _ in 0..2 {
        assert_eq!(says(51).await, 2);
    }
    let bind = sent(&p, "req.bridge.bind").pop().unwrap().body;
    assert_eq!(bind["number"], 2);
    assert_eq!(bind["account"], "claude-b");
    let decision = sent(&p, "evt.coordinator.decision").pop().unwrap();
    assert_eq!(decision.env.id, bind["step"]);
    assert_eq!(decision.body["rule"], "account-wait");
    assert_eq!(decision.body["action"], "assign");
    assert_eq!(decision.body["supersedes"], old["step"]);
    let why = decision.body["reason"].as_str().unwrap();
    assert!(why.contains(&note.env.id), "{why}");
    assert!(why.contains("waits for claude-a"), "{why}");
    // The same note, and no other.
    assert_eq!(sent(&p, "note.assign").len(), 1);
    // A late statement of the first account changes nothing.
    rebound(&p).await;
    assert_eq!(says(52).await, 2);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_worker_stays_with_nothing_to_do_or_in_a_turn_or_with_no_room_elsewhere() {
    for case in ["idle", "turn", "full"] {
        let (p, unit, ctx, note) = unread().await;
        let answering = p.answer_requests(&unit).await;
        full_for(&p, &ctx, "claude-a", 480).await;
        match case {
            "idle" => over(&p, &note).await,
            "turn" => {
                revise(&p, "bridge.host-a", IMPL_DOC, |d| {
                    d["turn"] = json!({"id":TURN});
                })
                .await;
            }
            _ => {
                for login in ["claude-b", "codex-b"] {
                    full_for(&p, &ctx, login, 480).await;
                }
            }
        }
        let decided = sent(&p, "evt.coordinator.decision").len();
        let m = limited(50, "hgl-ai", 2385, "claude-a");
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done, "{case}");
        assert_eq!(sent(&p, "req.bridge.bind").len(), 1, "{case}");
        let now = sent(&p, "evt.coordinator.decision").len();
        assert_eq!(now, decided, "{case}");
        assert!(answering.findings().is_empty());
    }
}

/// The worker keeps its binding, and the next statement tries again.
#[tokio::test]
async fn a_refused_move_is_on_record_and_tried_again() {
    let (mut p, unit, ctx, _) = unread().await;
    full_for(&p, &ctx, "claude-a", 480).await;
    let refused = Reply::refused("tree in use");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
    let answering = p.answer_requests(&unit).await;
    for (seq, binds) in [(50, 2), (51, 3)] {
        let m = limited(seq, "hgl-ai", 2385, "claude-a");
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(sent(&p, "req.bridge.bind").len(), binds);
        let last = sent(&p, "evt.coordinator.decision").pop().unwrap();
        assert_eq!(last.body["action"], "park");
        assert_eq!(last.body["reason"], "bind refused: tree in use");
    }
    assert_eq!(sent(&p, "note.assign").len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_move_that_got_no_answer_is_tried_again_at_its_time() {
    let (mut p, unit, ctx, _) = unread().await;
    full_for(&p, &ctx, "claude-a", 480).await;
    for seq in [50, 51] {
        let m = limited(seq, "hgl-ai", 2385, "claude-a");
        let done = with_silence(dispatch(), &p, &ctx, &m, "host-a").await;
        assert_eq!(done, Handled::Done);
        assert_eq!(sent(&p, "req.bridge.bind").len(), 2);
    }
    p.clock.advance(RETRY);
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
    let binds = sent(&p, "req.bridge.bind");
    assert_eq!(binds.len(), 3);
    assert_eq!(binds[2].body, binds[1].body);
    let mut moved = sent(&p, "evt.coordinator.decision");
    moved.retain(|m| m.body["rule"] == "account-wait");
    assert_eq!(moved.len(), 1);
    assert_eq!(sent(&p, "note.assign").len(), 1);
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_failed_assignment_note_on_the_timer_is_not_an_unanswered_bind() {
    use hgl_ai_kit::Level;
    let (p, unit, ctx) = unanswered().await;
    let answering = p.answer_requests(&unit).await;
    struct DeliveryFailure;
    #[async_trait::async_trait]
    impl Notes for DeliveryFailure {
        async fn send(
            &self,
            _: &dyn Hub,
            _: &hgl_ai_kit::Seat,
            note: Draft,
        ) -> anyhow::Result<u64> {
            assert_eq!(note.kind, "note.assign");
            let padding = "x".repeat(hgl_ai_coordinator::Tuning::default().step_reason_bytes);
            anyhow::bail!("note delivery failed token=sekrit-0123456789\n{padding}")
        }
    }
    let mut d = dispatch();
    d.notes = Arc::new(DeliveryFailure);
    p.clock.advance(RETRY);
    let first = watched(&p, &ctx, 1).await.remove(0);
    assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
    let (level, detail) = open_steps(&ctx).await;
    let steps = ctx
        .hub
        .doc_get("doc.coordinator.steps")
        .await
        .unwrap()
        .unwrap();
    p.clock.advance(RETRY);
    let second = watched(&p, &ctx, 2).await.remove(1);
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 66]);
    assert_eq!(open_steps(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
    assert_eq!(level, Level::Warn);
    assert_eq!(steps.value["asks"][0]["unanswered"], false, "{detail}");
    let reason = steps.value["asks"][0]["reason"].as_str().unwrap();
    assert!(reason.len() <= hgl_ai_coordinator::Tuning::default().step_reason_bytes);
    assert!(!reason.contains("sekrit") && !reason.contains('\n'));
    assert!(
        detail.contains("hgl-ai#66") && detail.contains("note"),
        "{detail}"
    );
    assert!(
        !detail.contains("sekrit") && !detail.contains("no answer"),
        "{detail}"
    );
}

#[tokio::test]
async fn no_outcome_updates_step_wait_immediately() {
    use hgl_ai_kit::{
        Clock,
        wait::{Debtor, Then},
    };
    // Unanswered binds -> `no_outcome` sets `unanswered = true` and syncs `owed_by = bridge`.
    let (p, _unit, ctx) = unanswered().await;
    assert_tasks_covered(&ctx).await;
    let w = crate::waiting::wait_of(&ctx, "hgl-ai", 66).await.unwrap();
    assert_eq!(w.on, "step");
    assert_eq!(w.then, Then::Retry);
    assert_eq!(
        w.owed_by,
        Debtor::Unit {
            name: "bridge".into(),
            host: None,
        }
    );
    assert!(w.until > p.clock.now());

    // Non-unanswered failure -> `no_outcome` sets `reason` and syncs `says` + `owed_by = coordinator`.
    let (p, unit, ctx, _) = full().await;
    let _answering = p.answer_requests(&unit).await;
    struct DeliveryFailure;
    #[async_trait::async_trait]
    impl Notes for DeliveryFailure {
        async fn send(&self, _: &dyn Hub, _: &hgl_ai_kit::Seat, _: Draft) -> anyhow::Result<u64> {
            anyhow::bail!("note delivery failed during step")
        }
    }
    let mut d = dispatch();
    d.notes = Arc::new(DeliveryFailure);
    let ask = request("ov-fail", 66, assign());
    let ov: Override = serde_json::from_value(ask.body.clone()).unwrap();
    let why = refusal(d.way(&ctx, &ask, &ov).await);
    assert!(why.contains("no outcome after 3 tries"), "{why}");
    assert_tasks_covered(&ctx).await;
    let w = crate::waiting::wait_of(&ctx, "hgl-ai", 66).await.unwrap();
    assert_eq!(w.on, "step");
    assert_eq!(w.then, Then::Retry);
    assert_eq!(
        w.owed_by,
        Debtor::Unit {
            name: "coordinator".into(),
            host: None,
        }
    );
    assert!(
        w.says.contains("note delivery failed during step"),
        "{}",
        w.says
    );
    assert!(w.until > p.clock.now());
}
