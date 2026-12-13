//! The daily release-back subscriber (FORGE-7, hgl-ai#923).

use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, TickClock, TickDelivery, TickMessage, TickSubscriber, UtcClock};
use hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK;
use serde::{Deserialize, Serialize};

use super::port::ConfiguredProviders;
use super::promote::{BusAlerts, PassOpts, PassOutcome, pass_with_tick};
use super::store::BusReleaseStore;
use super::{History, PrepareOpts, repo_pins_from_settings};
use crate::{Result, Settings, guard::Guard, invalid};

const RETRY: Duration = Duration::from_secs(15);

/// A pass is complete when it has no attempt to resume. A manual pass can also finish
/// that attempt while the subscriber is down. Both writes hold the same release lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ScheduledPass {
    tick: String,
    published_at: DateTime<Utc>,
    stream_seq: u64,
    attempt: Option<String>,
}

impl ScheduledPass {
    pub(super) fn new(tick: ScheduledTick<'_>, attempt: Option<String>) -> Self {
        Self {
            tick: tick.id.to_owned(),
            published_at: tick.published_at,
            stream_seq: tick.stream_seq,
            attempt,
        }
    }

    pub(super) fn handled(&self, tick: ScheduledTick<'_>, active_attempt: Option<&str>) -> bool {
        if self.tick == tick.id {
            return self.attempt.is_none() || self.attempt.as_deref() != active_attempt;
        }
        // An older delivery can still be running on another watcher after an ack. The
        // publication timestamp also allows sequences to start over after stream recreation.
        (tick.published_at, tick.stream_seq) <= (self.published_at, self.stream_seq)
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScheduledTick<'a> {
    id: &'a str,
    published_at: DateTime<Utc>,
    stream_seq: u64,
    not_after: i64,
    clock: &'a dyn TickClock,
}

impl<'a> ScheduledTick<'a> {
    #[cfg(test)]
    #[cfg(feature = "integration-tests")]
    pub(super) fn scripted(id: &'a str, at: DateTime<Utc>, clock: &'a dyn TickClock) -> Self {
        Self {
            id,
            published_at: at,
            stream_seq: 1,
            not_after: at.timestamp() + 300,
            clock,
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.clock.now_secs() > self.not_after
    }

    pub(super) fn from_delivery(
        delivery: &'a TickDelivery<impl TickMessage>,
        clock: &'a dyn TickClock,
    ) -> Self {
        Self {
            id: delivery.event_id(),
            published_at: delivery.published_at(),
            stream_seq: delivery.stream_seq(),
            not_after: delivery.not_after_secs(),
            clock,
        }
    }
}

/// Serve the fleet-wide `release-back` schedule. Only explicit `[release.repos]`
/// entries participate. The schedule itself is registered by the operator.
pub async fn watch(
    bus: &Bus,
    settings: &Settings,
    providers: &ConfiguredProviders,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    watch_with_refresh(bus, settings, providers, async || Ok(()), shutdown).await
}

/// Refresh both forge credentials before using them on a fresh delivery or redelivery.
pub async fn watch_with_refresh(
    bus: &Bus,
    settings: &Settings,
    providers: &ConfiguredProviders,
    refresh: impl AsyncFn() -> Result<()>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let config = settings
        .release_config
        .as_ref()
        .filter(|c| !c.repos.is_empty())
        .ok_or_else(|| invalid("configure [release.repos] before watching release-back ticks"))?;
    for repo in config.repos.keys() {
        crate::bump::check_repo(repo)?;
    }
    let store = BusReleaseStore::new(bus);
    let alerts = BusAlerts { bus, settings };
    let guard = Guard::new(Some(bus), None);
    let holder = format!("release-back-scheduler:{}", settings.host);
    let repo_pins = repo_pins_from_settings(settings);
    let known_owners: Vec<_> = providers.known_owners.iter().map(String::as_str).collect();
    let mut subscriber =
        TickSubscriber::durable(bus, SCHEDULE_RELEASE_BACK, [SCHEDULE_RELEASE_BACK]).await?;
    tracing::info!("watching {SCHEDULE_RELEASE_BACK} ticks");

    tokio::pin!(shutdown);
    loop {
        let delivery = tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            tick = subscriber.next(Duration::from_secs(30)) => tick?,
        };
        let Some(delivery) = delivery else { continue };
        dispatch(&delivery, &UtcClock, &refresh, async |tick| {
            let mut retry = false;
            for repo in config.repos.keys() {
                if tick.expired() {
                    break;
                }
                let result = async {
                    guard.check("a scheduled release-back pass").await?;
                    let now = DateTime::from_timestamp(tick.clock.now_secs(), 0)
                        .expect("valid UTC timestamp");
                    let prepare = PrepareOpts::from_settings(
                        settings,
                        repo,
                        History::Full,
                        now,
                        &known_owners,
                        &repo_pins,
                    )?;
                    let opts = PassOpts::from_settings(settings, bus, prepare, &holder);
                    Box::pin(pass_with_tick(
                        &providers.fork,
                        &providers.public,
                        &providers.public,
                        &store,
                        &alerts,
                        &opts,
                        Some(tick),
                    ))
                    .await
                }
                .await;
                match result {
                    Ok(outcome @ (PassOutcome::Failed { .. } | PassOutcome::Stopped(_))) => {
                        tracing::warn!(%repo, ?outcome, "scheduled release-back pass");
                    }
                    Ok(outcome) => tracing::info!(%repo, ?outcome, "scheduled release-back pass"),
                    Err(error) => {
                        tracing::warn!(%repo, %error, "scheduled release-back will retry");
                        retry = true;
                    }
                }
            }
            retry
        })
        .await?;
    }
}

pub(super) async fn dispatch(
    delivery: &TickDelivery<impl TickMessage>,
    clock: &dyn TickClock,
    refresh: impl AsyncFnOnce() -> Result<()>,
    mut run: impl AsyncFnMut(ScheduledTick<'_>) -> bool,
) -> Result<()> {
    let tick = ScheduledTick::from_delivery(delivery, clock);
    // The underlying pull may have waited after sampling the subscriber's clock.
    let retry = if tick.expired() {
        false
    } else if let Err(error) = refresh().await {
        tracing::warn!(%error, "release credentials unavailable; will retry tick");
        true
    } else {
        !tick.expired() && run(tick).await
    };
    if retry && !tick.expired() {
        delivery.nak(RETRY).await?;
    } else {
        delivery.ack().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use hgl_ai_bus::{ScriptedClock, TickSource};
    use hgl_ai_proto::timer::secs_to_stamp;
    use hgl_ai_proto::{Event, EventKind, TickEvent};

    use super::*;

    struct Message {
        seq: u64,
        payload: Vec<u8>,
        processed: Arc<Mutex<Vec<(u64, bool)>>>,
    }

    impl TickMessage for Message {
        fn seq(&self) -> u64 {
            self.seq
        }

        fn subject(&self) -> &str {
            "hgl.events.tick"
        }

        fn published_at(&self) -> DateTime<Utc> {
            DateTime::from_timestamp(10, 0).unwrap()
        }

        fn payload(&self) -> &[u8] {
            &self.payload
        }

        async fn ack(&self) -> hgl_ai_bus::Result<()> {
            self.processed.lock().unwrap().push((self.seq, true));
            Ok(())
        }

        async fn nak(&self, _: Duration) -> hgl_ai_bus::Result<()> {
            self.processed.lock().unwrap().push((self.seq, false));
            Ok(())
        }
    }

    struct Source(VecDeque<Message>);

    impl TickSource for Source {
        type Msg = Message;

        fn is_durable(&self) -> bool {
            true
        }

        fn cursor(&self) -> Option<u64> {
            None
        }

        async fn next_raw(&mut self, _: Duration) -> hgl_ai_bus::Result<Option<Message>> {
            Ok(self.0.pop_front())
        }
    }

    #[tokio::test]
    async fn dispatch_accepts_manual_ticks_and_rechecks_freshness_after_pull() {
        let processed = Arc::new(Mutex::new(Vec::new()));
        let message = |seq, schedule: &str, not_after, manual| {
            let mut event = Event::new(
                format!("tick-{seq}"),
                secs_to_stamp(10),
                "scheduler".into(),
                EventKind::Tick,
            );
            event.tick = Some(TickEvent {
                schedule: schedule.into(),
                seq,
                due: secs_to_stamp(10),
                not_after: secs_to_stamp(not_after),
                manual,
            });
            Message {
                seq,
                payload: serde_json::to_vec(&event).unwrap(),
                processed: Arc::clone(&processed),
            }
        };
        let source = Source(VecDeque::from([
            message(1, "unrelated", 30, false),
            message(2, SCHEDULE_RELEASE_BACK, 11, false),
            message(3, SCHEDULE_RELEASE_BACK, 12, false),
            message(4, SCHEDULE_RELEASE_BACK, 30, true),
            message(4, SCHEDULE_RELEASE_BACK, 30, true),
            message(4, SCHEDULE_RELEASE_BACK, 30, true),
            message(4, SCHEDULE_RELEASE_BACK, 30, true),
        ]));
        let clock = ScriptedClock::new(12);
        let mut subscriber =
            TickSubscriber::with_parts(source, clock.clone(), [SCHEDULE_RELEASE_BACK]).unwrap();
        let last_fresh = subscriber.next(Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(last_fresh.seq(), 3);
        clock.advance(1);
        dispatch(
            &last_fresh,
            &clock,
            async || panic!("minted on expired tick"),
            async |_| panic!("expired after pulling"),
        )
        .await
        .unwrap();
        for (mint_ok, pass_retries) in [(false, false), (true, true), (true, false)] {
            let manual = subscriber.next(Duration::ZERO).await.unwrap().unwrap();
            assert!(manual.is_manual());
            dispatch(
                &manual,
                &clock,
                async || {
                    mint_ok
                        .then_some(())
                        .ok_or_else(|| invalid("fixture mint failed"))
                },
                async |tick| {
                    assert!(mint_ok, "used old credentials after mint failed");
                    assert_eq!(tick.id, "tick-4");
                    pass_retries
                },
            )
            .await
            .unwrap();
        }
        assert!(subscriber.next(Duration::ZERO).await.unwrap().is_none());
        assert_eq!(
            *processed.lock().unwrap(),
            [
                (1, true),
                (2, true),
                (3, true),
                (4, false),
                (4, false),
                (4, true),
                (4, true)
            ]
        );
    }

    #[test]
    fn a_redelivery_resumes_only_its_still_active_attempt() {
        let clock = ScriptedClock::new(12);
        let tick = ScheduledTick {
            id: "tick-a",
            published_at: DateTime::from_timestamp(10, 0).unwrap(),
            stream_seq: 50,
            not_after: 30,
            clock: &clock,
        };
        let active = ScheduledPass::new(tick, Some("candidate".into()));
        assert!(!active.handled(tick, Some("candidate")));
        assert!(active.handled(tick, None));
        assert!(active.handled(tick, Some("subsequent-candidate")));
        let completed = ScheduledPass::new(tick, None);
        assert!(completed.handled(tick, Some("candidate")));
        assert!(completed.handled(
            ScheduledTick {
                id: "older",
                stream_seq: 49,
                ..tick
            },
            None
        ));
        let after_reprovision = ScheduledTick {
            id: "new-tick",
            published_at: DateTime::from_timestamp(11, 0).unwrap(),
            stream_seq: 1,
            ..tick
        };
        assert!(!completed.handled(after_reprovision, None));
    }
}
