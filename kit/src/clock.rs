//! The clock: the envelope's time and every wait on a time. A unit gets it from its hub,
//! so a test drives it by hand and no unit test reads or waits on real time.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::watch;

pub type Time = DateTime<Utc>;

#[async_trait]
pub trait Clock: Send + Sync {
    fn now(&self) -> Time;

    /// Return once the clock has reached `time`.
    async fn until(&self, time: Time);
}

/// The host's clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    fn now(&self) -> Time {
        Utc::now()
    }

    async fn until(&self, time: Time) {
        while let Ok(left) = (time - Utc::now()).to_std() {
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left).await;
        }
    }
}

/// A clock that moves only when it is told to.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now: Arc<watch::Sender<Time>>,
}

impl ManualClock {
    pub fn new(start: Time) -> Self {
        Self {
            now: Arc::new(watch::Sender::new(start)),
        }
    }

    /// 2026-12-18T00:00:00Z.
    pub fn at_epoch() -> Self {
        Self::new("2026-12-18T00:00:00Z".parse().expect("a time"))
    }

    pub fn set(&self, time: Time) {
        self.now.send_replace(time);
    }

    pub fn advance(&self, by: chrono::Duration) {
        self.now.send_modify(|t| *t += by);
    }
}

#[async_trait]
impl Clock for ManualClock {
    fn now(&self) -> Time {
        *self.now.borrow()
    }

    async fn until(&self, time: Time) {
        let mut rx = self.now.subscribe();
        // The sender lives as long as `self`, so the wait ends only at the time.
        let _ = rx.wait_for(|now| *now >= time).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_manual_clock_waits_for_its_time() {
        let clock = ManualClock::at_epoch();
        let then = clock.now() + chrono::Duration::seconds(30);
        let waiting = tokio::spawn({
            let clock = clock.clone();
            async move { clock.until(then).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        clock.advance(chrono::Duration::seconds(30));
        waiting.await.unwrap();
        assert_eq!(clock.now(), then);
    }
}
