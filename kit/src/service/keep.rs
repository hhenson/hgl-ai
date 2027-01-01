//! `[kit] ack_wait` and `retry` of the host file, and how a delivery is kept while the
//! unit's code runs on it (hgl-ai#8200). So the hub gives a message of a process that was
//! killed again after `ack_wait`, and one that is worked on stays with its process,
//! however long that takes.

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
/// a durable, whose wait is that of the last one to open it.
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
            ack_wait: Duration::from_secs(secs(ack_wait.least(LEAST_ACK_WAIT))),
            retry: chrono::Duration::from_std(Duration::from_secs(secs(retry)))
                .expect("seconds of a setting"),
        }
    }
}

/// Run `work` on the message of `d`, and tell the hub at each [`BEAT`] that it goes on. A
/// beat that fails is logged: the next one may reach the hub in time.
pub(super) fn kept<'a, T: 'a>(
    clock: &'a dyn Clock,
    d: &'a Delivery,
    work: impl Future<Output = T> + 'a,
) -> impl Future<Output = T> + 'a {
    // Boxed before the loop has it, or each caller holds the unit's whole work twice.
    let mut work = Box::pin(work);
    async move {
        loop {
            let beat = clock.now() + BEAT;
            let extend = async {
                clock.until(beat).await;
                d.in_progress().await
            };
            tokio::select! {
                biased;
                done = &mut work => return done,
                extended = extend => if let Err(error) = extended {
                    tracing::warn!(place = %d.place(), %error, "could not keep a delivery");
                }
            }
        }
    }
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
