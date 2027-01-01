//! Whose turn it is at one repository (hgl-ai#7910). A look can take long: a fetch, the answer of
//! another unit, a published file. What the operator, the owner or the day's tick wants of the
//! repository does not wait for that: the look is given up, as by a stop of the service, and is
//! made anew once they are done. Each repository has a turn of its own.

use tokio::sync::{Mutex, MutexGuard, watch};

pub(super) struct Turn {
    busy: Mutex<()>,
    /// How many want the turn and do not have it yet.
    wanted: watch::Sender<usize>,
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            busy: Mutex::default(),
            wanted: watch::Sender::new(0),
        }
    }
}

/// One that wants the turn, until it has it or is dropped.
struct Wants<'a>(&'a watch::Sender<usize>);

impl Drop for Wants<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

impl Turn {
    /// Take the turn, also from a look.
    pub async fn take(&self) -> MutexGuard<'_, ()> {
        self.wanted.send_modify(|count| *count += 1);
        let _wants = Wants(&self.wanted);
        self.busy.lock().await
    }

    /// Take the turn once nobody has it, and a look has come to its end.
    pub async fn wait(&self) -> MutexGuard<'_, ()> {
        self.busy.lock().await
    }

    /// Take the turn for a look, behind all that want it.
    pub async fn look(&self) -> MutexGuard<'_, ()> {
        self.until(|wanted| wanted == 0).await;
        self.busy.lock().await
    }

    /// Until somebody wants the turn of the look that has it.
    pub async fn is_wanted(&self) {
        self.until(|wanted| wanted > 0).await;
    }

    async fn until(&self, holds: impl Fn(usize) -> bool) {
        let mut wanted = self.wanted.subscribe();
        // The sender is here, so it does not end.
        let _ = wanted.wait_for(|count| holds(*count)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    #[tokio::test]
    async fn a_look_hears_of_one_that_wants_its_turn_and_comes_after_it() {
        let turn = Turn::default();
        let look = turn.look().await;
        assert!(turn.is_wanted().now_or_never().is_none());
        let mut taken = Box::pin(turn.take());
        assert!(taken.as_mut().now_or_never().is_none());
        turn.is_wanted().await;
        drop(look);
        assert!(turn.look().now_or_never().is_none());
        let taken = taken.await;
        assert!(turn.look().now_or_never().is_none());
        drop(taken);
        drop(turn.look().await);
    }

    #[tokio::test]
    async fn one_that_goes_away_or_only_waits_wants_nothing() {
        let turn = Turn::default();
        let _look = turn.look().await;
        assert!(turn.take().now_or_never().is_none());
        let mut waits = Box::pin(turn.wait());
        assert!(waits.as_mut().now_or_never().is_none());
        assert!(turn.is_wanted().now_or_never().is_none());
    }
}
