//! `[kit] ack_wait` and `retry` of the host file, and how a delivery is kept while the
//! unit's code runs on it (hgl-ai#8200). So the hub gives a request of a process that was
//! killed again after `ack_wait`, and what is worked on stays with its process, however
//! long that takes. An event or a note has the wait of its reader, `serial_ack_wait`.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use crate::clock::Clock;
use crate::hub::Delivery;
use crate::hub::nats::ACK_WAIT;
use crate::settings::Every;

/// Seconds. A unit that holds deliveries of its own extends them each minute.
const LEAST_ACK_WAIT: u64 = 90;

/// Seconds, where the host file does not say, and the most: units count on a message that
/// is tried again by then.
const RETRY: u64 = 30;

/// A third of the least wait, whatever this host's file says: the instances of a unit share
/// the durable of its requests, whose wait is that of the last one to open it.
pub(super) const BEAT: Duration = Duration::from_secs(LEAST_ACK_WAIT / 3);

/// Both as the service starts.
pub(super) struct Waits {
    pub ack_wait: Duration,
    pub retry: chrono::Duration,
}

impl Waits {
    /// A bad value gives a line in the log and the default.
    pub(super) fn read(file: Option<PathBuf>) -> Self {
        let most = ACK_WAIT.as_secs();
        let ack_wait = Every::new(file.clone(), "ack_wait", ACK_WAIT.as_secs(), most);
        let retry = Every::new(file, "retry", RETRY, RETRY);
        let secs = |mut every: Every| {
            if let Some(why) = every.reread() {
                tracing::warn!(%why, "starting");
            }
            every.secs
        };
        Self {
            ack_wait: Duration::from_secs(secs(ack_wait.at_least(LEAST_ACK_WAIT))),
            retry: chrono::Duration::from_std(Duration::from_secs(secs(retry)))
                .expect("seconds of a setting"),
        }
    }
}

/// Run `work`, all that the service does with `d`, and try to extend `d` at each [`BEAT`].
pub(super) fn kept<T>(
    clock: &dyn Clock,
    d: &Delivery,
    work: impl Future<Output = T>,
) -> impl Future<Output = T> {
    let failed = |error| tracing::warn!(place = %d.place(), %error, "could not keep a delivery");
    d.keep_while(clock, BEAT, failed, work)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::Value;

    use super::*;
    use crate::hub::memory::{Ev, MemoryHub};
    use crate::{Ctx, Draft, Handled, Hub, Message, Reply, Service, Unit};

    /// Reads a document, where a test holds it.
    struct Slow;

    #[async_trait]
    impl Unit for Slow {
        async fn handle(&self, ctx: &Ctx, _: &Message) -> Handled {
            drop(ctx.hub.doc_get("doc.worker.slow").await);
            Handled::Done
        }

        async fn request(&self, ctx: &Ctx, _: &Message) -> Reply {
            drop(ctx.hub.doc_get("doc.worker.slow").await);
            Reply::done()
        }
    }

    #[tokio::test]
    async fn a_handler_that_runs_keeps_its_delivery() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.worker.work", &["asker"]);
        let worker = Arc::new(hub.connect("worker"));
        let _running = Service::new("worker", "v1", worker.clone())
            .boot(clock.now(), None)
            .consume(&["evt.worker.x"])
            .start(Slow)
            .await
            .unwrap();
        let until = clock.now() + chrono::Duration::days(1);
        for request in [false, true] {
            let slow = hub.gate("get:doc.worker.slow");
            let asker = hub.connect("asker");
            let asked = match request {
                true => Some(tokio::spawn(async move {
                    let ask = Draft::new("req.worker.work", Value::Null);
                    asker.request(ask, until).await
                })),
                false => {
                    let event = Draft::new("evt.worker.x", Value::Null);
                    worker.publish(event).await.unwrap();
                    None
                }
            };
            slow.reached().await;
            let kind = if request {
                "req.worker.work"
            } else {
                "evt.worker.x"
            };
            let stored = hub.stored();
            let place = &stored.iter().find(|m| m.subject == kind).unwrap().place;
            assert_eq!(hub.progress_count(place), 0);
            // Past the longest wait, a beat in each part of the least one.
            for beats in 1..=12 {
                clock.advance(chrono::Duration::from_std(BEAT).unwrap());
                hub.until(|h| h.progress_count(place) == beats).await;
            }
            assert!(hub.events(place).is_empty());
            slow.open();
            hub.until(|h| h.events(place) == [Ev::Ack]).await;
            clock.advance(chrono::Duration::hours(1));
            if let Some(asked) = asked {
                asked.await.unwrap().unwrap();
            }
            assert_eq!(hub.progress_count(place), 12);
        }
    }

    /// Gets past no message, and answers once a test lets it.
    struct Blocked;

    #[async_trait]
    impl Unit for Blocked {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            Handled::Stuck("no way on".into())
        }

        async fn request(&self, ctx: &Ctx, _: &Message) -> Reply {
            drop(ctx.hub.doc_get("doc.worker.slow").await);
            Reply::done()
        }
    }

    /// Before the handler, as it is stuck, beside a request, and before its settlement.
    #[tokio::test]
    async fn a_delivery_is_kept_from_its_first_read_to_its_settlement() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.worker.work", &["asker"]);
        let worker = Arc::new(hub.connect("worker"));
        let beat = chrono::Duration::from_std(BEAT).unwrap();
        let read = hub.gate("get:doc.worker.stuck.one");
        let _running = Service::new("worker", "v1", worker.clone())
            .boot(clock.now(), None)
            .consume(&["evt.worker.x"])
            .retry(chrono::Duration::days(1))
            .start(Blocked)
            .await
            .unwrap();
        let event = Draft::new("evt.worker.x", Value::Null).id("one");
        let place = worker.publish(event).await.unwrap().place;
        read.reached().await;
        clock.advance(beat);
        hub.until(|h| h.progress_count(&place) == 1).await;
        read.open();
        // The service extends it once more as it marks it stuck.
        hub.until(|h| h.writes().iter().any(|w| w.name == "doc.worker.stuck.one"))
            .await;
        let marked = hub.progress_count(&place);
        assert_eq!(marked, 2);
        let slow = hub.gate("get:doc.worker.slow");
        let asker = hub.connect("asker");
        let until = clock.now() + chrono::Duration::hours(1);
        let asked = tokio::spawn(async move {
            let ask = Draft::new("req.worker.work", Value::Null);
            asker.request(ask, until).await
        });
        slow.reached().await;
        for beats in 1..=4 {
            clock.advance(beat);
            hub.until(|h| h.progress_count(&place) == marked + beats)
                .await;
        }
        slow.open();
        asked.await.unwrap().unwrap();
        // It waits for its next try alone. What was due meanwhile may come first.
        let marked = hub.progress_count(&place);
        clock.advance(beat);
        hub.until(|h| h.progress_count(&place) > marked).await;
        assert!(hub.events(&place).is_empty());
    }

    #[test]
    fn the_waits_are_the_host_files_within_their_bounds() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-keep").unwrap();
        let file = dir.path().join("host.toml");
        for (text, ack_wait, retry) in [
            ("", 300, 30),
            ("ack_wait = \"2m\"\nretry = \"5s\"", 120, 5),
            ("ack_wait = \"90s\"\nretry = \"1s\"", 90, 1),
            // Out of bounds, each by itself.
            ("ack_wait = \"89s\"\nretry = \"9s\"", 300, 9),
            ("ack_wait = \"301s\"\nretry = \"31s\"", 300, 30),
            ("ack_wait = 100\nretry = \"0s\"", 300, 30),
        ] {
            std::fs::write(&file, format!("[kit]\n{text}\n")).unwrap();
            let waits = Waits::read(Some(file.clone()));
            assert_eq!(waits.ack_wait, Duration::from_secs(ack_wait), "{text}");
            assert_eq!(waits.retry, chrono::Duration::seconds(retry), "{text}");
        }
        assert_eq!(Waits::read(None).ack_wait, ACK_WAIT);
    }
}
