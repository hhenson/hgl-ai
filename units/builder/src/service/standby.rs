//! A builder that starts beside the one it replaces (hgl-ai#4090), or that has
//! `builder.lock` and is still reading the working copies and state (hgl-ai#5257). The kit's
//! [`hgl_ai_kit::Service::standby`] keeps it up and healthy with no work until startup
//! finishes; [`Late`] fills in the unit once the lane is ready.
use super::Builder;
use async_trait::async_trait;
use hgl_ai_kit::{
    Check, Ctx, Handled, HubError, Message, Override, Reply, Unit, WayOutcome, hub::Result,
};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

const NO_WORK: &str = "no build until the other builder takes no more work";
const STARTING: &str = "reads the working copies";
const STARTING_WORK: &str = "no build until startup finishes";

/// Wait for the lock on `path`. If nobody waits any longer, it is let go.
#[cfg(test)]
pub(crate) async fn lock(
    path: std::path::PathBuf,
) -> std::io::Result<hgl_ai_kit::standby::FileLock> {
    hgl_ai_kit::standby::FileLock::wait(path).await
}

/// The unit of a service that can start before its builder, which needs the lane.
#[derive(Clone, Default)]
pub(crate) struct Late {
    builder: Arc<OnceLock<Builder>>,
    /// This builder holds `builder.lock` and is reading the working copies and state.
    starting: Arc<AtomicBool>,
}

impl Late {
    /// `starting`: this builder already holds `builder.lock`; `false` while another holds it.
    pub(crate) fn new(starting: bool) -> Self {
        Self {
            builder: Arc::new(OnceLock::new()),
            starting: Arc::new(AtomicBool::new(starting)),
        }
    }

    /// The other builder takes no more work and this one holds `builder.lock`.
    pub(crate) fn starting(&self) {
        self.starting.store(true, Ordering::Release);
    }

    /// The builder has started. Called once.
    pub(crate) fn begin(&self, builder: Builder) {
        let _ = self.builder.set(builder);
    }

    fn no_work(&self) -> &'static str {
        if self.starting.load(Ordering::Acquire) {
            STARTING_WORK
        } else {
            NO_WORK
        }
    }
}

#[async_trait]
impl Unit for Late {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        if let Some(builder) = self.builder.get() {
            return builder.checks(ctx).await;
        }
        if self.starting.load(Ordering::Acquire) {
            vec![Check::ok("starting", STARTING)]
        } else {
            // The kit's `Service::standby` supplies the `standby` check.
            Vec::new()
        }
    }
    async fn request_host(&self, ctx: &Ctx, m: &Message) -> Result<Option<String>> {
        match self.builder.get() {
            Some(builder) => builder.request_host(ctx, m).await,
            // `Service::standby` lets none through. An error leaves it to the hub.
            None => Err(HubError::Invalid(self.no_work().into())),
        }
    }
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        match self.builder.get() {
            Some(builder) => builder.request(ctx, m).await,
            None => Reply::refused(self.no_work()),
        }
    }
    async fn answer(&self, ctx: &Ctx, m: &Message, reply: Reply) -> Result<()> {
        match self.builder.get() {
            Some(builder) => builder.answer(ctx, m, reply).await,
            None => ctx.hub.answer(m, reply.body(&m.env.id)).await,
        }
    }
    async fn answer_or_later(&self, ctx: &Ctx, m: &Message, reply: Reply) -> Result<bool> {
        match self.builder.get() {
            Some(builder) => builder.answer_or_later(ctx, m, reply).await,
            None => self.answer(ctx, m, reply).await.map(|()| true),
        }
    }
    async fn way(&self, ctx: &Ctx, m: &Message, ov: &Override) -> WayOutcome {
        match self.builder.get() {
            Some(builder) => builder.way(ctx, m, ov).await,
            None => WayOutcome::Refused(self.no_work().into()),
        }
    }
    async fn way_or_later(&self, ctx: &Ctx, m: &Message, ov: &Override) -> Option<WayOutcome> {
        match self.builder.get() {
            Some(builder) => builder.way_or_later(ctx, m, ov).await,
            None => Some(WayOutcome::Refused(self.no_work().into())),
        }
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        match self.builder.get() {
            Some(builder) => builder.handle(ctx, m).await,
            None => Handled::Stuck(self.no_work().into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::{Ev, MemoryHub};
    use hgl_ai_kit::standby::FileLock;
    use hgl_ai_kit::{Answer, Clock, Draft, Hub};
    use serde_json::json;
    use tokio::sync::watch;

    #[tokio::test]
    async fn standby_trims_recovered_history_after_ack_and_keeps_newer_writes() {
        struct Recover(AtomicBool);

        #[async_trait]
        impl Unit for Recover {
            async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
                if self.0.swap(false, Ordering::Relaxed) {
                    Handled::Stuck("waiting to recover".into())
                } else {
                    Handled::Done
                }
            }
        }

        let (memory, clock) = MemoryHub::scripted();
        memory.rights(&crate::rights(false));
        let writer = Arc::new(memory.connect("builder"));
        let dir = tempfile::tempdir().unwrap();
        let (open, live) = watch::channel(false);
        let event = "evt.lander.landed";
        let sent = memory
            .connect("lander")
            .publish(Draft::new(event, json!({})))
            .await
            .unwrap();
        let ack = memory.gate(&format!("ack:{}", sent.place));
        let name = format!("doc.builder.stuck.{}", sent.id);
        let retry = chrono::Duration::seconds(30);
        let mut service = hgl_ai_kit::Service::new("builder", "v1", writer.clone())
            .boot(clock.now(), None)
            .started(clock.now())
            .host_file(&dir.path().join("host.toml"))
            .consume(&[event])
            .retry(retry)
            .standby(live)
            .start(Recover(AtomicBool::new(true)))
            .await
            .unwrap();
        open.send_replace(true);

        service.wait(|s| s.stuck.is_some()).await;
        let stuck = writer.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(stuck.value["hold"], "stuck");
        clock.advance(retry);
        ack.reached().await;
        let past = writer.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(past.value["hold"], "past");
        assert_eq!(
            writer.doc_get_at(&name, stuck.revision).await.unwrap(),
            Some(stuck.clone())
        );

        let mut value = past.value.clone();
        value["why"] = json!("newer write");
        let newer = writer
            .doc_update(&name, value, past.revision)
            .await
            .unwrap();
        let current = writer.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(current.revision, newer);
        ack.open();
        service.wait(|s| !s.handled.is_empty()).await;

        assert!(
            writer
                .doc_get_at(&name, stuck.revision)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            writer.doc_get_at(&name, past.revision).await.unwrap(),
            Some(past)
        );
        assert_eq!(writer.doc_get(&name).await.unwrap(), Some(current));
        service.stop().await.unwrap();
    }

    /// A wait that is given up does not keep the lock that it then gets.
    #[tokio::test]
    async fn the_lock_is_waited_for_and_not_kept_by_a_wait_that_is_given_up() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.lock");
        let a = FileLock::try_lock(&p).unwrap().unwrap();
        let mut given_up = Box::pin(lock(p.clone()));
        assert!(futures::poll!(&mut given_up).is_pending());
        drop(given_up);
        let mut b = Box::pin(lock(p.clone()));
        assert!(futures::poll!(&mut b).is_pending());
        drop(a);
        let _b = b.await.unwrap();
        assert!(FileLock::try_lock(&p).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_a_standby_returned_is_its_own_once_it_is_opened() {
        let (memory, clock) = MemoryHub::scripted();
        memory.rights(&crate::rights(false));
        memory.only("req.builder.health", &["operator"]);
        memory.unit("bridge", "bridge", true);
        let dir = tempfile::tempdir().unwrap();
        let (open, live) = watch::channel(false);
        let unit = Late::new(false);
        let mut service = Builder::service(Arc::new(memory.connect("builder")))
            .boot(clock.now(), None)
            .started(clock.now())
            .host_file(&dir.path().join("host.toml"))
            .standby(live)
            .start(unit.clone())
            .await
            .unwrap();

        let bridge = memory.connect("bridge.host-a");
        let until = clock.now() + chrono::Duration::hours(1);
        let ask = json!({"id":"20261218-163500-4c2a19","step":null});
        let ask = Draft::new("req.builder.log", ask);
        let asked = tokio::spawn(async move { bridge.request(ask, until).await });
        let is_log = |s: &hgl_ai_kit::hub::memory::Stored| s.subject == "req.builder.log";
        memory.until(|h| h.stored().iter().any(is_log)).await;
        let place = memory.stored().into_iter().find(is_log).unwrap().place;
        memory
            .until(|h| h.events(&place) == [Ev::Nak(std::time::Duration::from_secs(2))])
            .await;

        let operator = memory.connect("operator");
        let health = async || {
            let ask = Draft::new("req.builder.health", json!({}));
            let Answer::Reply(reply) = operator.request(ask, until).await.unwrap() else {
                panic!("no health reply")
            };
            let (_, reply) = Reply::of(&reply.body).unwrap();
            let checks = reply.value.unwrap()["checks"].as_array().unwrap().clone();
            checks
                .into_iter()
                .map(|c| c["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let names = health().await;
        assert_eq!(names.iter().filter(|n| n.as_str() == "standby").count(), 1);
        assert!(!names.iter().any(|n| n == "starting"));

        unit.starting();
        let names = health().await;
        assert_eq!(names.iter().filter(|n| n.as_str() == "standby").count(), 1);
        assert!(names.iter().any(|n| n == "starting"));

        open.send_replace(true);
        assert!(!service.status().settled.contains(&place));
        clock.advance(chrono::Duration::seconds(2));
        service.wait(|s| s.settled.contains(&place)).await;
        let Answer::Reply(reply) = asked.await.unwrap().unwrap() else {
            panic!("expected reply once opened")
        };
        let (_, reply) = Reply::of(&reply.body).unwrap();
        assert_eq!(reply.state, hgl_ai_kit::State::Refused);
        service.stop().await.unwrap();
    }

    /// hgl-ai#5257
    #[tokio::test]
    async fn late_reports_starting_once_lock_is_held_until_the_builder_begins() {
        let (memory, _) = MemoryHub::scripted();
        let ctx = Ctx {
            unit: "builder".into(),
            hub: Arc::new(memory.connect("builder")),
        };
        let standby = Late::new(false);
        assert!(standby.checks(&ctx).await.is_empty());
        standby.starting();
        assert_eq!(
            standby.checks(&ctx).await,
            [Check::ok("starting", STARTING)]
        );
        let starting = Late::new(true);
        assert_eq!(
            starting.checks(&ctx).await,
            [Check::ok("starting", STARTING)]
        );
    }
}
