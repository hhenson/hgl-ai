//! Each operation has its own budget. Unrelated traffic cannot mask a stuck call.
use super::*;
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub(super) struct Recovery {
    first: Duration,
    cap: Duration,
    limit: Duration,
    pub serial_wait: Duration,
    pub progress: Duration,
}

impl Recovery {
    pub fn read(file: Option<PathBuf>) -> Self {
        let seconds = |key, default, max| {
            let mut setting = Every::new(file.clone(), key, default, max);
            if let Some(why) = setting.reread() {
                tracing::warn!(%why, "hub recovery");
            }
            Duration::from_secs(setting.secs)
        };
        // Stay well within the layout's one-day duplicate window.
        let limit = seconds("hub_away", 60, 3600);
        let cap = seconds("hub_retry_max", 8, 60).min(limit / 2);
        let first = seconds("hub_retry", 1, 60).min(cap);
        // Shortening the wait is a second rollout step. Even an idle
        // consumer can have a legacy process about to pull.
        let serial_wait = seconds("serial_ack_wait", ACK_WAIT.as_secs(), ACK_WAIT.as_secs());
        let progress = seconds("serial_progress", 5, 100).min(serial_wait / 3);
        Self {
            first,
            cap,
            limit,
            serial_wait,
            progress,
        }
    }

    /// Never cut a wait already granted to a holder or a queued pull.
    pub fn wait_for(self, current: Duration, pending: usize, waiting: usize) -> Duration {
        if pending != 0 || waiting != 0 {
            current.max(self.serial_wait)
        } else {
            self.serial_wait
        }
    }

    pub fn begin(self) -> Backoff {
        Backoff {
            start: Instant::now(),
            pause: self.first,
            settings: self,
            retried: false,
        }
    }

    pub async fn run<T, F: Future<Output = Result<T>>>(
        self,
        what: &str,
        mut call: impl FnMut() -> F,
    ) -> Result<T> {
        let mut backoff = self.begin();
        let mut result = call().await;
        while let Err(error @ HubError::Unreachable { .. }) = result {
            backoff.wait(what, error.clone()).await?;
            result = match tokio::time::timeout_at(backoff.start + self.limit, call()).await {
                Ok(answer) => answer,
                Err(_) => {
                    tracing::error!(what, elapsed = ?backoff.start.elapsed(), "hub retry unanswered, giving up");
                    return Err(error);
                }
            };
        }
        backoff.answered(what);
        result
    }
}

pub(super) struct Backoff {
    start: Instant,
    pause: Duration,
    settings: Recovery,
    retried: bool,
}

impl Backoff {
    pub fn answered(&self, what: &str) {
        if self.retried {
            tracing::info!(what, elapsed = ?self.start.elapsed(), "hub answered after retry");
        }
    }

    pub async fn wait(&mut self, what: &str, error: HubError) -> Result<()> {
        let HubError::Unreachable { reason, .. } = &error else {
            return Err(error);
        };
        self.retried = true;
        let elapsed = self.start.elapsed();
        let pause = self.pause.min(self.settings.limit.saturating_sub(elapsed));
        if !pause.is_zero() {
            tracing::warn!(what, %reason, ?elapsed, ?pause, "hub unanswered, waiting to retry");
            tokio::time::sleep(pause).await;
        }
        if self.start.elapsed() >= self.settings.limit {
            tracing::error!(what, %reason, elapsed = ?self.start.elapsed(), "hub unanswered, giving up");
            return Err(error);
        }
        self.pause = (self.pause * 2).min(self.settings.cap);
        Ok(())
    }
}

/// Owned only by the delivery. Dropping or superseding it stops renewals.
pub(super) struct Renewal(tokio::task::JoinHandle<()>);

impl Renewal {
    pub fn start<F>(every: Duration, mut extend: impl FnMut() -> F + Send + 'static) -> Self
    where
        F: Future<Output = Result<()>> + Send,
    {
        let first = Instant::now() + every;
        Self(tokio::spawn(async move {
            let mut ticks = tokio::time::interval_at(first, every);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if let Err(e) = extend().await {
                    tracing::warn!(%e, ?every, "extending delivery failed, retrying next tick");
                }
            }
        }))
    }

    pub fn stop(&self) {
        self.0.abort();
    }
}

impl Drop for Renewal {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use tokio::time::advance;

    #[test]
    fn settings_bound_the_pauses_and_leave_room_for_progress() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-recovery").unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(
            &file,
            r#"[kit]
hub_retry = "2s"
hub_retry_max = "10s"
hub_away = "12s"
serial_ack_wait = "9s"
serial_progress = "8s"
"#,
        )
        .unwrap();
        let r = Recovery::read(Some(file));
        assert_eq!(
            [r.first, r.cap, r.limit, r.serial_wait, r.progress].map(|d| d.as_secs()),
            [2, 6, 12, 9, 3]
        );
    }

    fn unanswered() -> HubError {
        HubError::Unreachable {
            url: "hub".into(),
            reason: "answer lost".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_publish_answer_retries_the_same_id() {
        let start = Instant::now();
        let mut stored = BTreeSet::new();
        let mut calls = 0;
        let result = Recovery::read(None)
            .run("publishing", || {
                calls += 1;
                let new = stored.insert("one");
                ready(if calls == 1 {
                    Err(unanswered())
                } else {
                    Ok(!new)
                })
            })
            .await;
        assert_eq!(result, Ok(true));
        assert_eq!((calls, stored.len()), (2, 1));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_update_answer_cannot_advance_the_revision_twice() {
        let mut revision = 7;
        let conflict = HubError::Conflict {
            key: "doc.u.k".into(),
            expected: 7,
        };
        let result: Result<()> = Recovery::read(None)
            .run("updating", || {
                ready(if revision == 7 {
                    revision += 1;
                    Err(unanswered())
                } else {
                    Err(conflict.clone())
                })
            })
            .await;
        assert_eq!(result, Err(conflict));
        assert_eq!(revision, 8);
    }

    #[tokio::test(start_paused = true)]
    async fn an_absent_hub_exhausts_the_budget_with_capped_pauses() {
        let policy = Recovery {
            limit: Duration::from_secs(12),
            cap: Duration::from_secs(4),
            ..Recovery::read(None)
        };
        let start = Instant::now();
        let mut calls = Vec::new();
        let result: Result<()> = policy
            .run("reading", || {
                calls.push(start.elapsed().as_secs());
                ready(Err(unanswered()))
            })
            .await;
        assert_eq!(result, Err(unanswered()));
        assert_eq!(calls, [0, 1, 3, 7, 11]);
        assert_eq!(start.elapsed(), policy.limit);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_still_waiting_for_an_answer_ends_at_the_limit() {
        let policy = Recovery::read(None);
        let start = Instant::now();
        let mut calls = 0;
        let result: Result<()> = policy
            .run("reading", || {
                calls += 1;
                let first = calls == 1;
                async move {
                    if first {
                        Err(unanswered())
                    } else {
                        std::future::pending().await
                    }
                }
            })
            .await;
        assert_eq!(calls, 2);
        assert_eq!(result, Err(unanswered()));
        assert_eq!(start.elapsed(), policy.limit);
    }

    fn short() -> Recovery {
        Recovery {
            serial_wait: Duration::from_secs(15),
            ..Recovery::read(None)
        }
    }

    // One pending message. Progress moves the hub's deadline only if
    // another reader could not already have received it.
    #[tokio::test(start_paused = true)]
    async fn a_long_job_keeps_the_delivery_until_the_holder_dies() {
        let policy = short();
        let wait = policy.wait_for(ACK_WAIT, 0, 0);
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut expires = Instant::now() + wait;
        let holder = Renewal::start(policy.progress, move || {
            sent.send(Instant::now()).unwrap();
            ready(Ok(()))
        });
        for _ in 0..65 {
            let progress = received.recv().await.unwrap();
            assert!(progress < expires);
            expires = progress + wait;
        }
        drop(holder);
        assert_eq!(received.recv().await, None);
        advance(Duration::from_secs(15)).await;
        assert_eq!(Instant::now(), expires);
    }

    #[tokio::test(start_paused = true)]
    async fn an_exchange_preserves_the_old_holders_full_wait() {
        let opened = Instant::now();
        let new = short();
        let expires = opened + new.wait_for(ACK_WAIT, 1, 0);
        advance(new.serial_wait * 3).await;
        assert_eq!(
            expires.duration_since(Instant::now()),
            Duration::from_secs(255)
        );
        assert_eq!(new.wait_for(ACK_WAIT, 0, 1), ACK_WAIT);
        // Even between pulls the compatibility default protects old readers.
        assert_eq!(Recovery::read(None).wait_for(ACK_WAIT, 0, 0), ACK_WAIT);
    }
}
