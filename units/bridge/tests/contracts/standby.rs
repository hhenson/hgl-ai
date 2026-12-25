//! Two bridges on one data directory (hgl-ai#4952): the second does nothing but
//! answer health until it has `bridge.lock`.
use super::outage::Away;
use super::*;
use kit::Hub;
use std::{
    fs::File,
    sync::{Arc, Mutex},
};
use tokio::{sync::oneshot, task::JoinHandle};

type Served = JoinHandle<anyhow::Result<()>>;

/// A run request that every bridge can answer.
fn gone() -> Value {
    json!({"turn":"gone","decision":{"action":"end"},"reason":"cancel"})
}

fn naks(hub: &MemoryHub, place: &Place) -> usize {
    let events = hub.events(place).into_iter();
    events.filter(|e| matches!(e, Ev::Nak(_))).count()
}

impl H {
    fn serve_on(&self, hub: Arc<dyn Hub>) -> (oneshot::Sender<()>, Served) {
        let (stop, stopped) = oneshot::channel::<()>();
        let stop_ = async { stopped.await.unwrap() };
        let (boot, id) = (self.p.clock.now(), Some(BOOT_ID.into()));
        let bridge = Bridge::serve(hub, self.opts.clone(), boot, id, stop_);
        (stop, tokio::spawn(bridge))
    }
    fn serve(&self) -> (oneshot::Sender<()>, Served) {
        self.serve_on(self.p.connect(&self.p.identity("bridge")))
    }
    /// `bridge.lock`, as another bridge has it.
    fn locked(&self) -> File {
        let file = File::create(self.opts.data_dir.join("bridge.lock")).unwrap();
        file.try_lock().unwrap();
        file
    }
    async fn ups(&self, count: usize) {
        let up = |hub: &MemoryHub| messages(hub, "evt.bridge.up").len() >= count;
        self.p.hub.until(up).await;
    }
    fn request(&mut self, name: &str, body: Value) -> (String, Place) {
        let id = self.p.ask("bridge", name, body).unwrap();
        let mut asked = self.p.hub.stored().into_iter().rev();
        let asked = asked.find(|s| s.decode().is_ok_and(|m| m.env.id == id));
        (id, asked.unwrap().place)
    }
    /// The reply to a request that a standby may give back any number of times.
    async fn reply(&self, (id, place): &(String, Place)) -> Value {
        let mut returned = 0;
        loop {
            let on = |hub: &MemoryHub| self.p.reply(id).is_some() || naks(hub, place) > returned;
            self.p.hub.until(on).await;
            if let Some(reply) = self.p.reply(id) {
                return reply.body;
            }
            returned = naks(&self.p.hub, place);
            self.p.clock.advance(chrono::Duration::seconds(1));
        }
    }
    fn inboxes(&self) -> usize {
        self.p.hub.note_readers("bridge").len()
    }
}

#[tokio::test(start_paused = true)]
async fn a_standby_answers_health_alone_until_it_has_the_lock() {
    let mut h = H::new(json!([hold()])).await;
    let other = h.locked();
    let (stop, served) = h.serve();
    h.ups(1).await;
    let note = h.send("waits").await;
    let run = h.request("run", gone());
    let bind = h.request("bind", json!({}));
    let health = h.request("health", json!({}));
    let health = h.reply(&health).await;
    let checks = health["value"]["checks"].as_array().unwrap();
    let standby = checks.iter().find(|c| c["name"] == "standby");
    assert_eq!(standby.unwrap()["level"], "ok", "{health}");

    // Its requests come in their order, so both were given to it before.
    for (id, place) in [&run, &bind] {
        assert_eq!(naks(&h.p.hub, place), 1);
        assert!(h.p.reply(id).is_none());
    }
    assert_eq!(h.inboxes(), 0);
    assert!(h.p.hub.events(&note).is_empty());
    let mut stored = h.p.hub.stored().into_iter();
    assert!(!stored.any(|s| s.subject.starts_with("evt.bridge.") && s.subject != "evt.bridge.up"));
    let writes = h.p.hub.writes();
    let mut own = writes.iter().filter(|w| w.name.starts_with("doc.bridge."));
    assert!(own.all(|w| w.name.starts_with("doc.bridge.alive.")));

    drop(other);
    h.state("held", Some(1)).await;
    assert_eq!(h.reply(&run).await["state"], "done");
    assert_eq!(h.reply(&bind).await["state"], "refused");
    // Both name the boot by its id.
    let ups = h.events("evt.bridge.up");
    assert_eq!(ups.len(), 2);
    assert!(ups.iter().all(|up| up.body["boot_id"] == BOOT_ID));
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_first_bridge_serves_beside_a_standby_which_serves_after_it() {
    let mut h = H::new(json!([hold()])).await;
    let (stop, first) = h.serve();
    h.state("held", Some(0)).await;
    let hub = Away::new(&h, false);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let called = calls.clone();
    hub.at(move |point, _| {
        called.lock().unwrap().push(point.to_owned());
        false
    });
    let (stop_second, second) = h.serve_on(Arc::new(hub));
    h.ups(2).await;
    h.send("waits").await;
    h.state("held", Some(1)).await;
    let run = h.request("run", gone());
    assert_eq!(h.reply(&run).await["state"], "done");
    assert_eq!(h.events("evt.bridge.note").len(), 1);
    let of_standby =
        |call: &String| call == "evt.bridge.up" || call.starts_with("doc.bridge.alive.");
    let calls = calls.lock().unwrap().clone();
    assert!(calls.iter().all(of_standby), "{calls:?}");

    let seen = h.events("evt.bridge.seat").len();
    stop.send(()).unwrap();
    first.await.unwrap().unwrap();
    h.ups(3).await;
    // The first one returned the note as it stopped.
    h.p.clock.advance(chrono::Duration::seconds(1));
    let holds = |m: &Message| m.body["held"]["queued"] == 1;
    h.p.hub
        .until(|hub| {
            let states = messages(hub, "evt.bridge.seat");
            states.iter().skip(seen).any(holds)
        })
        .await;
    let run = h.request("run", gone());
    assert_eq!(h.reply(&run).await["state"], "done");
    stop_second.send(()).unwrap();
    second.await.unwrap().unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_standby_and_leaves_the_lock_where_it_is() {
    let h = H::new(json!([hold()])).await;
    let _other = h.locked();
    let (stop, served) = h.serve();
    h.ups(1).await;
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
    assert_eq!(h.inboxes(), 0);
    assert_eq!(h.events("evt.bridge.up").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_standby_whose_start_then_fails_ends_with_the_error() {
    let h = H::new(json!([hold()])).await;
    let other = h.locked();
    let hub = Away::new(&h, false);
    hub.at(|point, _| point.starts_with("doc.bridge.drains."));
    let (_stop, served) = h.serve_on(Arc::new(hub));
    h.ups(1).await;
    drop(other);
    let ended = served.await.unwrap().unwrap_err();
    assert_eq!(kit::command::exit_code_for(&ended), 10, "{ended:#}");
}
