//! The document that owes the refusal of 34 is not JSON, so the hub gives neither its value nor
//! its revision. What is owed takes another name.
use super::*;
use hgl_ai_kit::{
    Deliveries, Doc, EventStep, HubError, Place, Seat,
    hub::{self, Revision, Revisions, SendReceipt, StreamState},
};

pub(super) const SPARE: &str = "doc.lander.owed.demo.land-34.1";

use tokio::sync::{Notify, oneshot};

type TailSignal = oneshot::Sender<Arc<Notify>>;

/// A single interruption on top of the memory hub.
#[derive(Clone)]
enum Interruption {
    Garbled(&'static str),
    Tail(Arc<Mutex<Option<TailSignal>>>),
}

struct Interrupted(Arc<dyn Hub>, Interruption);

crate::forward::forward_hub! {
    Interrupted,
    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.0.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> hub::Result<Option<Message>> {
        self.0.read_at(place).await
    }
    async fn events_tail(&self) -> hub::Result<Place> {
        if let Interruption::Tail(armed) = &self.1 {
            let signal = armed.lock().unwrap().take();
            if let Some(signal) = signal {
                let resume = Arc::new(Notify::new());
                if signal.send(resume.clone()).is_ok() {
                    resume.notified().await;
                }
            }
        }
        self.0.events_tail().await
    }
    async fn stream_state(&self, of: &str) -> hub::Result<StreamState> {
        self.0.stream_state(of).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> hub::Result<EventStep> {
        self.0.event_next(filters, after, through).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.0.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        if matches!(self.1, Interruption::Garbled(key) if name == key) {
            return Err(HubError::Invalid(format!("{name} is not JSON")));
        }
        self.0.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.0.doc_get_at(name, revision).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> hub::Result<Revisions> {
        self.0.doc_watch_all(prefix).await
    }
    async fn doc_hold(&self, prefix: &str) -> hub::Result<hub::Held> {
        self.0.doc_hold(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        self.0.doc_keys(prefix).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> hub::Result<hub::KeyPart> {
        self.0.doc_keys_from(prefix, from).await
    }
}

/// From now on the document is there and cannot be read.
pub(super) async fn garble(fleet: &mut Fleet, name: &'static str) -> Result<()> {
    fleet.hub("lander").doc_create(name, json!("text")).await?;
    interrupt(fleet, Interruption::Garbled(name));
    Ok(())
}

fn interrupt(fleet: &mut Fleet, interruption: Interruption) {
    let none: Connect = Box::new(|who: &str| -> Arc<dyn Hub> { unreachable!("{who}") });
    let plain = std::mem::replace(&mut fleet.connect, none);
    fleet.connect = Box::new(move |who| Arc::new(Interrupted(plain(who), interruption.clone())));
}

/// Arm the next event tail read only after the test reaches the decision it needs.
pub(in crate::service) fn tail_barrier(
    fleet: &mut Fleet,
) -> impl FnOnce() -> oneshot::Receiver<Arc<Notify>> + use<> {
    let armed = Arc::new(Mutex::new(None));
    interrupt(fleet, Interruption::Tail(armed.clone()));
    move || {
        let (send, receive) = oneshot::channel();
        *armed.lock().unwrap() = Some(send);
        receive
    }
}

async fn assert_owed(fleet: &Fleet) -> Result<()> {
    let owed = fleet.hub("lander").doc_get(SPARE).await?.unwrap().value;
    let head = &fleet.rig.staged.head;
    assert_eq!(owed, json!({"pr":34,"head":head,"issue":12}));
    Ok(())
}

/// The attempt of 34 stayed and then missed. Its refusal is stated, or owed while the ID of
/// that event is taken.
#[tokio::test]
async fn a_miss_is_told_past_an_owed_document_that_is_no_json() -> Result<()> {
    for taken in [false, true] {
        let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        garble(&mut fleet, OWED).await?;
        let (at, _) = edit(&fleet, |value| value["dropping"] = json!(7)).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        if taken {
            take_refused_id(&fleet, "land-34").await?;
        }
        let ended = |hub: &MemoryHub| {
            attempt_of(hub)["state"] == "Missed" && (taken || !refused(hub).is_empty())
        };
        retried(&fleet, &lander, &hub, &idle, ended).await;
        if taken {
            assert_owed(&fleet).await?;
        } else {
            assert_refusal_of_34(&fleet, &hub);
        }
        assert!(stated(&hub, LANDED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The renewal refuses the ask of 34, whose event ID is taken.
#[tokio::test]
async fn a_renewal_owes_past_an_owed_document_that_is_no_json() -> Result<()> {
    let (mut fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    left_queued(&fleet).await?;
    garble(&mut fleet, OWED).await?;
    take_refused_id(&fleet, "land-34").await?;
    let (at, _) = edit(&fleet, |value| value["accepted"]["land-34"] = json!(7)).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert_eq!(fleet.asks().await?, json!([]));
    assert!(refused(&hub).is_empty());
    assert_owed(&fleet).await?;
    running.stop().await?;
    Ok(())
}

/// The renewal told the refusal of 34 and stopped before the new queue was saved. The hub no
/// longer has that event when the next lander goes on. The document that is no JSON is left.
#[tokio::test]
async fn a_told_refusal_is_not_owed_again_beside_a_document_that_is_no_json() -> Result<()> {
    let (mut fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    left_queued(&fleet).await?;
    garble(&mut fleet, OWED).await?;
    let (at, _) = edit(&fleet, |value| value["accepted"]["land-34"] = json!(7)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let ask = renewal(&fleet, at);
    tokio::pin!(ask);
    let told = |hub: &MemoryHub| !refused(hub).is_empty();
    held_at(&hub, ask.as_mut(), &format!("put:{KEY}"), told).await;
    assert_refusal_of_34(&fleet, &hub);
    let own = fleet.hub("lander");
    assert!(own.doc_get(SPARE).await?.is_none());
    let (_lander, mut running) = restarted(&fleet, &hub, lander, running).await?;
    hub.remove(&stated(&hub, REFUSED)[0].place);
    let (reply, _) = reply_of(&fleet, &mut running, ask).await?;
    done(reply);
    assert!(refused(&hub).is_empty());
    assert!(own.doc_get(SPARE).await?.is_none());
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(())
}

/// The ask of 34 is open and ready. The refusal that is saved for 35 cannot be stated.
#[tokio::test]
async fn an_owed_ask_does_not_land_beside_a_refusal_that_cannot_be_stated() -> Result<()> {
    let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_queued(&fleet).await?;
    let main = fleet.on(MAIN).await?;
    garble(&mut fleet, OWED).await?;
    edit(&fleet, refusing_35).await?;
    take_refused_id(&fleet, "land-35").await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let told = |hub: &MemoryHub| !refused(hub).is_empty();
    retried(&fleet, &lander, &hub, &idle, told).await;
    assert_eq!(refused(&hub), ["land-34"]);
    assert_refusal_of_34(&fleet, &hub);
    let asks = fleet.asks().await?;
    assert_eq!(asks.as_array().unwrap().len(), 1);
    assert_eq!(asks[0]["request"], "land-35");
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, main);
    running.stop().await?;
    Ok(())
}

/// The mark of 34 is no JSON. Its refusal is owed, and is told once all the same.
#[tokio::test]
async fn a_mark_that_is_no_json_stops_no_refusal() -> Result<()> {
    let (mut fleet, hub, idle) = Fleet::watched(Work::Silent).await?;
    left_queued(&fleet).await?;
    let target = json!({"pr":34,"head":fleet.rig.staged.head,"issue":12});
    fleet.hub("lander").doc_create(OWED, target).await?;
    garble(&mut fleet, LOST).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let told = |hub: &MemoryHub| emptied(hub) && !refused(hub).is_empty();
    retried(&fleet, &lander, &hub, &idle, told).await;
    assert_eq!(refused(&hub), ["land-34"]);
    assert_refusal_of_34(&fleet, &hub);
    let mark = last_of(&hub, &format!("{LOST}.1"));
    assert_eq!(mark, json!({"request":"land-34","told":true}));
    assert!(!is_owed(&fleet).await?);
    running.stop().await?;
    Ok(())
}

/// The push of 34 landed while its refusal was owed under a spare name. A later renewal finds
/// the document that is no JSON, and refuses nothing.
#[tokio::test]
async fn a_landing_ends_what_is_owed_beside_a_document_that_is_no_json() -> Result<()> {
    let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    garble(&mut fleet, OWED).await?;
    let own = fleet.hub("lander");
    let target = json!({"pr":34,"head":fleet.rig.staged.head,"issue":12});
    own.doc_create(SPARE, target).await?;
    own.doc_create(LOST, json!({"request":"land-34"})).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let finished = |hub: &MemoryHub| attempt_of(hub)["state"] == "Finished";
    retried(&fleet, &lander, &hub, &idle, finished).await;
    assert!(own.doc_get(SPARE).await?.is_none());
    let mark = json!({"request":"land-34","told":true});
    assert_eq!(last_of(&hub, LOST), mark);
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));

    let (at, _) = edit(&fleet, |value| value["asks"] = json!(7)).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert!(refused(&hub).is_empty());
    assert!(own.doc_get(SPARE).await?.is_none());
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

/// The document that owes the refusal of 35 is no JSON, and 35 is in no queue any more. While 34
/// lands, the accepted request of 35 still says what is owed.
#[tokio::test]
async fn a_request_says_what_a_document_that_is_no_json_owes() -> Result<()> {
    for renewed in [false, true] {
        let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        garble(&mut fleet, "doc.lander.owed.demo.land-35").await?;
        let mark = json!({"request":"land-35"});
        let own = fleet.hub("lander");
        own.doc_create("doc.lander.lost.demo.land-35", mark).await?;
        let (at, _) = edit(&fleet, |value| {
            refusing_35(value);
            value["refusal"] = Value::Null;
            value["asks"].as_array_mut().unwrap().pop();
            if renewed {
                value["attempt"]["nonce"] = json!(7);
            }
        })
        .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        if renewed {
            done(renewal(&fleet, at).await?);
        }
        let told = |hub: &MemoryHub| landed(hub) && !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_eq!(refused(&hub), ["land-35"], "{renewed}");
        let about = stated(&hub, REFUSED).remove(0).env.about.unwrap();
        assert_eq!((about.pr, about.issue), (Some(35), Some(13)));
        assert_eq!(stated(&hub, LANDED).len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// The refusal of an earlier ask for the head of 34 is owed, and that ask named another issue.
/// The landing that a renewal finds is of the attempt's own ask, and ends what is owed.
#[tokio::test]
async fn a_refusal_that_is_owed_does_not_say_what_landed() -> Result<()> {
    const MARK_33: &str = "doc.lander.lost.demo.land-33";
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let own = fleet.hub("lander");
    own.doc_create(MARK_33, json!({"request":"land-33"}))
        .await?;
    let (at, _) = edit(&fleet, |value| {
        let mut sent = value["accepted"]["land-34"].clone();
        let seq = sent["seq"].as_u64().unwrap() + 1;
        sent["seq"] = json!(seq);
        sent["fixed"]["id"] = json!("land-33");
        sent["fixed"]["about"]["issue"] = json!(13);
        value["accepted"]["land-33"] = sent;
        value["through"] = json!(seq);
        value["attempt"]["nonce"] = json!(7);
    })
    .await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1);
    let about = landed[0].env.about.as_ref().unwrap();
    assert_eq!((about.pr, about.issue), (Some(34), Some(12)));
    assert!(refused(&hub).is_empty());
    let mark = json!({"request":"land-33","told":true});
    assert_eq!(last_of(&hub, MARK_33), mark);
    running.stop().await?;
    Ok(())
}

/// A saved drop that is no JSON, as itself or as an old copy, or that names the ask of 34 and no more, or another override, is
/// no drop of it. The renewal goes on and names the document, and 34 is told: at once, or once
/// its attempt has missed.
#[tokio::test]
async fn a_saved_drop_that_does_not_read_is_no_drop_of_an_ask() -> Result<()> {
    const OLD: &str = "doc.lander.dropped.demo.old";
    const COPY: &str = "doc.lander.unread.dropped.demo.old.0123456789abcdef";
    for (n, stays) in [
        (0, true),
        (0, false),
        (1, true),
        (1, false),
        (2, false),
        (3, false),
    ] {
        let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        let (at, raw) = edit(&fleet, |value| {
            value["dropping"] = json!(7);
            if !stays {
                value["attempt"]["mark"] = json!(7);
            }
        })
        .await?;
        let own = fleet.hub("lander");
        match n {
            0 => garble(&mut fleet, OLD).await?,
            1 => {
                _ = own
                    .doc_create(OLD, json!({"ask":{"request":"land-34"}}))
                    .await?
            }
            3 => garble(&mut fleet, COPY).await?,
            _ => {
                let drop = json!({"by":"another","ask":raw["asks"][0]});
                own.doc_create(OLD, drop).await?;
            }
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        let name = if n == 3 { COPY } else { OLD };
        assert!(set_aside(&hub).contains(name), "{n} {stays}");
        let told = |hub: &MemoryHub| emptied(hub) && !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_eq!(refused(&hub), ["land-34"], "{n} {stays}");
        assert_refusal_of_34(&fleet, &hub);
        assert!(stated(&hub, LANDED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The attempt of 34 landed, and an operator set it aside. Only a miss that the saved words
/// show, of this merge and under the override's own name, keeps that landing from being stated.
#[tokio::test]
async fn an_outcome_that_does_not_read_hides_no_landing() -> Result<()> {
    for (outcome, state, other, landings) in [
        (json!(7), "Dispatched", "", 1),
        (Value::Null, "Dispatched", "", 1),
        (json!("landed"), "Dispatched", "", 1),
        (json!("missed"), "Dispatched", "", 0),
        (Value::Null, "Missed", "", 0),
        (json!("missed"), "Dispatched", "merge", 1),
        (json!("missed"), "Dispatched", "row", 1),
        (json!("missed"), "Dispatched", "own", 0),
        (json!("missed"), "Dispatched", "by", 1),
        (json!("missed"), "Dispatched", "no by", 1),
        (json!("missed"), "Dispatched", "by 7", 1),
        (json!("missed"), "Dispatched", "bad.id", 1),
        (json!("missed"), "Dispatched", "copy", 0),
        (json!("missed"), "Dispatched", "bad copy", 1),
    ] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        let mut archived = None;
        let (at, _) = edit(&fleet, |value| {
            let nonce = value["attempt"]["nonce"].clone();
            let mut aside = json!({"attempt":nonce,"state":state,"outcome":outcome});
            if other == "merge" {
                aside["merge"] = json!("d".repeat(40));
            }
            let ask = value["asks"][0].clone();
            value["attempt"]["mark"] = json!(7);
            let mut drop = json!({"by":"aside","ask":ask,"aside":aside});
            match other {
                "" | "merge" => {}
                "row" | "bad.id" => drop["by"] = json!("bad.id"),
                "by" => drop["by"] = json!("another"),
                "by 7" => drop["by"] = json!(7),
                "no by" => _ = drop.as_object_mut().unwrap().remove("by"),
                // An ask that does not read hides no decision.
                _ => drop["ask"] = json!(7),
            }
            match other {
                "" | "merge" | "row" => value["drops"] = json!([drop]),
                _ => archived = Some(drop),
            }
        })
        .await?;
        if let Some(archived) = archived {
            let own = fleet.hub("lander");
            let by = if other == "bad.id" { other } else { "aside" };
            let digest = {
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(archived.to_string()))
            };
            let key = match other {
                "copy" => format!("doc.lander.unread.dropped.demo.{by}.{}", &digest[..16]),
                // Its value is not the one that was kept there.
                "bad copy" => format!("doc.lander.unread.dropped.demo.{by}.{}", "0".repeat(16)),
                _ => format!("doc.lander.dropped.demo.{by}"),
            };
            own.doc_create(&key, archived).await?;
        }
        let (_lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        let said = stated(&hub, LANDED).len();
        assert_eq!(said, landings, "{outcome} {state} {other}");
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_forwards_answer_once_and_doc_keys_from() -> Result<()> {
    struct Paged(Arc<dyn Hub>);
    crate::forward::forward_hub! {
        Paged,
        async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
            self.0.fetch(id).await
        }
        async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
            self.0.settled(identity, durable, place).await
        }
        async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
            self.0.doc_get(name).await
        }
        async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
            self.0.doc_get_at(name, revision).await
        }
        async fn doc_keys(&self, _prefix: &str) -> hub::Result<Vec<String>> {
            Err(HubError::Invalid("unexpected unpaged doc_keys".into()))
        }
        async fn doc_keys_from(
            &self,
            prefix: &str,
            from: Option<&str>,
        ) -> hub::Result<hub::KeyPart> {
            Ok(hub::KeyPart {
                names: vec![format!("{prefix}{}", from.unwrap_or("start"))],
                next: Some(format!("{prefix}next")),
            })
        }
    }

    let (memory, clock) = MemoryHub::scripted();
    let wrapped = Interrupted(
        Arc::new(Paged(Arc::new(memory.connect("lander")))),
        Interruption::Garbled("doc.lander.unused"),
    );

    let mut requests = wrapped.requests("lander").await?;
    let (mut env, body) = Draft::new("req.lander.land", Value::Null)
        .id("once-1")
        .stamp("operator", &clock);
    let subject = "_INBOX.operator.once-1".to_owned();
    env.until = Some(clock.now() + seconds(60));
    env.reply = Some(subject.clone());
    let request = Message {
        env,
        body,
        place: Place::new("REQ", 0),
    };
    memory.inject(&request.env.kind, request.encode());
    let delivery = requests.next().await.unwrap()?;
    let req = delivery.message.as_ref().unwrap();
    let first = Reply::value(json!("first")).body(&req.env.id);
    let second = Reply::value(json!("second")).body(&req.env.id);
    wrapped.answer_once(req, first.clone()).await?;
    wrapped.answer_once(req, second).await?;
    assert_eq!(memory.take_reply(&subject).unwrap().body, first);
    delivery.ack().await?;

    let part = wrapped.doc_keys_from("doc.lander.page.", Some("a")).await?;
    assert_eq!(
        part,
        hub::KeyPart {
            names: vec!["doc.lander.page.a".into()],
            next: Some("doc.lander.page.next".into()),
        }
    );
    Ok(())
}
