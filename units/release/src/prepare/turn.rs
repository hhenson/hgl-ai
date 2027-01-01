//! Whose turn it is at one repository (hgl-ai#7910). A look can take long: a fetch, the answer of
//! another unit, a published file. What the operator, the owner or the day's tick wants of the
//! repository does not wait for that: the look is given up, as by a stop of the service, and is
//! made anew once they are done. Each repository has a turn of its own.
//!
//! A look keeps its turn from where giving it up would let a command deny what is out already.

use tokio::sync::{Mutex, MutexGuard, watch};

#[derive(Default)]
pub(super) struct Turn {
    busy: Mutex<()>,
    state: watch::Sender<State>,
}

#[derive(Default)]
struct State {
    /// How many want the turn and do not have it yet.
    wanted: usize,
    /// The look that has the turn gives it to nobody.
    kept: bool,
}

/// One that wants the turn, until it has it or is dropped.
struct Wants<'a>(&'a watch::Sender<State>);

impl Drop for Wants<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.wanted -= 1);
    }
}

impl Turn {
    /// Take the turn, also from a look.
    pub async fn take(&self) -> MutexGuard<'_, ()> {
        self.state.send_modify(|state| state.wanted += 1);
        let _wants = Wants(&self.state);
        self.busy.lock().await
    }

    /// Take the turn once nobody has it, and a look has come to its end.
    pub async fn wait(&self) -> MutexGuard<'_, ()> {
        self.busy.lock().await
    }

    /// Take the turn for a look, behind all that want it.
    pub async fn look(&self) -> MutexGuard<'_, ()> {
        self.until(|state| state.wanted == 0).await;
        let turn = self.busy.lock().await;
        self.state.send_modify(|state| state.kept = false);
        turn
    }

    /// The look that has the turn keeps it to its end.
    pub fn keep(&self) {
        self.state.send_modify(|state| state.kept = true);
    }

    /// Until somebody wants the turn of the look that has it, and it does not keep it.
    pub async fn is_wanted(&self) {
        self.until(|state| state.wanted > 0 && !state.kept).await;
    }

    async fn until(&self, holds: impl Fn(&State) -> bool) {
        let mut state = self.state.subscribe();
        // The sender is here, so it does not end.
        let _ = state.wait_for(|state| holds(state)).await;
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
    async fn a_look_that_keeps_its_turn_gives_it_up_at_its_end_and_the_next_can_be_asked() {
        let turn = Turn::default();
        let look = turn.look().await;
        turn.keep();
        let mut taken = Box::pin(turn.take());
        assert!(taken.as_mut().now_or_never().is_none());
        assert!(turn.is_wanted().now_or_never().is_none());
        drop(look);
        drop(taken.await);
        let _look = turn.look().await;
        let mut taken = Box::pin(turn.take());
        assert!(taken.as_mut().now_or_never().is_none());
        turn.is_wanted().await;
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
