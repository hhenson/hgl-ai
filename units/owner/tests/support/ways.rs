//! The way out `close`: from each stalled state to the work going on.

use futures::StreamExt as _;
use hgl_ai_kit::Revision;

use super::{
    gate::{Gate, leftovers, of},
    *,
};

const WRITE: &str = "req.forge.write";

fn task(id: &str, title: &str) -> Value {
    json!({ "id": id, "act": "task", "sentence": "File a task.",
        "request": { "kind": WRITE, "body": { "op": "create_issue", "key": "k",
            "first_attempt": "2036-01-01T00:00:00Z", "repo": "demo", "title": title,
            "body": "It is gone after a restart." } } })
}

impl Fleet {
    async fn closes(&self, id: &str, thread: &str) -> Reply {
        let body = json!({ "way": "close", "item": { "id": thread }, "reason": "it waits" });
        self.request("operator", "req.owner.override", id, body)
            .await
    }

    /// Something wrote `change` into the document `name`.
    async fn breaks(&self, name: &str, change: Value) {
        let hub = self.owner();
        let doc = hub.doc_get(name).await.unwrap().unwrap();
        let mut value = doc.value;
        value
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        hub.doc_update(name, value, doc.revision).await.unwrap();
    }
}

/// A write that the forge never answers has no end of its own. The close ends it, also where its
/// document cannot be read or its thread was closed before, and the next one is done.
#[tokio::test]
async fn an_act_with_no_end_ends_with_its_thread() {
    for state in ["on its way", "not to be read", "its thread is closed"] {
        let mut gate = Gate::new().await;
        gate.forge_or_not(|m| {
            let made = json!({ "op": "create_issue", "key": "k", "number": 40, "created": true });
            (m.body["title"] != "Slow").then(|| Reply::value(made))
        });
        let (old, note) = (gate.thread.clone(), gate.note.clone());
        gate.proposes(of(task("p-1", "Slow"), &note)).await;
        gate.writes(1).await;
        gate.becomes("p-1", "doing").await;
        match state {
            "not to be read" => {
                let doing = format!("doc.owner.doing.{old}.p-1");
                gate.fleet.breaks(&doing, json!({ "by": "?" })).await;
            }
            "its thread is closed" => {
                let close = json!({ "id": old, "type": "close" });
                gate.fleet.said("r-2", close).await;
                assert_eq!(gate.proposal("p-1").await["state"], "doing");
            }
            _ => {}
        }
        // What the owner is told names the way.
        let tapped = gate.accepts("t-1", "p-1").await;
        let way = format!("thread override close {old}");
        assert!(refusal(&tapped).contains(&way), "{state}: {tapped:?}");

        assert_eq!(gate.fleet.closes("o-1", &old).await.state, State::Done);
        let p = gate.proposal("p-1").await;
        assert_eq!(p["state"], "closed", "{state}");
        assert!(p["reason"].as_str().unwrap().contains("not taken back"));
        assert_eq!(gate.fleet.thread(&old).await["state"], "closed");
        assert!(leftovers(&gate.fleet).await.is_empty(), "{state}");
        // Nothing is left that a second one would end.
        let again = gate.fleet.closes("o-2", &old).await;
        assert!(refusal(&again).contains("it is closed"), "{state}");

        gate.thread = gate.fleet.said("r-3", start("Again")).await;
        let notes = gate.fleet.notes(2).await;
        let note = notes[1].1["id"].as_str().unwrap().to_owned();
        gate.fleet.clock.advance(Duration::seconds(61));
        gate.proposes(of(task("p-2", "Next"), &note)).await;
        gate.becomes("p-2", "done").await;
        assert_eq!(gate.fleet.sent(WRITE).len(), 2, "{state}");
    }
}

/// An answer stands, and only the act in its thread is ended.
#[tokio::test]
async fn an_answered_question_stays_answered() {
    let mut gate = Gate::new().await;
    gate.forge_or_not(|_| None);
    gate.fleet.question(&mut gate.up).await;
    gate.fleet.said("r-2", accept(Q)).await;
    let note = gate.note.clone();
    gate.thread = Q.to_owned();
    gate.proposes(of(task("p-1", "Slow"), &note)).await;
    gate.becomes("p-1", "doing").await;
    assert_eq!(gate.fleet.closes("o-1", Q).await.state, State::Done);
    let t = gate.fleet.thread(Q).await;
    assert_eq!(
        (&t["state"], &t["answer"]["option"]),
        (&json!("answered"), &json!("b"))
    );
    assert_eq!(gate.proposal("p-1").await["state"], "closed");
    assert!(leftovers(&gate.fleet).await.is_empty());
}

/// A record that cannot be read stops every landing and the messages of its thread. The texts
/// name the way, and after it the record is good and the next message is taken.
#[tokio::test]
async fn a_record_that_cannot_be_read_is_mended() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let name = format!("doc.owner.thread.{Q}");
    fleet.breaks(&name, json!({ "seq": "?" })).await;

    let words = json!({ "type": "message", "text": "It is urgent." });
    fleet.seat_says(worker(), Q, "m-1", words).await;
    let status = up.wait(|s| s.stuck.is_some()).await;
    let (id, why) = status.stuck.unwrap();
    assert_eq!(id, "m-1");
    for way in [
        format!("thread override close {Q}"),
        "thread override skip m-1".to_owned(),
    ] {
        assert!(why.contains(&way), "{why}");
    }

    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    let t = fleet.thread(Q).await;
    assert!(hgl_ai_owner::schema::accepts("doc.owner.thread.v1", &t));
    assert_eq!(
        (&t["state"], &t["issue"], &t["question"]),
        (
            &json!("closed"),
            &json!("demo#12"),
            &json!("Keep the wording?")
        )
    );
    assert!(t["answer"].is_null());
    let record = &fleet.sent("evt.owner.override")[0].2;
    assert_eq!(record["before"]["seq"], "?");

    fleet.clock.advance(Duration::seconds(30));
    up.wait(|s| {
        s.handled
            .iter()
            .any(|(_, id, how)| id == "m-1" && *how == Handled::Done)
    })
    .await;
    assert_eq!(
        fleet.texts(Q).await,
        ["closed by the operator: it waits", "It is urgent."]
    );
}

/// An input that cannot be read is named, and keeps neither the unit from its start nor the
/// owner's next words from their seat.
#[tokio::test]
async fn an_input_that_cannot_be_read_holds_up_no_other() {
    let fleet = Fleet::new().await;
    let bad = "doc.owner.pending.r-0";
    let hub = fleet.owner();
    hub.doc_create(bad, json!({ "place": "?" })).await.unwrap();
    let mut up = fleet.start().await;
    let (level, detail) = fleet.check("h-1", "inputs").await;
    assert!(level == Level::Warn && detail.contains(bad), "{detail}");
    fleet.question(&mut up).await;
    fleet.said("r-1", accept(Q)).await;
    assert_eq!(fleet.notes(1).await[0].1["kind"], "note.answer");
}

/// The reply to a tap or a button was lost, and the operator closed the thread after its write
/// went out: the same request again never says that nothing was asked.
#[tokio::test]
async fn a_replay_after_the_close_says_that_the_outcome_is_not_known() {
    for by in ["tap", "button"] {
        let mut gate = Gate::new().await;
        gate.forge_or_not(|_| None);
        let thread = gate.thread.clone();
        let done = match by {
            "tap" => {
                gate.proposes(task("p-1", "Slow")).await;
                gate.accepts("t-1", "p-1").await
            }
            _ => {
                let with = json!({ "id": thread, "session": "ses-1" });
                gate.presses("console", "t-1", task("p-1", "Slow"), with)
                    .await
            }
        };
        assert_eq!(done.state, State::Done, "{by}: {done:?}");
        gate.writes(1).await;
        assert_eq!(gate.fleet.closes("o-1", &thread).await.state, State::Done);
        let Err(store::Error::Refused(why)) = gate.again("t-1").await else {
            panic!("{by}: taken")
        };
        assert!(why.0.contains("whether it was done is not known"), "{why}");
        assert!(!why.0.contains("nothing was asked"), "{why}");
        assert_eq!(gate.fleet.sent(WRITE).len(), 1, "{by}");
    }
}

/// The close drops the ended card from the record, as fewer are kept by then: its act that cannot
/// be read is cleared up all the same, also where a stop left it.
#[tokio::test]
async fn an_act_that_the_record_dropped_is_cleared_up() {
    let mut gate = Gate::new().await;
    gate.forge_or_not(|_| None);
    let (thread, note) = (gate.thread.clone(), gate.note.clone());
    gate.proposes(of(task("p-1", "Slow"), &note)).await;
    gate.writes(1).await;
    gate.proposes(task("p-2", "Next")).await;
    gate.up.stop().await.unwrap();
    let doing = format!("doc.owner.doing.{thread}.p-1");
    gate.fleet.breaks(&doing, json!({ "by": "?" })).await;
    let fewer = Tuning {
        proposals_kept: 1,
        ..Tuning::default()
    };
    let start = || service::start(gate.fleet.owner(), Arc::new(Live::fixed(fewer)));
    let up = start().await.unwrap();
    assert_eq!(gate.fleet.closes("o-1", &thread).await.state, State::Done);
    let t = gate.fleet.thread(&thread).await;
    let kept = t["proposals"].as_array().unwrap();
    assert!(kept.len() == 1 && kept[0]["id"] == "p-2", "{kept:?}");
    assert!(leftovers(&gate.fleet).await.is_empty());
    up.stop().await.unwrap();

    let hub = gate.fleet.owner();
    hub.doc_create(&doing, json!({ "by": "?" })).await.unwrap();
    let mut left = hub.doc_watch(&doing).await.unwrap();
    let _up = start().await.unwrap();
    while !left.next().await.unwrap().unwrap().is_deleted() {}
    assert_eq!(gate.fleet.sent(WRITE).len(), 1);
}

/// What the lander refuses is named with its key and the way, also where reading the record hides
/// it, and the close mends it.
#[tokio::test]
async fn a_record_that_the_contract_refuses_is_named_and_mended() {
    for change in [
        json!({ "seq": [] }),
        json!({ "title": [1] }),
        json!({ "issue": null }),
    ] {
        let fleet = Fleet::new().await;
        let mut up = fleet.start().await;
        fleet.question(&mut up).await;
        let open = fleet.show(&["list", "--open"]).await.unwrap();
        assert!(open.text.contains("hgl-ai thread override close ID"));
        up.stop().await.unwrap();
        let name = format!("doc.owner.thread.{Q}");
        fleet.breaks(&name, change.clone()).await;
        let _up = fleet.start().await;
        let (level, detail) = fleet.check("h-1", "texts").await;
        assert_eq!(level, Level::Warn, "{change}");
        let listed = fleet.show(&["list"]).await.err().unwrap();
        for said in [detail, format!("{listed:#}")] {
            let way = format!("hgl-ai thread override close {Q}");
            assert!(said.contains(&name) && said.contains(&way), "{said}");
        }
        assert_eq!(fleet.closes("o-1", Q).await.state, State::Done, "{change}");
        let t = fleet.thread(Q).await;
        assert!(hgl_ai_owner::schema::accepts("doc.owner.thread.v1", &t));
        assert_eq!(t["state"], "closed", "{change}");
        assert!(fleet.show(&["list"]).await.is_ok(), "{change}");
        // The health check says so at once, with no search in between.
        let (level, detail) = fleet.check("h-2", "texts").await;
        assert_eq!(level, Level::Ok, "{change}: {detail}");
    }
}

/// An answered question under the key of another one: none of its words come over.
#[tokio::test]
async fn the_words_of_another_question_are_not_taken() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let other = "q-89ab4567";
    fleet.seat_says(worker(), other, "ask-2", ask()).await;
    assert_eq!(handled(&mut up, "ask-2").await, Handled::Done);
    fleet.said("r-1", accept(other)).await;
    let name = format!("doc.owner.thread.{Q}");
    fleet.breaks(&name, fleet.thread(other).await).await;

    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    let t = fleet.thread(Q).await;
    assert_eq!(
        (&t["id"], &t["state"], &t["issue"]),
        (&json!(Q), &json!("closed"), &json!("demo#12"))
    );
    assert!(t["answer"].is_null() && t["decisions"].is_null(), "{t}");
    assert_eq!(fleet.texts(Q).await, ["closed by the operator: it waits"]);
    let record = &fleet.sent("evt.owner.override")[0].2;
    assert_eq!(record["before"]["id"], other);
    assert_eq!(fleet.thread(other).await["state"], "answered");
}

/// A key that is of no thread is named as that: `close` cannot name it.
#[tokio::test]
async fn a_key_of_no_thread_is_named() {
    let fleet = Fleet::new().await;
    let name = "doc.owner.thread.stray";
    let hub = fleet.owner();
    hub.doc_create(name, json!({})).await.unwrap();
    let _up = fleet.start().await;
    let (level, detail) = fleet.check("h-1", "texts").await;
    assert_eq!(level, Level::Warn);
    let listed = fleet.show(&["list"]).await.err().unwrap();
    for said in [detail, format!("{listed:#}")] {
        assert!(said.contains(name) && said.contains("no command"), "{said}");
        assert!(!said.contains("override close"), "{said}");
    }
}

/// How a record can lose the card of an act.
#[derive(Clone, Copy, Debug)]
enum Lost {
    /// The card cannot be read.
    Malformed,
    /// There is none, and the record is good without it.
    Absent,
    /// As `Absent`, with an empty list, which the unit itself never writes.
    Empty,
}

/// An answered question whose act is on its way after the tap `t-1`, and whose record lost the
/// card.
async fn with_a_lost_card(act: Value, how: Lost) -> Gate {
    with_a_lost_card_in(Live::default(), act, how).await
}

async fn with_a_lost_card_in(live: Live, act: Value, how: Lost) -> Gate {
    let mut gate = Gate::with(live).await;
    gate.forge_or_not(|_| None);
    gate.fleet.question(&mut gate.up).await;
    gate.fleet.said("r-2", accept(Q)).await;
    gate.thread = Q.to_owned();
    gate.proposes(act).await;
    let tapped = gate.accepts("t-1", "p-1").await;
    assert_eq!(tapped.state, State::Done, "{tapped:?}");
    gate.writes(1).await;
    let name = format!("doc.owner.thread.{Q}");
    let hub = gate.fleet.owner();
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    let mut value = doc.value;
    match how {
        Lost::Malformed => value["proposals"] = json!([{ "id": "p-1", "state": "?" }]),
        Lost::Absent => drop(value.as_object_mut().unwrap().remove("proposals")),
        Lost::Empty => value["proposals"] = json!([]),
    }
    hub.doc_update(&name, value, doc.revision).await.unwrap();
    gate
}

/// The hub goes away at a write of a close. The same request goes on once it is back, and its one
/// record says what was done. A replay of the tap neither sends the act nor brings it back.
#[tokio::test]
async fn a_close_goes_on_under_its_own_request() {
    for at in ["proposed", "thread"] {
        for how in [Lost::Malformed, Lost::Absent] {
            for readable in [true, false] {
                let case = format!("{at} {how:?} {readable}");
                let mut gate = with_a_lost_card(task("p-1", "Slow"), how).await;
                if !readable {
                    let doing = format!("doc.owner.doing.{Q}.p-1");
                    gate.fleet.breaks(&doing, json!({ "by": "?" })).await;
                }
                let point = match at {
                    "thread" => format!("doc.owner.thread.{Q}"),
                    _ => format!("doc.owner.proposed.{Q}.p-1"),
                };
                // The missing card of a good record shows in the health check alone.
                if matches!(how, Lost::Absent) {
                    let (level, said) = gate.fleet.check("h-1", "proposals").await;
                    let way = format!("hgl-ai thread override close {Q}");
                    assert!(
                        level == Level::Warn && said.contains(&way),
                        "{case}: {said}"
                    );
                }
                gate.fleet.bus.cut(&point, 0);
                let (fleet, up) = (&gate.fleet, &mut gate.up);
                let back = async {
                    up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
                    assert!(fleet.sent("evt.owner.override").is_empty(), "{case}");
                    // The kit asks again after this long.
                    fleet.clock.advance(Duration::seconds(30));
                };
                let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
                assert_eq!(done.state, State::Done, "{case}: {done:?}");
                assert!(leftovers(&gate.fleet).await.is_empty(), "{case}");

                assert_eq!(gate.fleet.closes("o-1", Q).await.state, State::Done);
                let records = gate.fleet.sent("evt.owner.override");
                assert_eq!(records.len(), 1, "{case}");
                let record = &records[0].2;
                assert_eq!(record["outcome"], "done", "{case}: {record}");
                match how {
                    Lost::Malformed => assert_eq!(record["before"]["proposals"][0]["state"], "?"),
                    _ => assert!(record["before"]["proposals"].is_null(), "{case}"),
                }
                assert_eq!(record["before"]["state"], "answered", "{case}");
                assert_eq!(record["after"], gate.fleet.thread(Q).await, "{case}");

                let Err(store::Error::Refused(why)) = gate.again("t-1").await else {
                    panic!("{case}: taken")
                };
                assert!(why.0.contains("whether it was done is not known"), "{why}");
                assert_eq!(gate.fleet.sent(WRITE).len(), 1, "{case}");
                let shown = gate.fleet.show(&["show", Q]).await.unwrap().value;
                assert_eq!(shown["state"], "answered", "{case}");
                let card = &shown["proposals"][0];
                assert_eq!(card["state"], "closed", "{case}: {shown}");
                assert!(card["reason"].as_str().unwrap().contains("is not known"));
                assert_eq!(card["request"], task("p-1", "Slow")["request"], "{case}");
                let (level, said) = gate.fleet.check("h-2", "proposals").await;
                assert_eq!(level, Level::Ok, "{case}: {said}");
                // It has nothing left to end.
                let more = gate.fleet.closes("o-2", Q).await;
                assert!(refusal(&more).contains("it is answered"), "{case}");
                // The kit has the record, so what the first close wrote down is gone.
                let hub = gate.fleet.owner();
                for prefix in ["doc.owner.closing.", "doc.owner.closed-over."] {
                    assert!(hub.doc_keys(prefix).await.unwrap().is_empty(), "{case}");
                }
            }
        }
    }
}

/// Once the record is written, a lost card has its end. An act that the close could not clear up
/// goes at the next start, unsent.
#[tokio::test]
async fn an_act_left_by_a_close_goes_at_the_next_start() {
    let gate = with_a_lost_card(task("p-1", "Slow"), Lost::Malformed).await;
    let hub = gate.fleet.owner();
    let doing = format!("doc.owner.doing.{Q}.p-1");
    gate.fleet.breaks(&doing, json!({ "by": "?" })).await;
    let held = gate.fleet.bus.gate(&format!("wrote:doc.owner.thread.{Q}"));
    gate.fleet.bus.cut(&doing, 0);
    let looks = async {
        held.reached().await;
        let name = format!("doc.owner.proposed.{Q}.p-1");
        let last = hub.doc_get(&name).await.unwrap().unwrap().value["last"].clone();
        assert_eq!(last["state"], "closed", "{last}");
        held.open();
    };
    let (done, ()) = tokio::join!(gate.fleet.closes("o-1", Q), looks);
    assert_eq!(done.state, State::Done, "{done:?}");
    assert_eq!(leftovers(&gate.fleet).await.len(), 1);
    gate.up.stop().await.unwrap();
    let mut left = hub.doc_watch(&doing).await.unwrap();
    let _up = gate.fleet.start().await;
    while !left.next().await.unwrap().unwrap().is_deleted() {}
    assert_eq!(gate.fleet.sent(WRITE).len(), 1);
}

/// The end of a lost card is short, so that it fits beside a long request, and the thread still
/// shows the request.
#[tokio::test]
async fn the_end_of_a_long_lost_card_fits() {
    let mut long = task("p-1", "Slow");
    // The document has it twice as it is: in the request, and in what the card shows.
    long["request"]["body"]["body"] = json!("x".repeat(400 << 10));
    let gate = with_a_lost_card(long.clone(), Lost::Malformed).await;
    assert_eq!(gate.fleet.closes("o-1", Q).await.state, State::Done);
    let name = format!("doc.owner.proposed.{Q}.p-1");
    let kept = gate.fleet.owner().doc_get(&name).await.unwrap().unwrap();
    // The hub in memory takes a document of any size.
    assert!(kept.value.to_string().len() < hgl_ai_kit::hub::nats::MAX_DOC_BYTES);
    let last = &kept.value["last"];
    assert!(last["request"].is_null() && last["shows"].is_null());
    let shown = gate.fleet.show(&["show", Q]).await.unwrap().value;
    let card = &shown["proposals"][0];
    assert_eq!(card["state"], "closed");
    assert!(card["request"] == long["request"]);
}

/// The record is written, and then the hub's answer is lost with a stop, or the kit's record of
/// the override is not written. Something else is written meanwhile. The same request still says
/// exactly what it changed.
#[tokio::test]
async fn a_close_stopped_after_its_write_has_an_exact_record() {
    let cases = ["the answer", "the override's record"].map(|lost| {
        let all = [Lost::Malformed, Lost::Empty];
        all.map(|how| (lost, how))
    });
    // What is written meanwhile is a message, or the same thread in other words.
    let cases = cases.into_iter().flatten();
    for ((lost, how), same) in cases.flat_map(|case| [(case, false), (case, true)]) {
        let gate = with_a_lost_card(task("p-1", "Slow"), how).await;
        let Gate { fleet, up, .. } = gate;
        let hub = fleet.owner();
        let name = format!("doc.owner.thread.{Q}");
        let damaged = fleet.thread(Q).await;
        let held = match lost {
            "the answer" => Some(fleet.bus.gate(&format!("wrote:{name}"))),
            _ => {
                fleet.bus.cut("doc.owner.override.o-1", 0);
                None
            }
        };
        let stops = async {
            match held {
                Some(held) => {
                    held.reached().await;
                    assert!(up.stop_unless(async {}).await.is_none());
                }
                None => assert!(up.join().await.is_err()),
            }
            assert!(fleet.sent("evt.owner.override").is_empty(), "{lost}");
            let mended = hub.doc_get(&name).await.unwrap().unwrap();
            let mut value = mended.value.clone();
            if same {
                value["older"] = json!(0);
            } else {
                let mut later = value["messages"][0].clone();
                later["id"] = json!("m-9");
                value["messages"].as_array_mut().unwrap().push(later);
            }
            hub.doc_update(&name, value, mended.revision).await.unwrap();
            (mended, fleet.start().await)
        };
        let (done, (mended, _up)) = tokio::join!(fleet.closes("o-1", Q), stops);
        assert_eq!(done.state, State::Done, "{lost}: {done:?}");
        let records = fleet.sent("evt.owner.override");
        assert_eq!(records.len(), 1, "{lost}");
        let record = &records[0].2;
        assert_eq!(record["before"], damaged, "{lost}");
        assert_eq!(record["after"], mended.value, "{lost}");
        assert_eq!(record["revision"], mended.revision.0, "{lost}");
    }
}

/// The override's record has the record before as the hub had it, also where the unit would write
/// the same thread otherwise.
#[tokio::test]
async fn the_record_before_is_as_the_hub_had_it() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let name = format!("doc.owner.thread.{Q}");
    let empty = json!({ "older": 0, "proposals": [], "messages": [] });
    fleet.breaks(&name, empty).await;
    let before = fleet.thread(Q).await;
    assert!(hgl_ai_owner::schema::accepts(
        "doc.owner.thread.v1",
        &before
    ));
    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    assert_eq!(fleet.sent("evt.owner.override")[0].2["before"], before);
}

/// The proposal `name` is deleted, or can only not be read.
async fn loses_its_proposal(fleet: &Fleet, name: &str, deleted: bool) {
    if !deleted {
        return fleet.breaks(name, json!({ "event": 3 })).await;
    }
    let hub = fleet.owner();
    let doc = hub.doc_get(name).await.unwrap().unwrap();
    hub.doc_delete(name, doc.revision).await.unwrap();
}

/// The hub goes away while a close keeps what the record drops: by then it has ended no act.
#[tokio::test]
async fn a_close_ends_no_act_before_the_rest_is_kept() {
    for proposal in [true, false] {
        let one = Tuning {
            messages_kept: 1,
            ..Tuning::default()
        };
        let act = task("p-1", "Slow");
        let mut gate = with_a_lost_card_in(Live::fixed(one), act, Lost::Absent).await;
        let hub = gate.fleet.owner();
        let proposed = format!("doc.owner.proposed.{Q}.p-1");
        if !proposal {
            loses_its_proposal(&gate.fleet, &proposed, true).await;
        }
        let before = gate.fleet.thread(Q).await;
        // The owner's answer makes room for the message of the close.
        gate.fleet.bus.cut(&format!("doc.owner.whole.{Q}.r-2"), 0);
        let (fleet, up) = (&gate.fleet, &mut gate.up);
        let back = async {
            up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
            assert_eq!(fleet.thread(Q).await, before);
            assert_eq!(leftovers(fleet).await.len(), 1);
            assert!(hub.doc_keys("doc.owner.gone.").await.unwrap().is_empty());
            if proposal {
                let doc = hub.doc_get(&proposed).await.unwrap().unwrap();
                assert!(doc.value["last"].is_null(), "{}", doc.value);
            }
            fleet.clock.advance(Duration::seconds(30));
        };
        let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
        assert_eq!(done.state, State::Done, "{done:?}");
        assert!(leftovers(&gate.fleet).await.is_empty());
    }
}

/// A message kept beside the record cannot be read, or is another one, so the next one is stuck.
/// The text names the close, which mends it, also where the hub goes away after that, and the
/// message is taken. The owner's words stay theirs.
#[tokio::test]
async fn a_message_beside_the_record_is_mended() {
    for case in [
        "nothing",
        "no place",
        "another",
        "another whole",
        "a seat's",
        "other words",
        "a link",
        "a long link",
        "no id",
        "a number",
    ] {
        // A request's id can be a number, as the key of a message with no id was.
        let said = match case {
            "no id" | "a number" => "123",
            _ => "r-2",
        };
        let fleet = Fleet::new().await;
        let one = Tuning {
            messages_kept: 1,
            ..Tuning::default()
        };
        let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
        let mut up = started.unwrap();
        fleet.question(&mut up).await;
        fleet.said(said, accept(Q)).await;
        let kept = format!("doc.owner.whole.{Q}.{said}");
        let message = fleet.thread(Q).await["messages"][0].clone();
        assert_eq!(message["id"], said);
        let other = |id: &str| {
            json!({ "id": id, "sender": "impl-demo#12", "at": message["at"],
                "body": "Not the owner's.", "links": [{ "to": "demo#99" }] })
        };
        let bad = match case {
            "nothing" => json!({ "n": "?" }),
            "no place" => json!({ "message": message, "n": "?" }),
            "another" => json!({ "message": other("m-9"), "n": "?" }),
            "another whole" => json!({ "message": other("m-9"), "n": 0 }),
            "a seat's" => json!({ "message": other("r-2"), "n": 0 }),
            "other words" => {
                let mut message = message.clone();
                message["body"] = json!("Not the owner's.");
                json!({ "message": message, "n": 0 })
            }
            "a link" | "a long link" => {
                let mut message = message.clone();
                message["links"] = json!([{ "to": "demo#99" }]);
                if case == "a long link" {
                    message["links"][0]["text"] = json!("x".repeat(1100));
                }
                json!({ "message": message, "n": "?" })
            }
            _ => {
                let mut message = other("");
                message.as_object_mut().unwrap().remove("id");
                let n = if case == "no id" {
                    json!("?")
                } else {
                    json!(123)
                };
                json!({ "message": message, "n": n })
            }
        };
        let hub = fleet.owner();
        hub.doc_create(&kept, bad.clone()).await.unwrap();

        let words = json!({ "type": "message", "text": "It is urgent." });
        fleet.seat_says(worker(), Q, "m-1", words).await;
        let (id, why) = up.wait(|s| s.stuck.is_some()).await.stuck.unwrap();
        assert_eq!(id, "m-1");
        let way = format!("hgl-ai thread override close {Q}");
        assert!(why.contains(&way) && why.contains(&kept), "{case}: {why}");

        fleet.bus.cut(&format!("doc.owner.thread.{Q}"), 0);
        let back = async {
            up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
            fleet.clock.advance(Duration::seconds(30));
        };
        let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
        assert_eq!(done.state, State::Done, "{case}: {done:?}");
        let records = fleet.sent("evt.owner.override");
        assert_eq!(records.len(), 1);
        let record = &records[0].2;
        assert_eq!(record["before"]["beside"], json!({ &kept: bad }));
        // The close dropped the owner's message from the record, and this is what it kept.
        let new = json!({ "message": message, "n": 0 });
        assert_eq!(hub.doc_get(&kept).await.unwrap().unwrap().value, new);
        assert_eq!(record["after"]["beside"], json!({ &kept: new }), "{case}");
        assert_eq!(record["before"]["record"]["state"], "answered");
        assert_eq!(record["after"]["record"]["state"], "answered");
        let copy = format!("doc.owner.unread.o-1.whole.{Q}.{said}");
        assert_eq!(hub.doc_get(&copy).await.unwrap().unwrap().value, bad);

        fleet.clock.advance(Duration::seconds(30));
        up.wait(|s| {
            let mut all = s.handled.iter();
            all.any(|(_, id, how)| id == "m-1" && *how == Handled::Done)
        })
        .await;
        let shown = fleet.show(&["show", Q]).await.unwrap().value;
        let all = shown["messages"].as_array().unwrap();
        for id in [said, "o-1", "m-1"] {
            assert!(all.iter().any(|m| m["id"] == id), "{id}: {shown}");
        }
        let owners = all.iter().find(|m| m["id"] == said).unwrap();
        for field in ["sender", "user", "body", "links"] {
            assert_eq!(owners[field], message[field], "{case} {field}");
        }
        assert!(!shown.to_string().contains("Not the owner's."), "{case}");
    }
}

/// A message with no id and one whose id is its number are both dropped: each is kept as its own.
#[tokio::test]
async fn a_number_is_no_id() {
    let fleet = Fleet::new().await;
    let one = Tuning {
        messages_kept: 1,
        ..Tuning::default()
    };
    let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
    let mut up = started.unwrap();
    fleet.question(&mut up).await;
    fleet.said("0", accept(Q)).await;
    let owners = fleet.thread(Q).await["messages"][0].clone();
    let old = json!({ "sender": "impl-demo#12", "at": owners["at"], "body": "An old one." });
    let name = format!("doc.owner.thread.{Q}");
    fleet
        .breaks(&name, json!({ "messages": [old, owners] }))
        .await;
    fleet.said("r-2", say(Q, "Well.")).await;
    assert_eq!(fleet.texts(Q).await, ["Well."]);
    let shown = fleet.show(&["show", Q]).await.unwrap().value;
    let all = shown["messages"].as_array().unwrap();
    let said: Vec<_> = all.iter().map(|m| (&m["sender"], &m["body"])).collect();
    assert_eq!(
        said,
        [
            (&old["sender"], &old["body"]),
            (&owners["sender"], &owners["body"]),
            (&json!("owner"), &json!("Well.")),
        ]
    );
}

/// The question with the owner's first message `r-1`, before which a seat's message with no id was
/// dropped: it is kept by its number alone, as before, in this document of this revision.
async fn with_an_old_message(fleet: &Fleet) -> (Running, Value, Revision) {
    let one = Tuning {
        messages_kept: 1,
        ..Tuning::default()
    };
    let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
    let mut up = started.unwrap();
    fleet.question(&mut up).await;
    fleet.said("r-1", say(Q, "First.")).await;
    let at = fleet.thread(Q).await["messages"][0]["at"].clone();
    let old = json!({ "message": { "sender": "impl-demo#12", "at": at, "body": "An old one." },
        "n": 0 });
    let name = format!("doc.owner.thread.{Q}");
    fleet.breaks(&name, json!({ "older": 1 })).await;
    let kept = format!("doc.owner.whole.{Q}.0");
    let revision = fleet.owner().doc_create(&kept, old.clone()).await;
    (up, old, revision.unwrap())
}

/// The sender and the text of each message of the whole thread.
async fn all_said(fleet: &Fleet) -> Vec<(String, String)> {
    let shown = fleet.show(&["show", Q]).await.unwrap().value;
    let all = shown["messages"].as_array().unwrap().iter();
    let part = |m: &Value, field: &str| m[field].as_str().unwrap().to_owned();
    all.map(|m| (part(m, "sender"), part(m, "body"))).collect()
}

fn saying(all: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(sender, body): &(&str, &str)| ((*sender).to_owned(), (*body).to_owned());
    all.iter().map(owned).collect()
}

/// A message whose id is the number of one that was dropped with no id, short or long: both stay,
/// also through a close.
#[tokio::test]
async fn a_dropped_message_makes_room_for_an_id() {
    for words in ["Short.".to_owned(), "w".repeat(20 << 10)] {
        let fleet = Fleet::new().await;
        let (_up, old, _) = with_an_old_message(&fleet).await;
        fleet.said("0", say(Q, &words)).await;
        let mut all = vec![
            ("impl-demo#12", "An old one."),
            ("owner", "First."),
            ("owner", words.as_str()),
        ];
        assert!(all_said(&fleet).await == saying(&all));
        assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
        all.push(("operator", "closed by the operator: it waits"));
        assert!(all_said(&fleet).await == saying(&all));
        let hub = fleet.owner();
        let moved = format!("doc.owner.whole.{Q}.n.0");
        assert_eq!(hub.doc_get(&moved).await.unwrap().unwrap().value, old);
        let kept = format!("doc.owner.whole.{Q}.0");
        let own = hub.doc_get(&kept).await.unwrap().unwrap().value;
        assert_eq!((&own["message"]["id"], &own["n"]), (&json!("0"), &json!(2)));
    }
}

/// Other documents have the keys that the old message would move to: it goes to a free one, and is
/// there after a close removed them.
#[tokio::test]
async fn an_old_message_takes_no_key_of_another() {
    let fleet = Fleet::new().await;
    let (_up, old, revision) = with_an_old_message(&fleet).await;
    let hub = fleet.owner();
    let first = format!("doc.owner.whole.{Q}.n.0");
    let taken = [
        first.clone(),
        format!("{first}.0"),
        format!("{first}.{}", revision.0),
    ];
    for name in &taken {
        hub.doc_create(name, json!({ "n": "?" })).await.unwrap();
    }
    let words = "w".repeat(20 << 10);
    fleet.said("0", say(Q, &words)).await;
    for name in &taken {
        let there = hub.doc_get(name).await.unwrap().unwrap().value;
        assert_eq!(there, json!({ "n": "?" }), "{name}");
    }
    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    let all = [
        ("impl-demo#12", "An old one."),
        ("owner", "First."),
        ("owner", words.as_str()),
        ("operator", "closed by the operator: it waits"),
    ];
    assert!(all_said(&fleet).await == saying(&all));
    let mut copies = 0;
    for name in hub.doc_keys(&format!("{first}.")).await.unwrap() {
        copies += u32::from(hub.doc_get(&name).await.unwrap().unwrap().value == old);
    }
    assert_eq!(copies, 1);
}

/// The hub goes away after the copy of the old message and before its delete: it is there once all
/// the while, and the owner's words go on.
#[tokio::test]
async fn an_old_message_is_moved_once() {
    let fleet = Fleet::new().await;
    let (_up, old, _) = with_an_old_message(&fleet).await;
    let hub = fleet.owner();
    let kept = format!("doc.owner.whole.{Q}.0");
    let moved = format!("doc.owner.whole.{Q}.n.0");
    // Past its first look at what is unfinished, the event of `r-1` goes on with no input.
    fleet.notes(1).await;
    fleet.bus.cut(&kept, 0);
    let words = "w".repeat(20 << 10);
    let said = fleet.owner_says("console", "0", say(Q, &words)).await;
    assert_eq!(said.state, State::Accepted, "{said:?}");
    let mut all = vec![("impl-demo#12", "An old one."), ("owner", "First.")];
    for name in [&kept, &moved] {
        assert_eq!(hub.doc_get(name).await.unwrap().unwrap().value, old);
    }
    assert!(all_said(&fleet).await == saying(&all));
    fleet.said("r-2", say(Q, "Last.")).await;
    all.extend([("owner", words.as_str()), ("owner", "Last.")]);
    assert!(all_said(&fleet).await == saying(&all));
    assert_eq!(hub.doc_get(&moved).await.unwrap().unwrap().value, old);
    let more = hub.doc_keys(&format!("{moved}.")).await.unwrap();
    assert!(more.is_empty(), "{more:?}");
}

/// Two messages of the record have one id, and only one of them can be kept by it. The owner's
/// keeps it, with the decision that rests on it, and the close gives the other its own, also where
/// one is kept by then. It takes no id that something else has, also
/// where that says the same. The thread goes on.
#[tokio::test]
async fn two_messages_with_one_id_both_stay() {
    for broken in [true, false] {
        let same = "Not the owner's.";
        let cases = [None, Some(0), Some(1)].map(|kept| [(kept, "An old one."), (kept, same)]);
        for (kept, old) in cases.into_iter().flatten() {
            let case = format!("{broken} {kept:?} {old}");
            let fleet = Fleet::new().await;
            let one = Tuning {
                messages_kept: 1,
                ..Tuning::default()
            };
            let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
            let mut up = started.unwrap();
            fleet.question(&mut up).await;
            fleet.said("r-2", accept(Q)).await;
            let owners = fleet.thread(Q).await["messages"][0].clone();
            let other = json!({ "id": "r-2", "sender": "impl-demo#12", "at": owners["at"],
                "body": "Not the owner's." });
            let two = [owners, other];
            let mut change = json!({ "messages": two, "older": 1 });
            if broken {
                change["seq"] = json!("?");
            }
            fleet.breaks(&format!("doc.owner.thread.{Q}"), change).await;
            let hub = fleet.owner();
            if let Some(kept) = kept {
                let name = format!("doc.owner.whole.{Q}.r-2");
                let whole: &Value = &two[kept];
                let whole = json!({ "message": whole, "n": kept + 1 });
                hub.doc_create(&name, whole).await.unwrap();
            }
            let damaged = fleet.thread(Q).await;
            // The ids that the other would get are those of the request and of a dropped message.
            let new =
                |n: u32| hgl_ai_owner::model::derived("message-again", &format!("{Q}.r-2.{n}"));
            let taken = json!({ "message": { "id": new(1), "sender": "impl-demo#12",
                "at": two[0]["at"], "body": old }, "n": 0 });
            let name = format!("doc.owner.whole.{Q}.{}", new(1));
            hub.doc_create(&name, taken.clone()).await.unwrap();

            let done = fleet.closes(&new(0), Q).await;
            assert_eq!(done.state, State::Done, "{case}: {done:?}");
            let t = fleet.thread(Q).await;
            assert!(hgl_ai_owner::schema::accepts("doc.owner.thread.v1", &t));
            let record = &fleet.sent("evt.owner.override")[0].2;
            // The seat's message leaves the document of the owner's.
            let before = match kept {
                Some(1) => &record["before"]["record"],
                _ => &record["before"],
            };
            assert_eq!(before, &damaged, "{case}");
            fleet.said("r-3", say(Q, "On.")).await;
            let shown = fleet.show(&["show", Q]).await.unwrap().value;
            let all = shown["messages"].as_array().unwrap();
            assert_eq!(all.len(), 5, "{case}: {shown}");
            assert_eq!(
                (&all[0]["id"], &all[0]["body"]),
                (&json!(new(1)), &json!(old))
            );
            assert_eq!(hub.doc_get(&name).await.unwrap().unwrap().value, taken);
            for (now, was) in all[1..].iter().zip(&two) {
                for field in ["sender", "user", "body"] {
                    assert_eq!(now[field], was[field], "{case}");
                }
            }
            assert_eq!(
                (&all[1]["id"], &all[2]["id"]),
                (&json!("r-2"), &json!(new(2)))
            );
            assert_eq!(all[3]["id"], new(0), "{case}");
            assert_eq!(shown["decisions"][0]["message"], "r-2", "{case}");
        }
    }
}

/// A decision rests on what the owner said before it. Another message of the owner with that id, from
/// the time of the decision, takes nothing from it: what is told of the decision has the words that
/// it was made with.
#[tokio::test]
async fn a_decision_keeps_the_words_that_it_rests_on() {
    for kept in [true, false] {
        let fleet = Fleet::new().await;
        let mut up = fleet.start().await;
        fleet.question(&mut up).await;
        fleet.said("r-1", say(Q, "First.")).await;
        fleet.clock.advance(Duration::seconds(30));
        let mut rests = decide(Q, "Do it.");
        rests["message"] = json!("r-1");
        let decision = fleet.decides("r-2", rests).await;
        let t = fleet.thread(Q).await;
        let first = t["messages"][0].clone();
        let mut other = first.clone();
        other["at"] = t["decisions"][0]["at"].clone();
        other["body"] = json!("Other.");
        assert_ne!(first["at"], other["at"]);
        // Where nothing is kept by the id, the wrong one is also the first of the two.
        let messages = match kept {
            true => json!([first, t["messages"][1], other]),
            false => json!([other, first, t["messages"][1]]),
        };
        let name = format!("doc.owner.thread.{Q}");
        fleet.breaks(&name, json!({ "messages": messages })).await;
        if kept {
            let name = format!("doc.owner.whole.{Q}.r-1");
            let whole = json!({ "message": first });
            fleet.owner().doc_create(&name, whole).await.unwrap();
        }

        assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
        let t = fleet.thread(Q).await;
        let all = t["messages"].as_array().unwrap();
        let of_id: Vec<_> = all.iter().filter(|m| m["id"] == "r-1").collect();
        assert_eq!(of_id, [&first], "{kept}");
        assert!(all.iter().any(|m| m["body"] == "Other."), "{kept}");
        fleet.decides("r-3", strike(Q, &decision)).await;
        let told = fleet.decided().pop().unwrap().1;
        assert_eq!(told["what"], "struck");
        assert_eq!(told["message"]["id"], "r-1", "{kept}");
        assert_eq!(told["message"]["text"], "First.", "{kept}");
    }
}

/// The same for the answer, whose own decision the record has dropped. That one can be damaged too.
#[tokio::test]
async fn a_dropped_decision_keeps_the_answer_that_it_rests_on() {
    for damaged in [false, true] {
        let fleet = Fleet::new().await;
        let one = Tuning {
            decisions_kept: 1,
            ..Tuning::default()
        };
        let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
        let mut up = started.unwrap();
        fleet.question(&mut up).await;
        fleet.said("r-1", accept(Q)).await;
        let t = fleet.thread(Q).await;
        let (answer, id) = (&t["messages"][0], &t["decisions"][0]["id"]);
        let id = id.as_str().unwrap();
        fleet.decides("r-2", decide(Q, "Another.")).await;
        let kept = format!("doc.owner.decision.{Q}.{id}");
        assert!(fleet.owner().doc_get(&kept).await.unwrap().is_some());
        if damaged {
            fleet.breaks(&kept, json!({ "of": "?" })).await;
        }
        let mut other = answer.clone();
        other["at"] = json!("20200101T000000Z");
        other["body"] = json!("Other.");
        let mut all = fleet.thread(Q).await["messages"].clone();
        all.as_array_mut().unwrap().insert(0, other);
        let name = format!("doc.owner.thread.{Q}");
        fleet.breaks(&name, json!({ "messages": all })).await;

        assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
        let t = fleet.thread(Q).await;
        let all = t["messages"].as_array().unwrap();
        let of_id: Vec<_> = all.iter().filter(|m| m["id"] == "r-1").collect();
        assert_eq!(of_id, [answer], "{damaged}");
        assert!(all.iter().any(|m| m["body"] == "Other."), "{damaged}");
        fleet.decides("r-3", strike(Q, id)).await;
        let told = fleet.decided().pop().unwrap().1;
        assert_eq!((&told["id"], &told["what"]), (&json!(id), &json!("struck")));
        assert_eq!(told["message"]["id"], "r-1", "{damaged}");
        assert_eq!(told["message"]["text"], answer["body"], "{damaged}");
    }
}

/// A message of the record has the id of one that the record dropped. The dropped one keeps it where a
/// decision rests on it, which is never told with other words, also where a seat's words are there
/// now. Else a seat's give way to the owner's. Both stay, also where the hub goes away before the
/// record is written.
#[tokio::test]
async fn a_dropped_message_and_one_of_the_record_both_stay() {
    for (seats, cited) in [(false, true), (true, true), (true, false)] {
        let case = format!("{seats} {cited}");
        let fleet = Fleet::new().await;
        let one = Tuning {
            messages_kept: 1,
            ..Tuning::default()
        };
        let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
        let mut up = started.unwrap();
        fleet.question(&mut up).await;
        fleet.said("r-1", say(Q, "First.")).await;
        let mut rests = decide(Q, "Do it.");
        if cited {
            rests["message"] = json!("r-1");
        }
        let decision = fleet.decides("r-2", rests).await;
        fleet.said("r-3", say(Q, "Other.")).await;
        let t = fleet.thread(Q).await;
        assert_eq!(
            (&t["older"], &t["messages"][0]["id"]),
            (&json!(2), &json!("r-3"))
        );
        let hub = fleet.owner();
        let kept = format!("doc.owner.whole.{Q}.r-1");
        if seats {
            let old = json!({ "id": "r-1", "sender": "impl-demo#12", "body": "First.",
                "at": t["messages"][0]["at"] });
            fleet.breaks(&kept, json!({ "message": old })).await;
        }
        let dropped = hub.doc_get(&kept).await.unwrap().unwrap().value;
        assert_eq!(dropped["n"], 0);
        let mut same = t["messages"][0].clone();
        same["id"] = json!("r-1");
        let name = format!("doc.owner.thread.{Q}");
        fleet.breaks(&name, json!({ "messages": [same] })).await;

        fleet.bus.cut(&name, 0);
        let back = async {
            up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
            fleet.clock.advance(Duration::seconds(30));
        };
        let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
        assert_eq!(done.state, State::Done, "{case}: {done:?}");
        let shown = fleet.show(&["show", Q]).await.unwrap().value;
        let all = shown["messages"].as_array().unwrap();
        let new = hgl_ai_owner::model::derived("message-again", &format!("{Q}.r-1.0"));
        let (first, other) = match cited {
            true => ("r-1", new.as_str()),
            false => (new.as_str(), "r-1"),
        };
        let ids: Vec<_> = all.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, [first, "r-2", other, "o-1"], "{case}");
        assert_eq!(
            (&all[0]["body"], &all[2]["body"]),
            (&json!("First."), &json!("Other."))
        );
        assert_eq!(all[0]["sender"], dropped["message"]["sender"]);
        if cited {
            assert_eq!(hub.doc_get(&kept).await.unwrap().unwrap().value, dropped);
            assert_eq!(shown["decisions"][0]["message"], "r-1");
        }
        fleet.decides("r-4", strike(Q, &decision)).await;
        let told = fleet.decided().pop().unwrap().1;
        assert_eq!(told["what"], "struck");
        match seats {
            true => assert!(told["message"].is_null(), "{case}: {told}"),
            false => {
                assert_eq!(told["message"]["id"], "r-1");
                assert_eq!(told["message"]["text"], "First.");
            }
        }
    }
}

/// The record has other words of the owner, said later, by the id that a decision rests on, and
/// nothing tells what was there. The decision is told without them, also where they are of the same
/// second, and where the record has dropped both. A message of the record with the id of the
/// decision's own, a lost place of that one, or both do not hide the order.
#[tokio::test]
async fn a_decision_is_not_told_with_later_words() {
    for case in [
        "later",
        "at once",
        "lost",
        "another's id",
        "another's id, dropped",
        "dropped",
        "twice",
        "no place",
        "twice and no place",
    ] {
        let seconds = if case == "later" { 30 } else { 0 };
        let dropped = !["later", "at once", "lost", "another's id"].contains(&case);
        let fleet = Fleet::new().await;
        let mut up = fleet.start().await;
        fleet.question(&mut up).await;
        fleet.said("r-1", say(Q, "First.")).await;
        let mut rests = decide(Q, "Do it.");
        rests["message"] = json!("r-1");
        let decision = fleet.decides("r-2", rests).await;
        fleet.clock.advance(Duration::seconds(seconds));
        fleet.said("r-3", say(Q, "Other.")).await;
        fleet.said("r-4", say(Q, "Last.")).await;
        let t = fleet.thread(Q).await;
        let (decided, mut last) = (&t["messages"][1], t["messages"][3].clone());
        // Its own message is not there at all where that is lost.
        if case.starts_with("twice") || case == "another's id" {
            last["id"] = json!("r-2");
        }
        let mut other = t["messages"][2].clone();
        assert_eq!(other["at"] == t["decisions"][0]["at"], seconds == 0);
        other["id"] = json!("r-1");
        let change = match dropped {
            false if ["lost", "another's id"].contains(&case) => {
                json!({ "messages": [other, last] })
            }
            false => json!({ "messages": [decided, other, last] }),
            true => json!({ "messages": [last], "older": 2 }),
        };
        fleet.breaks(&format!("doc.owner.thread.{Q}"), change).await;
        if dropped {
            let mut another = t["messages"][3].clone();
            another["id"] = json!("r-2");
            let both = match case {
                "another's id, dropped" => [&other, &another],
                _ => [decided, &other],
            };
            for (n, message) in both.into_iter().enumerate() {
                let name = format!("doc.owner.whole.{Q}.{}", message["id"].as_str().unwrap());
                let mut whole = json!({ "message": message, "n": n });
                if case.ends_with("no place") && n == 0 {
                    whole["n"] = json!("?");
                }
                fleet.owner().doc_create(&name, whole).await.unwrap();
            }
        }
        // The hub drops the event that first told it, in time.
        let first = fleet.decided().remove(0).0;
        let first = fleet.owner().fetch(first["id"].as_str().unwrap()).await;
        fleet.bus.remove(&first.unwrap().unwrap().place);
        let line = json!({ "line": "Do it now." });
        fleet.decides("r-5", correct(Q, &decision, line)).await;
        fleet.decides("r-6", strike(Q, &decision)).await;
        let told = fleet.decided();
        let what: Vec<_> = told.iter().map(|(_, told)| &told["what"]).collect();
        assert_eq!(what, ["corrected", "struck"], "{case}");
        for (_, told) in &told {
            assert!(told["message"].is_null(), "{case}: {told}");
        }
    }
}

/// While the hub has the event that first told a decision, it is told again only with the same words:
/// neither with those of another message from before it, nor with changed ones.
#[tokio::test]
async fn a_decision_is_told_again_with_the_same_words() {
    // The owner's own words can end as those that were cut.
    let marked = format!("First.{}", hgl_ai_owner::model::CLIPPED);
    let cases = ["whole", "another message", "other words"];
    let cases = cases.map(|case| [(case, "First."), (case, marked.as_str())]);
    for (case, words) in cases.into_iter().flatten() {
        let fleet = Fleet::new().await;
        let mut up = fleet.start().await;
        fleet.question(&mut up).await;
        fleet.said("r-1", say(Q, words)).await;
        fleet.said("r-3", say(Q, "Other.")).await;
        let mut rests = decide(Q, "Do it.");
        rests["message"] = json!("r-1");
        let decision = fleet.decides("r-2", rests).await;
        let mut t = fleet.thread(Q).await;
        match case {
            "another message" => t["decisions"][0]["message"] = json!("r-3"),
            "other words" => t["messages"][0]["body"] = json!("First. Never."),
            _ => {}
        }
        fleet.breaks(&format!("doc.owner.thread.{Q}"), t).await;
        fleet.decides("r-4", strike(Q, &decision)).await;
        let told = fleet.decided().pop().unwrap().1;
        assert_eq!(told["what"], "struck");
        match case {
            "whole" => assert_eq!(told["message"]["text"], words),
            _ => assert!(told["message"].is_null(), "{case}: {told}"),
        }
    }
}

/// The hub goes away before the other message is kept under its new id, when nothing is kept by the
/// old one any more, or right after that, when the owner's is. The same close still has all of its
/// words.
#[tokio::test]
async fn a_message_with_a_new_id_keeps_its_words() {
    for (after, by) in [(0, Value::Null), (1, json!("owner"))] {
        let fleet = Fleet::new().await;
        let one = Tuning {
            messages_kept: 1,
            ..Tuning::default()
        };
        let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
        let mut up = started.unwrap();
        fleet.question(&mut up).await;
        fleet.said("r-2", accept(Q)).await;
        let owners = fleet.thread(Q).await["messages"][0].clone();
        let words = "w".repeat(20 << 10);
        let mut other = json!({ "id": "r-2", "sender": "impl-demo#12", "at": owners["at"],
            "body": words });
        let hub = fleet.owner();
        let name = format!("doc.owner.whole.{Q}.r-2");
        let whole = json!({ "message": other, "n": null });
        hub.doc_create(&name, whole).await.unwrap();
        let short = "\n[... shortened in the record; `hgl-ai thread show` reads it whole]";
        other["body"] = json!(format!("www{short}"));
        let change = json!({ "messages": [owners, other] });
        fleet.breaks(&format!("doc.owner.thread.{Q}"), change).await;

        let new = hgl_ai_owner::model::derived("message-again", &format!("{Q}.r-2.0"));
        fleet.bus.cut(&format!("doc.owner.whole.{Q}.{new}"), after);
        let back = async {
            up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
            let now = hub.doc_get(&name).await.unwrap();
            let now = now.map_or(Value::Null, |doc| doc.value["message"]["sender"].clone());
            assert_eq!(now, by, "{after}");
            fleet.clock.advance(Duration::seconds(30));
        };
        let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
        assert_eq!(done.state, State::Done, "{after}: {done:?}");
        let shown = fleet.show(&["show", Q]).await.unwrap().value;
        let all = shown["messages"].as_array().unwrap();
        assert_eq!((&all[0]["id"], &all[1]["id"]), (&json!("r-2"), &json!(new)));
        assert!(all[1]["body"] == json!(words), "{after}");
    }
}

/// A close whose request has the id of a message is refused, and is not taken for one that is done.
#[tokio::test]
async fn a_close_has_an_id_of_its_own() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    fleet.said("r-1", say(Q, "First.")).await;
    let name = format!("doc.owner.thread.{Q}");
    fleet.breaks(&name, json!({ "seq": "?" })).await;
    let refused = fleet.closes("r-1", Q).await;
    assert!(
        refusal(&refused).contains("ask under another"),
        "{refused:?}"
    );
    assert_eq!(fleet.thread(Q).await["seq"], "?");
    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    assert_eq!(fleet.thread(Q).await["state"], "closed");
}

/// The whole answer beside the record gives back what the record shortened, and never another
/// choice.
#[tokio::test]
async fn another_choice_is_not_taken() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let note = "w".repeat(20 << 10);
    let answer = json!({ "id": Q, "type": "answer", "user": "github:owner-login",
        "choice": "option", "option": "b", "note": note });
    fleet.said("r-2", answer).await;
    let shown = fleet.show(&["show", Q]).await.unwrap().value;
    assert_eq!(shown["answer"]["option"], "b");
    assert!(shown["answer"]["note"] == json!(note));

    let kept = format!("doc.owner.answered.{Q}");
    fleet.breaks(&kept, json!({ "option": "a" })).await;
    let shown = fleet.show(&["show", Q]).await.unwrap().value;
    assert_eq!(shown["answer"]["option"], "b");
    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    let record = &fleet.sent("evt.owner.override")[0].2;
    assert_eq!(record["before"]["beside"][&kept]["option"], "a");
    assert_eq!(record["after"]["beside"], json!({ &kept: null }));
    let shown = fleet.show(&["show", Q]).await.unwrap().value;
    assert_eq!(shown["answer"], fleet.thread(Q).await["answer"]);
    assert_eq!(shown["answer"]["option"], "b");
}

/// The unit stops after a close that mended a message beside the record, and that one changes
/// before the close comes again. The override's record has it as the close left it.
#[tokio::test]
async fn a_close_stopped_after_a_mend_has_an_exact_record() {
    let fleet = Fleet::new().await;
    let one = Tuning {
        messages_kept: 1,
        ..Tuning::default()
    };
    let start = || service::start(fleet.owner(), Arc::new(Live::fixed(one)));
    let mut up = start().await.unwrap();
    fleet.question(&mut up).await;
    fleet.said("r-2", accept(Q)).await;
    let kept = format!("doc.owner.whole.{Q}.r-2");
    let bad = json!({ "n": "?" });
    let hub = fleet.owner();
    hub.doc_create(&kept, bad.clone()).await.unwrap();
    fleet.bus.cut("doc.owner.override.o-1", 0);
    let stops = async {
        assert!(up.join().await.is_err());
        assert!(fleet.sent("evt.owner.override").is_empty());
        let left = hub.doc_get(&kept).await.unwrap().unwrap().value;
        let thread = fleet.thread(Q).await;
        let mut later = left["message"].clone();
        later["taken_by"] = json!("impl-demo#12");
        fleet.breaks(&kept, json!({ "message": later })).await;
        (left, thread, start().await.unwrap())
    };
    let (done, (left, thread, _up)) = tokio::join!(fleet.closes("o-1", Q), stops);
    assert_eq!(done.state, State::Done, "{done:?}");
    assert_eq!(left["n"], 0, "{left}");
    let records = fleet.sent("evt.owner.override");
    assert_eq!(records.len(), 1);
    let record = &records[0].2;
    assert_eq!(record["before"]["beside"], json!({ &kept: bad }));
    assert_eq!(
        record["after"],
        json!({ "record": thread, "beside": { &kept: left } })
    );
}

/// A decision kept beside the record cannot be read, so the next one waits. After the close it
/// is recorded, and so is another.
#[tokio::test]
async fn a_decision_beside_the_record_is_mended() {
    let fleet = Fleet::new().await;
    let one = Tuning {
        decisions_kept: 1,
        ..Tuning::default()
    };
    let started = service::start(fleet.owner(), Arc::new(Live::fixed(one))).await;
    let mut up = started.unwrap();
    fleet.question(&mut up).await;
    let first = fleet.decides("r-1", decide(Q, "One")).await;
    let kept = format!("doc.owner.decision.{Q}.{first}");
    let bad = json!({ "of": "?" });
    let hub = fleet.owner();
    hub.doc_create(&kept, bad.clone()).await.unwrap();
    let waits = fleet.owner_says("console", "r-2", decide(Q, "Two")).await;
    assert_eq!(waits.state, State::Accepted, "{waits:?}");
    assert_eq!(fleet.pending().await.len(), 1);

    assert_eq!(fleet.closes("o-1", Q).await.state, State::Done);
    let record = &fleet.sent("evt.owner.override")[0].2;
    assert_eq!(record["before"]["beside"], json!({ &kept: bad }));
    fleet.decides("r-3", decide(Q, "Three")).await;
    assert!(fleet.pending().await.is_empty());
    let shown = fleet.show(&["show", Q]).await.unwrap().value;
    let all = shown["decisions"].as_array().unwrap().iter();
    let mut lines: Vec<_> = all.map(|d| d["line"].as_str().unwrap()).collect();
    lines.sort_unstable();
    assert_eq!(lines, ["One", "Three", "Two"]);
}

/// The tap of a proposal that is gone, or cannot be read, comes again after the close.
#[tokio::test]
async fn a_tap_without_its_proposal_stays_ended() {
    for deleted in [true, false] {
        let gate = with_a_lost_card(task("p-1", "Slow"), Lost::Absent).await;
        let proposed = format!("doc.owner.proposed.{Q}.p-1");
        loses_its_proposal(&gate.fleet, &proposed, deleted).await;
        assert_eq!(gate.fleet.closes("o-1", Q).await.state, State::Done);
        stays_ended(&gate, "t-1").await;
        assert_eq!(gate.fleet.sent(WRITE).len(), 1);
    }
}

/// An answered question with the act of the plain button `b-1` on its way, whose proposal is gone
/// or cannot be read.
async fn without_its_proposal(live: Live, deleted: bool) -> Gate {
    let mut gate = Gate::with(live).await;
    gate.forge_or_not(|_| None);
    gate.fleet.question(&mut gate.up).await;
    gate.fleet.said("r-2", accept(Q)).await;
    gate.thread = Q.to_owned();
    let with = json!({ "id": Q, "session": "ses-1" });
    let act = task("p-1", "Slow");
    let pressed = gate.presses("console", "b-1", act, with).await;
    assert_eq!(pressed.state, State::Done, "{pressed:?}");
    gate.writes(1).await;
    let hub = gate.fleet.owner();
    let proposed = hub.doc_keys("doc.owner.proposed.").await.unwrap();
    assert_eq!(proposed.len(), 1);
    loses_its_proposal(&gate.fleet, &proposed[0], deleted).await;
    gate
}

/// The record of the question loses its cards.
async fn loses_its_cards(fleet: &Fleet) {
    let hub = fleet.owner();
    let name = format!("doc.owner.thread.{Q}");
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    let mut value = doc.value;
    value.as_object_mut().unwrap().remove("proposals").unwrap();
    hub.doc_update(&name, value, doc.revision).await.unwrap();
}

/// The owner's request `id` comes again, and is told that nobody knows whether its act was done.
async fn stays_ended(gate: &Gate, id: &str) {
    let Err(store::Error::Refused(why)) = gate.again(id).await else {
        panic!("taken")
    };
    assert!(why.0.contains("whether it was done is not known"), "{why}");
}

/// The close is stopped before it writes the thread, and the act is cleared up before the close
/// comes again. It still knows what it ended.
#[tokio::test]
async fn a_close_goes_on_after_its_act_was_cleared_up() {
    let mut gate = without_its_proposal(Live::default(), true).await;
    loses_its_cards(&gate.fleet).await;
    let hub = gate.fleet.owner();
    let doing = leftovers(&gate.fleet).await.remove(0);
    let mut left = hub.doc_watch(&doing).await.unwrap();
    gate.fleet.bus.cut(&format!("doc.owner.thread.{Q}"), 0);
    let (fleet, up) = (&gate.fleet, &mut gate.up);
    let back = async {
        up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
        let next = fleet.start().await;
        let first = std::mem::replace(up, next);
        while !left.next().await.unwrap().unwrap().is_deleted() {}
        first.stop().await.unwrap();
        fleet.clock.advance(Duration::seconds(30));
    };
    let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
    assert_eq!(done.state, State::Done, "{done:?}");
    assert_eq!(fleet.sent("evt.owner.override").len(), 1);
    stays_ended(&gate, "b-1").await;
    assert_eq!(gate.fleet.sent(WRITE).len(), 1);
}

/// The record still has the card at the close, and drops it for a later one.
#[tokio::test]
async fn an_act_without_its_proposal_stays_ended_once_its_card_is_dropped() {
    for deleted in [true, false] {
        let one = Tuning {
            proposals_kept: 1,
            ..Tuning::default()
        };
        let gate = without_its_proposal(Live::fixed(one), deleted).await;
        assert_eq!(gate.fleet.closes("o-1", Q).await.state, State::Done);
        let card = |t: &Value| {
            let all = t["proposals"].as_array().unwrap();
            assert_eq!(all.len(), 1, "{t}");
            all[0].clone()
        };
        let ended = card(&gate.fleet.thread(Q).await);
        assert_eq!(ended["state"], "closed");
        stays_ended(&gate, "b-1").await;

        let with = json!({ "id": Q, "session": "ses-1" });
        let next = task("p-2", "Next");
        let pressed = gate.presses("console", "b-2", next, with).await;
        assert_eq!(pressed.state, State::Done, "{pressed:?}");
        gate.writes(2).await;
        assert_ne!(card(&gate.fleet.thread(Q).await)["id"], ended["id"]);
        stays_ended(&gate, "b-1").await;
        assert_eq!(gate.fleet.sent(WRITE).len(), 2);
    }
}

/// The card of a plain button's act and its proposal are gone, and only the act is there. After
/// the close the button that comes again asks for nothing.
#[tokio::test]
async fn an_act_without_its_proposal_is_not_asked_for_again() {
    for (readable, deleted) in [(true, true), (true, false), (false, true), (false, false)] {
        let gate = without_its_proposal(Live::default(), deleted).await;
        loses_its_cards(&gate.fleet).await;
        if !readable {
            let doing = leftovers(&gate.fleet).await.remove(0);
            gate.fleet.breaks(&doing, json!({ "by": "?" })).await;
        }

        let (level, said) = gate.fleet.check("h-1", "proposals").await;
        let way = format!("hgl-ai thread override close {Q}");
        assert!(level == Level::Warn && said.contains(&way), "{said}");
        assert_eq!(gate.fleet.closes("o-1", Q).await.state, State::Done);
        assert!(leftovers(&gate.fleet).await.is_empty());
        let (level, said) = gate.fleet.check("h-2", "proposals").await;
        assert_eq!(level, Level::Ok, "{said}");

        stays_ended(&gate, "b-1").await;
        assert_eq!(gate.fleet.sent(WRITE).len(), 1);
        assert_eq!(gate.fleet.thread(Q).await["state"], "answered");
    }
}

/// Closing an open question without an answer sends the asker one `note.answer` with `closed`
/// true, no `by` and no `evt.owner.answer`. Replaying the override sends no second note, and
/// `evt.bridge.note` writes no `taken_by` on the operator's message.
#[tokio::test]
async fn closing_an_open_question_sends_note_answer_with_closed_true() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let body = json!({
        "way": "close",
        "item": { "id": Q },
        "reason": "asked again as q-feedf00e.",
    });
    let reply = fleet
        .request("operator", "req.owner.override", "o-1", body.clone())
        .await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(fleet.thread(Q).await["state"], "closed");
    assert!(fleet.events().is_empty());

    let notes = fleet.notes(1).await;
    assert_eq!(notes.len(), 1);
    let (subject, env, note_body) = &notes[0];
    assert_eq!(subject, "note.worker.impl.demo.12");
    assert_eq!(env["kind"], "note.answer");
    assert_eq!(env["sender"], "owner");
    assert_eq!(
        env["about"],
        json!({ "repo": "demo", "issue": 12, "ask": Q })
    );
    assert_eq!(note_body["closed"], true);
    assert!(note_body["by"].is_null());
    assert_eq!(
        note_body["text"],
        "[operator] Question q-0123abcd was closed with no answer: asked again as q-feedf00e.\n"
    );
    assert!(hgl_ai_owner::schema::accepts("note.answer.v1", note_body));

    // The same request asked again sends no second note.
    let again = fleet
        .request("operator", "req.owner.override", "o-1", body)
        .await;
    assert_eq!(again.state, State::Done, "{again:?}");
    assert_eq!(fleet.sent("note.").len(), 1);
    assert!(fleet.events().is_empty());

    // The bridge's end event for the close note is handled cleanly and writes no `taken_by` on
    // the operator's message.
    let note_id = env["id"].as_str().unwrap();
    let taken = json!({ "end": "turn", "turn": "20261225T090000Z-host-a-1" });
    fleet.note_ended(&mut up, "e-end", note_id, taken).await;
    assert!(fleet.thread(Q).await["messages"][0]["taken_by"].is_null());
}

/// Closing a control seat's question or a renamed deputy's question sends `note.answer` with
/// `closed` true to the seat that an answer would go to now.
#[tokio::test]
async fn closing_a_control_or_renamed_deputy_question_reaches_its_seat() {
    let fleet = Fleet::new().await;
    fleet.give_deputy(None, &["quick"]).await;
    let mut up = fleet.start().await;

    let q_ctl = "q-11111111";
    let ctl = Seat::Control {
        name: "seat-ctl".into(),
    };
    fleet.seat_says(ctl, q_ctl, "ask-1", ask()).await;
    assert_eq!(handled(&mut up, "ask-1").await, Handled::Done);
    assert_eq!(fleet.closes("o-1", q_ctl).await.state, State::Done);

    let q_dep = "q-22222222";
    fleet.deputy_says("deputy", q_dep, "ask-2", ask()).await;
    assert_eq!(handled(&mut up, "ask-2").await, Handled::Done);
    fleet.give_deputy(Some("peer"), &["quick"]).await;
    assert_eq!(fleet.closes("o-2", q_dep).await.state, State::Done);

    let notes = fleet.notes(2).await;
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0].0, "note.control.seat-ctl");
    assert_eq!(notes[0].1["to"], "seat-ctl");
    assert_eq!(
        notes[0].1["about"],
        json!({ "repo": "demo", "issue": 12, "ask": q_ctl })
    );
    assert_eq!(notes[0].2["closed"], true);
    assert!(notes[0].2["by"].is_null());

    assert_eq!(notes[1].0, "note.control.peer");
    assert_eq!(notes[1].1["to"], "peer");
    assert_eq!(notes[1].1["about"], json!({ "ask": q_dep }));
    assert_eq!(notes[1].2["closed"], true);
    assert!(notes[1].2["by"].is_null());
    assert!(fleet.events().is_empty());
}

/// Closing a conversation, or closing an already-answered question to mend its record, sends no
/// `note.answer` with `closed` true.
#[tokio::test]
async fn closing_a_conversation_or_answered_question_sends_no_close_note() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("Release cadence")).await;
    fleet.notes(1).await;
    assert_eq!(fleet.closes("o-1", &c).await.state, State::Done);
    assert_eq!(fleet.thread(&c).await["state"], "closed");
    assert_eq!(fleet.sent("note.").len(), 1);

    fleet.question(&mut up).await;
    fleet.said("r-2", accept(Q)).await;
    fleet.notes(2).await;
    fleet
        .breaks(&format!("doc.owner.thread.{Q}"), json!({ "seq": "?" }))
        .await;
    assert_eq!(fleet.closes("o-2", Q).await.state, State::Done);
    assert_eq!(fleet.thread(Q).await["state"], "answered");
    let notes = fleet.sent("note.");
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|(_, _, body)| body["closed"].is_null()));
}

/// A close whose note is denied waits until the grant arrives, and one stopped after sending its
/// note sends no second note on restart.
#[tokio::test]
async fn a_close_note_denied_or_stopped_is_sent_once() {
    let fleet = Fleet::without_notes().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let back = async {
        up.wait(|s| s.deferred.iter().any(|id| id == "o-1")).await;
        assert_eq!(fleet.thread(Q).await["state"], "closed");
        assert!(fleet.sent("note.").is_empty());
        assert!(fleet.sent("evt.owner.override").is_empty());
        fleet.bus.grant("owner", "note.>");
        fleet.clock.advance(Duration::seconds(30));
    };
    let (done, ()) = tokio::join!(fleet.closes("o-1", Q), back);
    assert_eq!(done.state, State::Done, "{done:?}");
    let notes = fleet.sent("note.");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].1["kind"], "note.answer");
    assert_eq!(notes[0].2["closed"], true);
    let records = fleet.sent("evt.owner.override");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].2["outcome"], "done");
    assert_eq!(records[0].2["before"]["state"], "open");
    assert_eq!(records[0].2["after"]["state"], "closed");
    up.stop().await.unwrap();

    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    fleet.bus.cut("doc.owner.override.o-1", 0);
    let stops = async {
        assert!(up.join().await.is_err());
        assert_eq!(fleet.sent("note.").len(), 1);
        assert!(fleet.sent("evt.owner.override").is_empty());
        fleet.start().await
    };
    let (done, _up) = tokio::join!(fleet.closes("o-1", Q), stops);
    assert_eq!(done.state, State::Done, "{done:?}");
    assert_eq!(fleet.sent("note.").len(), 1);
    assert_eq!(fleet.sent("evt.owner.override").len(), 1);
}
