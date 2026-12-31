//! A second adaptor while the first one has the webhook address (hgl-ai#7291). The address
//! is played: two programs on one port are in the integration tier.
use super::receipt_text::{designer_read, read_draft};
use super::*;
use hgl_ai_kit::{Answer, Clock, Service, hub::memory::Ev};
use std::io::{Error, ErrorKind};
use tokio::sync::{Notify, watch};

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    state: Arc<StdMutex<Forge>>,
    ingress: Arc<Ingress>,
    /// What an attempt to bind meets. None: the address is free.
    taken: StdMutex<Option<ErrorKind>>,
    tries: watch::Sender<usize>,
    stop: Notify,
}

impl Rig {
    fn new() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.forge.*", &["operator"]);
        let state = Arc::new(StdMutex::new(Forge::default()));
        Self {
            ingress: start(&bus, &state),
            bus,
            clock,
            state,
            taken: StdMutex::new(Some(ErrorKind::AddrInUse)),
            tries: watch::Sender::new(0),
            stop: Notify::new(),
        }
    }

    fn service(&self, hub: later::LaterHub) -> Service {
        Service::new(ROLE, "test", Arc::new(hub))
            .boot(self.clock.now(), None)
            .started(self.clock.now())
    }

    /// The second adaptor, until it has the address.
    async fn second(&self) -> anyhow::Result<Option<&'static str>> {
        let bind = async || {
            self.tries.send_modify(|n| *n += 1);
            match *self.taken.lock().unwrap() {
                Some(kind) => Err(Error::from(kind)),
                None => Ok("bound"),
            }
        };
        let service = self.service(later::LaterHub::standby(self.ingress.clone()));
        let stop = std::pin::pin!(self.stop.notified());
        crate::adaptor::standby::bound(&self.ingress, service, bind, stop).await
    }

    async fn tried(&self, times: usize) {
        let mut tries = self.tries.subscribe();
        tries.wait_for(|n| *n >= times).await.unwrap();
    }

    fn look_again(&self) {
        let wait = StandbyFigures::default().look_again_ms;
        self.clock
            .advance(chrono::Duration::milliseconds(wait.into()));
    }

    async fn ask(&self, kind: &str) -> Value {
        let until = self.clock.now() + chrono::Duration::hours(1);
        let hub = self.bus.connect("operator");
        let asked = hub.request(Draft::new(kind, json!({})), until).await;
        match asked.unwrap() {
            Answer::Reply(reply) => reply.body,
            other => panic!("{other:?}"),
        }
    }

    /// Its own check in the answer to a health request.
    async fn standby(&self) -> Value {
        let health = self.ask("req.forge.health").await;
        let checks = health["value"]["checks"].as_array().unwrap();
        let mut own = checks.iter().filter(|c| c["name"] == "standby");
        own.next().unwrap().clone()
    }

    async fn saved(&self, name: &str) -> bool {
        self.ingress.hub.doc_get(name).await.unwrap().is_some()
    }
}

#[tokio::test(start_paused = true)]
async fn it_is_healthy_beside_the_first_one_and_begins_once_the_address_is_free() {
    let rig = Rig::new();
    let story = async {
        // The first try, and the one after what it reads first.
        rig.tried(2).await;
        assert_eq!(rig.standby().await["level"], "ok");
        // Another request is not its own yet. It gives it back, and answers it later.
        let read = async { rig.ask(live::REQUEST).await };
        let given_back = async {
            let back = Ev::Nak(std::time::Duration::from_secs(1));
            let of = |s: &hgl_ai_kit::hub::memory::Stored| s.subject == live::REQUEST;
            rig.bus
                .until(|bus| {
                    let asked = bus.stored().into_iter().find(of);
                    asked.is_some_and(|s| bus.events(&s.place) == [back.clone()])
                })
                .await;
            rig.look_again();
            rig.tried(3).await;
            *rig.taken.lock().unwrap() = None;
            rig.look_again();
        };
        tokio::join!(read, given_back).0
    };
    let serve = async {
        assert_eq!(rig.second().await.unwrap(), Some("bound"));
        let hub = later::LaterHub::new(rig.ingress.clone());
        let unit = read::Reader(rig.ingress.clone());
        let running = rig.service(hub).start(unit).await.unwrap();
        rig.clock.advance(chrono::Duration::seconds(1));
        running
    };
    let (answer, running) = tokio::join!(story, serve);
    assert_eq!(answer["state"], "refused", "{answer}");
    running.stop().await.unwrap();
    assert_eq!(rig.state.lock().unwrap().posts, 0);
}

#[tokio::test(start_paused = true)]
async fn it_is_not_ready_before_it_has_read_the_events_that_no_start_has_read() {
    const BLOCKED: &str = "doc.forge.contract-read-blocked";
    const DONE: &str = "doc.forge.contract-read-done";
    let rig = Rig::new();
    let bridge = json!({"unit":"bridge","identity":"bridge","per_host":true});
    rig.bus.rights(&bridge);
    rig.bus.grant("bridge", "evt.roles.>");
    // The first one knows every kind but the passed reads.
    super::load(&rig.ingress).await.unwrap();
    let done = rig.ingress.hub.doc_get(DONE).await.unwrap().unwrap();
    rig.ingress
        .hub
        .doc_delete(DONE, done.revision)
        .await
        .unwrap();
    let known = rig.ingress.hub.doc_get(BLOCKED).await.unwrap();
    let bridge = rig.bus.connect("bridge.host-a");
    let mut comments = Vec::new();
    for (kind, id) in [(receipts::BLOCKED, "old"), (receipts::DONE, "new")] {
        let read = designer_read(kind, id, 0, "Here is the read.");
        bridge.publish(read_draft(read)).await.unwrap();
        comments.push(format!("doc.forge.receipt.{}", crate::fact::digest(&id)));
    }
    let held = rig.bus.gate(&format!("get:{}", comments[1]));

    let story = async {
        held.reached().await;
        let standby = rig.standby().await;
        assert_eq!(standby["level"], "fail");
        let detail = standby["detail"].as_str().unwrap();
        assert!(detail.contains("evt.roles.done, at "), "{detail}");
        assert_eq!(*rig.tries.borrow(), 1);
        held.open();
        rig.tried(2).await;
        assert_eq!(rig.standby().await["level"], "ok");
        rig.stop.notify_one();
    };
    let (second, ()) = tokio::join!(rig.second(), story);
    assert_eq!(second.unwrap(), None, "stopped as a standby");
    assert!(rig.saved(DONE).await && rig.saved(&comments[1]).await);
    // What the first one saves itself is left to it.
    assert!(!rig.saved(&comments[0]).await);
    assert_eq!(rig.ingress.hub.doc_get(BLOCKED).await.unwrap(), known);
    assert_eq!(rig.state.lock().unwrap().posts, 0);
}

/// Neither has a saved place, and each finds the documents of the other in its way.
#[tokio::test(start_paused = true)]
async fn two_that_read_the_same_kind_at_once_both_go_on() {
    let rig = Rig::new();
    let bridge = json!({"unit":"bridge","identity":"bridge","per_host":true});
    rig.bus.rights(&bridge);
    rig.bus.grant("bridge", "evt.roles.>");
    let bridge = rig.bus.connect("bridge.host-a");
    let read = designer_read(receipts::DONE, "new", 0, "Here is the read.");
    bridge.publish(read_draft(read)).await.unwrap();
    let saved = format!("doc.forge.receipt.{}", crate::fact::digest(&"new"));
    let first = start(&rig.bus, &rig.state);
    // The first one is about to save the event, and later the place of a kind.
    for held in [saved.as_str(), "doc.forge.contract-read-done"] {
        rig.bus.drop_docs();
        let gate = rig.bus.gate(&format!("create:{held}"));
        let second = async {
            gate.reached().await;
            receipts::catch_up(&rig.ingress, missed::Which::New)
                .await
                .unwrap();
            assert!(rig.saved(held).await);
            gate.open();
        };
        let (loaded, ()) = tokio::join!(super::load(&first), second);
        loaded.unwrap();
        assert!(rig.saved("doc.forge.contract-read-done").await);
    }
}

#[tokio::test(start_paused = true)]
async fn an_address_that_is_free_or_cannot_be_bound_makes_no_standby() {
    let rig = Rig::new();
    *rig.taken.lock().unwrap() = None;
    assert_eq!(rig.second().await.unwrap(), Some("bound"));
    *rig.taken.lock().unwrap() = Some(ErrorKind::PermissionDenied);
    assert!(rig.second().await.is_err());
    assert!(rig.bus.stored().is_empty(), "no `up` of a standby");
}

#[test]
fn the_figures_have_bounds() {
    let figures = |text: &str| toml::from_str::<StandbyFigures>(text).unwrap().valid();
    assert_eq!(figures("").unwrap(), StandbyFigures::default());
    for wrong in [
        "look_again_ms = 0",
        "look_again_ms = 60001",
        "return_after_s = 0",
        "return_after_s = 301",
        "drain_s = 0",
        "drain_s = 61",
    ] {
        assert!(figures(wrong).is_err(), "{wrong}");
    }
}
