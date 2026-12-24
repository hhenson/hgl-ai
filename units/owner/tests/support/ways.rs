//! The way out `close`: from each stalled state to the work going on.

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
