//! A service that starts beside the one it replaces. Both read one consumer of requests,
//! so either can be given any of them: until it is opened, this one answers health alone
//! and gives the others back. It opens no consumer of events, which would take them from
//! the other. From the standbys of the bridge, the builder and the tester.
//!
//! setting Count return_after_s: 2 | file | rules: fallback for kit.return_after_s

use std::future::Future;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::{StreamExt, stream};
use tokio::sync::watch;

use crate::hub::nats::ACK_WAIT;
use crate::hub::{Deliveries, Result};
use crate::settings::{Count, Timing};
use crate::way::Check;

/// Seconds until the hub gives a returned request again, where the host file does not say.
const DEFAULT: u64 = 2;

/// At most the hub's own wait, after which an unreturned one comes again.
const SECONDS: RangeInclusive<u64> = 1..=ACK_WAIT.as_secs();

#[derive(Clone)]
pub(super) struct Standby {
    open: watch::Receiver<bool>,
    /// It was seen open, and stays so for requests, health and events alike.
    opened: Arc<AtomicBool>,
    /// `[kit] return_after_s` of the host file, or the rule over it.
    after: Arc<Mutex<Count>>,
}

impl Standby {
    pub(super) fn new(open: watch::Receiver<bool>, file: Option<PathBuf>, timing: Timing) -> Self {
        let after = Count::new(file, "return_after_s", DEFAULT, SECONDS).with_timing(timing);
        let this = Self {
            open,
            opened: Arc::default(),
            after: Arc::new(Mutex::new(after)),
        };
        // Read at once, so that a value that turns bad later leaves this one in force.
        this.after();
        this
    }

    pub(super) fn is_open(&self) -> bool {
        self.seen(&self.open.borrow())
    }

    /// Wait until this standby is open; pending forever if the opener is dropped first.
    pub(super) async fn wait_open(&self) {
        let mut open = self.open.clone();
        if open.wait_for(|open| self.seen(open)).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Whether it is open, with `open` as the sender has it now. Called while that value is
    /// borrowed: a change that follows wakes [`Self::messages`], which then finds it opened.
    fn seen(&self, open: &bool) -> bool {
        if *open {
            self.opened.store(true, Ordering::Release);
        }
        self.opened.load(Ordering::Acquire)
    }

    /// The wait in force, read again, and why it is not the file's.
    fn after(&self) -> (Duration, Option<String>) {
        let mut after = self.after.lock().unwrap_or_else(PoisonError::into_inner);
        let refused = after.reread();
        (Duration::from_secs(after.n), refused)
    }

    /// What health says of it until it is open.
    pub(super) fn checks(&self) -> Vec<Check> {
        let mut checks = vec![Check::ok("standby", "takes no work yet")];
        let fix = "mend [kit] return_after_s of the host file";
        let refused = self.after().1;
        checks.extend(refused.map(|why| Check::warn("return_after_s", why, fix)));
        checks
    }

    /// `given` with health, and what cannot be read, alone until it is open. Then all of it.
    pub(super) fn requests(&self, unit: &str, given: Deliveries) -> Deliveries {
        let (this, health) = (self.clone(), format!("req.{unit}.health"));
        let mine = given.filter_map(move |d| {
            // One that the kit cannot read is no work for either: the runner settles it.
            let own = |d: &crate::Delivery| {
                let m = d.message.as_ref();
                m.map_or(true, |m| m.env.kind == health)
            };
            let back = match d {
                Ok(d) if !this.is_open() && !own(&d) => Err((d, this.after().0)),
                d => Ok(d),
            };
            async move {
                let (d, after) = match back {
                    Ok(mine) => return Some(mine),
                    Err(back) => back,
                };
                // Dropped unsettled, it is given back once more, then without the wait. Where
                // that fails too, it comes again after the hub's own.
                if let Err(error) = d.nak(after).await {
                    tracing::warn!(place = %d.place(), %error, "cannot give a request back");
                }
                None
            }
        });
        mine.boxed()
    }

    /// The events of `consume`, which runs once it is open. Where that fails, its error
    /// ends the service.
    pub(super) fn messages(
        &self,
        consume: impl Future<Output = Result<Deliveries>> + Send + 'static,
    ) -> Deliveries {
        let (this, mut open) = (self.clone(), self.open.clone());
        let opened = async move {
            if open.wait_for(|open| this.seen(open)).await.is_err() {
                // Whoever could open it is gone.
                std::future::pending::<()>().await;
            }
            match consume.await {
                Ok(events) => events,
                Err(e) => stream::iter([Err(e)]).boxed(),
            }
        };
        stream::once(opened).flatten().boxed()
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::*;
    use crate::hub::memory::{Ev, MemoryHub};
    use crate::settings::TIMING_RULES;
    use crate::testing::hub_process::OwnedDir;
    use crate::{
        Clock, Ctx, Draft, Handled, Hub, Message, Place, Reply, Running, ScriptedClock, Service,
        Unit,
    };

    const EVENT: &str = "evt.worker.x";

    struct Worker;

    #[async_trait]
    impl Unit for Worker {
        async fn checks(&self, _: &Ctx) -> Vec<Check> {
            vec![Check::ok("own", "fine")]
        }
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            Handled::Done
        }
        async fn request(&self, _: &Ctx, _: &Message) -> Reply {
            Reply::value("worked".into())
        }
    }

    /// The hub in memory, and a host file that gives a request back for 7 s.
    struct Bench {
        hub: MemoryHub,
        clock: ScriptedClock,
        dir: OwnedDir,
        /// The service's connection, which its timing rules come over.
        worker: Arc<dyn Hub>,
        host: Option<&'static str>,
    }

    impl Bench {
        fn new() -> Self {
            Self::on(None)
        }

        /// The service runs on `host`, whose timing rules it then follows.
        fn on(host: Option<&'static str>) -> Self {
            let (hub, clock) = MemoryHub::scripted();
            let dir = OwnedDir::new("kit-standby").unwrap();
            let worker = Arc::new(hub.connect("worker"));
            let bench = Self {
                hub,
                clock,
                dir,
                worker,
                host,
            };
            bench.write("[kit]\nreturn_after_s = 7\n");
            bench
        }

        fn write(&self, text: &str) {
            std::fs::write(self.dir.path().join("host.toml"), text).unwrap();
        }

        async fn start(&self, open: &watch::Sender<bool>) -> Running {
            self.start_on(open, EVENT).await.unwrap()
        }

        async fn start_on(&self, open: &watch::Sender<bool>, event: &str) -> Result<Running> {
            self.service(open, event).start(Worker).await
        }

        fn service(&self, open: &watch::Sender<bool>, event: &str) -> Service {
            let mut service = Service::new("worker", "v1", self.worker.clone())
                .boot(self.clock.now(), self.host)
                .host_file(&self.dir.path().join("host.toml"))
                .consume(&[event])
                .standby(open.subscribe());
            // None of the test process's own: it would ask the unit's checks too.
            service.notify = None;
            service
        }

        /// Ask `kind` under `id`: the request's place.
        fn ask(&self, kind: &str, id: &str) -> Place {
            let draft = Draft::new(kind, json!({})).id(id);
            let (mut env, body) = draft.stamp("operator", &self.clock);
            env.until = Some(self.clock.now() + chrono::Duration::minutes(1));
            env.reply = Some(format!("_INBOX.operator.{id}"));
            let place = Place::new("REQ", 0);
            self.hub.inject(kind, Message { env, body, place }.encode())
        }

        fn reply(&self, id: &str) -> Value {
            let reply = self.hub.take_reply(&format!("_INBOX.operator.{id}"));
            reply.expect("answered").body["value"].clone()
        }

        /// The full `health.v1` value of a health reply.
        async fn health_value(&self, running: &mut Running, id: &str) -> Value {
            let place = self.ask("req.worker.health", id);
            running.wait(|s| s.settled.contains(&place)).await;
            self.reply(id)
        }

        /// The checks of health, each by its name and level.
        async fn health(&self, running: &mut Running, id: &str) -> Vec<(String, String)> {
            let text = |c: &Value, key: &str| c[key].as_str().unwrap().to_owned();
            let health = self.health_value(running, id).await;
            let checks = health["checks"].as_array().unwrap().iter();
            checks
                .map(|c| (text(c, "name"), text(c, "level")))
                .collect()
        }

        async fn publish(&self) -> Place {
            let event = Draft::new(EVENT, json!({}));
            self.hub
                .connect("worker")
                .publish(event)
                .await
                .unwrap()
                .place
        }
    }

    fn names(checks: &[(String, String)]) -> Vec<&str> {
        checks.iter().map(|c| c.0.as_str()).collect()
    }

    #[tokio::test]
    async fn until_it_is_opened_it_answers_health_alone_and_takes_no_event() {
        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let first = bench.publish().await;
        let mut running = bench.start(&open).await;
        let up = |s: &crate::hub::memory::Stored| s.subject == "evt.worker.up";
        assert!(bench.hub.stored().iter().any(up));

        let work = bench.ask("req.worker.work", "work");
        let skip = bench.ask("req.worker.override", "skip");
        let back = [Ev::Nak(Duration::from_secs(7))];
        let given_back = |h: &MemoryHub| [&work, &skip].iter().all(|p| h.events(p) == back);
        bench.hub.until(given_back).await;
        let checks = bench.health(&mut running, "before").await;
        assert_eq!(names(&checks)[..3], ["messages", "standby", "own"]);
        assert_eq!(checks[1].1, "ok");
        let status = running.status();
        assert_eq!(status.answered, ["before"]);
        assert!(status.handled.is_empty());

        // The process that it replaces has the events meanwhile, each given once.
        let other = bench.hub.connect("worker");
        let mut events = other.consume("worker", &[EVENT.into()]).await.unwrap();
        let event = events.next().await.unwrap().unwrap();
        assert_eq!((event.place(), event.delivered), (&first, 1));
        event.ack().await.unwrap();
        drop(events);

        open.send_replace(true);
        let second = bench.publish().await;
        running.wait(|s| !s.handled.is_empty()).await;
        assert_eq!(running.status().handled[0].0, second);
        assert!(running.status().settled.iter().all(|p| *p != work));
        bench.clock.advance(chrono::Duration::seconds(7));
        running.wait(|s| s.settled.contains(&work)).await;
        assert_eq!(bench.reply("work"), "worked");
        let checks = bench.health(&mut running, "after").await;
        assert!(!names(&checks).contains(&"standby"), "{checks:?}");
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn one_that_is_open_as_it_starts_is_no_standby() {
        let bench = Bench::new();
        let place = bench.publish().await;
        let mut running = bench.start(&watch::Sender::new(true)).await;
        running.wait(|s| !s.handled.is_empty()).await;
        assert_eq!(running.status().handled[0].0, place);
        let checks = bench.health(&mut running, "health").await;
        assert!(!names(&checks).contains(&"standby"), "{checks:?}");
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn once_opened_it_stays_open() {
        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let mut running = bench.start(&open).await;
        open.send_replace(true);
        bench.publish().await;
        running.wait(|s| s.handled.len() == 1).await;
        open.send_replace(false);
        let work = bench.ask("req.worker.work", "work");
        running.wait(|s| s.settled.contains(&work)).await;
        assert_eq!(bench.reply("work"), "worked");
        let checks = bench.health(&mut running, "health").await;
        assert!(!names(&checks).contains(&"standby"), "{checks:?}");
        bench.publish().await;
        running.wait(|s| s.handled.len() == 2).await;
        running.stop().await.unwrap();
    }

    /// Health or a request saw it open first, and the sender went back before the events'
    /// part looked.
    #[tokio::test]
    async fn the_events_open_where_another_part_saw_it_open() {
        let open = watch::Sender::new(false);
        let standby = Standby::new(open.subscribe(), None, Timing::default());
        let none = async { Ok(stream::empty().boxed()) };
        let mut events = standby.messages(none);
        assert!(futures::poll!(events.next()).is_pending());
        open.send_replace(true);
        assert!(standby.is_open());
        open.send_replace(false);
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn the_units_own_way_to_answer_is_not_asked_before_it_is_open() {
        struct Defers;

        #[async_trait]
        impl Unit for Defers {
            async fn answer_or_later(&self, _: &Ctx, _: &Message, _: Reply) -> Result<bool> {
                Ok(false)
            }
        }

        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let service = bench.service(&open, EVENT);
        let mut running = service.start(Defers).await.unwrap();
        let checks = bench.health(&mut running, "before").await;
        assert!(names(&checks).contains(&"standby"), "{checks:?}");
        open.send_replace(true);
        bench.ask("req.worker.health", "after");
        running.wait(|s| s.deferred == ["after"]).await;
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn health_begun_as_a_standby_is_answered_as_one() {
        #[derive(Clone, Default)]
        struct Slow {
            began: Arc<tokio::sync::Notify>,
            go: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl Unit for Slow {
            async fn checks(&self, _: &Ctx) -> Vec<Check> {
                self.began.notify_one();
                self.go.notified().await;
                Vec::new()
            }
            async fn answer_or_later(&self, _: &Ctx, _: &Message, _: Reply) -> Result<bool> {
                Ok(false)
            }
        }

        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let unit = Slow::default();
        let service = bench.service(&open, EVENT);
        let mut running = service.start(unit.clone()).await.unwrap();
        let place = bench.ask("req.worker.health", "health");
        unit.began.notified().await;
        open.send_replace(true);
        unit.go.notify_one();
        let done = |s: &crate::Status| s.settled.contains(&place) || !s.deferred.is_empty();
        let status = running.wait(done).await;
        assert!(status.deferred.is_empty());
        assert_eq!(bench.reply("health")["checks"][1]["name"], "standby");
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_read_is_settled_and_not_given_back() {
        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let running = bench.start(&open).await;
        let bad = bench.hub.inject("req.worker.work", b"no envelope".to_vec());
        bench.hub.until(|h| !h.events(&bad).is_empty()).await;
        assert_eq!(bench.hub.events(&bad), [Ev::Ack]);
        assert_eq!(running.status().unread, [bad]);
        running.stop().await.unwrap();
    }

    /// An ordinary start fails at once where the events cannot be read.
    #[tokio::test]
    async fn a_consumer_that_cannot_be_opened_then_ends_the_service() {
        let bench = Bench::new();
        bench.hub.reads("worker", &["evt.other.>".into()]);
        let open = watch::Sender::new(false);
        let running = bench.start_on(&open, "evt.lander.x").await.unwrap();
        open.send_replace(true);
        assert!(running.join().await.is_err());
        assert!(bench.start_on(&open, "evt.lander.x").await.is_err());
    }

    #[tokio::test]
    async fn one_that_nobody_can_open_any_more_stays_a_standby_and_stops() {
        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let mut running = bench.start(&open).await;
        drop(open);
        let work = bench.ask("req.worker.work", "work");
        bench.hub.until(|h| !h.events(&work).is_empty()).await;
        assert_eq!(bench.hub.events(&work), [Ev::Nak(Duration::from_secs(7))]);
        let checks = bench.health(&mut running, "health").await;
        assert!(names(&checks).contains(&"standby"), "{checks:?}");
        running.stop().await.unwrap();
    }

    /// Without the rule it takes the host file's wait, and again once the rule is gone.
    #[tokio::test]
    async fn the_wait_of_the_rules_goes_before_the_host_files() {
        let bench = Bench::on(Some("test-host"));
        let (rules, timing) = (bench.hub.connect("rules"), bench.worker.kit_timing());
        let open = watch::Sender::new(false);
        let running = bench.start(&open).await;
        let returned = async |id: &str| {
            let place = bench.ask("req.worker.work", id);
            bench.hub.until(|h| !h.events(&place).is_empty()).await;
            bench.hub.events(&place)
        };
        let after = |secs| [Ev::Nak(Duration::from_secs(secs))];
        assert_eq!(returned("before").await, after(7));

        // `stop_for` shows that the rules are in force, also where the wait is not read.
        let value = json!({"kit": {
            "return_after_s": {"test-host": 30, "other-host": 40},
            "stop_for": {"test-host": 20}
        }});
        let rev = rules.doc_create(TIMING_RULES, value).await.unwrap();
        timing.until("stop_for", Some(20)).await;
        assert_eq!(returned("ruled").await, after(30));

        rules.doc_delete(TIMING_RULES, rev).await.unwrap();
        timing.until("stop_for", None).await;
        assert_eq!(returned("removed").await, after(7));
        running.stop().await.unwrap();
    }

    #[test]
    fn a_bad_wait_keeps_the_last_good_one_and_says_so() {
        let bench = Bench::new();
        let open = watch::Sender::new(false);
        let file = bench.dir.path().join("host.toml");
        let standby = Standby::new(open.subscribe(), Some(file), Timing::default());
        for bad in ["0", "301", "\"7s\""] {
            bench.write(&format!("[kit]\nreturn_after_s = {bad}\n"));
            assert_eq!(standby.after().0, Duration::from_secs(7), "{bad}");
            let checks = standby.checks();
            assert_eq!(checks[1].name, "return_after_s");
            assert!(checks[1].detail.ends_with("; in force: 7"), "{checks:?}");
        }
        bench.write("[kit]\n");
        assert_eq!(standby.after(), (Duration::from_secs(DEFAULT), None));
        assert_eq!(standby.checks().len(), 1);
    }

    #[tokio::test]
    async fn default_unit_omits_health_standby_including_under_service_standby() {
        let contracts = [crate::testing::data::contracts()];
        let bench = Bench::new();

        // Ordinary service with a default Unit omits `standby`.
        let mut plain = Service::new("worker", "v1", Arc::new(bench.hub.connect("worker")))
            .boot(bench.clock.now(), None)
            .host_file(&bench.dir.path().join("host.toml"));
        plain.notify = None;
        let mut running = plain.start(Worker).await.unwrap();
        let value = bench.health_value(&mut running, "plain").await;
        assert!(value.get("standby").is_none(), "{value}");
        assert_eq!(
            crate::testing::contract::check(&contracts, "health.v1", &value),
            Vec::<String>::new()
        );
        running.stop().await.unwrap();

        // Service::standby with a default Unit also omits `standby` before and after opening.
        let open = watch::Sender::new(false);
        let mut running = bench.start(&open).await;
        let before = bench.health_value(&mut running, "before").await;
        assert!(before.get("standby").is_none(), "{before}");
        assert!(
            before["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == "standby"),
            "{before}"
        );
        assert_eq!(
            crate::testing::contract::check(&contracts, "health.v1", &before),
            Vec::<String>::new()
        );
        open.send_replace(true);
        let after = bench.health_value(&mut running, "after").await;
        assert!(after.get("standby").is_none(), "{after}");
        assert_eq!(
            crate::testing::contract::check(&contracts, "health.v1", &after),
            Vec::<String>::new()
        );
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn unit_standby_reports_true_then_false_with_the_same_id() {
        struct Handoff {
            standby: Arc<AtomicBool>,
        }

        #[async_trait]
        impl Unit for Handoff {
            fn standby(&self) -> Option<bool> {
                Some(self.standby.load(Ordering::Acquire))
            }
        }

        let contracts = [crate::testing::data::contracts()];
        let bench = Bench::new();
        let standby = Arc::new(AtomicBool::new(true));
        let mut service = Service::new("worker", "v1", Arc::new(bench.hub.connect("worker")))
            .boot(bench.clock.now(), None)
            .host_file(&bench.dir.path().join("host.toml"));
        service.notify = None;
        let mut running = service
            .start(Handoff {
                standby: standby.clone(),
            })
            .await
            .unwrap();

        let before = bench.health_value(&mut running, "before").await;
        assert_eq!(before["standby"], json!(true));
        assert_eq!(
            crate::testing::contract::check(&contracts, "health.v1", &before),
            Vec::<String>::new()
        );

        standby.store(false, Ordering::Release);
        let after = bench.health_value(&mut running, "after").await;
        assert_eq!(after["standby"], json!(false));
        assert_eq!(after["id"], before["id"]);
        assert!(before["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(
            crate::testing::contract::check(&contracts, "health.v1", &after),
            Vec::<String>::new()
        );
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn health_reads_unit_standby_before_checks_begin() {
        #[derive(Clone)]
        struct TransitionDuringChecks {
            standby: Arc<AtomicBool>,
            began: Arc<tokio::sync::Notify>,
            go: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl Unit for TransitionDuringChecks {
            fn standby(&self) -> Option<bool> {
                Some(self.standby.load(Ordering::Acquire))
            }

            async fn checks(&self, _: &Ctx) -> Vec<Check> {
                self.began.notify_one();
                self.go.notified().await;
                Vec::new()
            }
        }

        let bench = Bench::new();
        let unit = TransitionDuringChecks {
            standby: Arc::new(AtomicBool::new(true)),
            began: Arc::new(tokio::sync::Notify::new()),
            go: Arc::new(tokio::sync::Notify::new()),
        };
        let mut service = Service::new("worker", "v1", Arc::new(bench.hub.connect("worker")))
            .boot(bench.clock.now(), None)
            .host_file(&bench.dir.path().join("host.toml"));
        service.notify = None;
        let mut running = service.start(unit.clone()).await.unwrap();

        let place = bench.ask("req.worker.health", "during");
        unit.began.notified().await;
        unit.standby.store(false, Ordering::Release);
        unit.go.notify_one();
        running.wait(|s| s.settled.contains(&place)).await;
        assert_eq!(bench.reply("during")["standby"], json!(true));
        running.stop().await.unwrap();
    }
}
