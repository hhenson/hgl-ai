//! A bridge that was told to stop (hgl-ai#4089). It lets go of each seat with no turn at
//! once, for the bridge that starts beside it, and ends after its last turn and its last
//! chore. Each seat that it still has keeps its lease and its lock until then.
use super::*;

/// What the signals to the process ask of the seat loop, in this order.
pub(super) enum Stop {
    /// The first signal. It is answered once every idle seat is let go.
    Leave(oneshot::Sender<()>),
    /// The request service has ended: the loop may end too.
    Alone,
    /// The second signal: the turns that still run are cut short, as by a crash.
    Cut,
}

/// The seat loop from the first signal on.
pub(super) struct Leaving {
    pub bridge: Bridge,
    pub mailbox: kit::Revisions,
    pub stops: mpsc::Receiver<Stop>,
    /// When the leases that are left are refreshed next, and when they are overdue.
    pub beat: Time,
    pub expiry: Time,
}

impl Leaving {
    pub async fn run(mut self) -> Result<()> {
        let ended = self.attend().await;
        // What is cut short has ended before the lock of its seat goes.
        self.bridge.cut_short().await;
        ended
    }

    async fn attend(&mut self) -> Result<()> {
        let Self {
            bridge,
            mailbox,
            stops,
            beat,
            expiry,
        } = self;
        let clock = bridge.bus.hub.clock();
        let bus = bridge.bus.waiting();
        let link = bridge.bus.link.clone().context("no link to the hub")?;
        link.serves();
        let mut alone = false;
        let mut after_beat = false;
        while !alone || bridge.has_work() {
            link.runs(bridge.runs_turn());
            let by = *expiry;
            let give_turn = std::mem::take(&mut after_beat);
            let step = async {
                tokio::select! {
                    biased;
                    Some(stop) = stops.recv() => match stop {
                        Stop::Alone => alone = true,
                        Stop::Cut => {
                            bridge.give_back().await;
                            bridge.cut_short().await;
                        }
                        Stop::Leave(done) => {
                            let _ = done.send(());
                        }
                    },
                    () = tuning::wait_beat(&*clock,*beat,give_turn) => {
                        after_beat = true;
                        *beat = clock.now() + tuning::beat();
                        *expiry = bound::Leases::cutoff(*beat);
                        bridge.beat_leaving(&bus,*beat,by).await?;
                    }
                    Some(completed) = bridge.turns.join_next() => {
                        bridge.turn_over(&bus, completed?).await?;
                    }
                    Some(done) = bridge.chores.join_next() => {
                        let (name, done) = done?;
                        bridge.finish_chore(&name, done).await;
                    }
                    next = mailbox.next() => {
                        bridge.forwarded(next.context("mailbox closed")??).await?;
                    }
                    (name, step) = bound::next(&mut bridge.bound) => {
                        bridge.step_bound(&name, step).await;
                    }
                    // Its inbox is closed: only a replay ends here.
                    (name, done) = next_delivery(&mut bridge.seats) => {
                        if let Err(error) = done
                            && let Some(seat) = bridge.seats.get_mut(&name)
                        {
                            seat.failed(&bus, error).await?;
                        }
                    }
                }
                bridge.release_idle().await;
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                biased;
                () = clock.until(by) => return Err(link.overdue().into()),
                done = step => done?,
            }
        }
        Ok(())
    }
}

impl Bridge {
    /// Whether a turn runs here, or its end is still to be written.
    pub(super) fn runs_turn(&self) -> bool {
        self.seats.values().any(|s| s.running.is_some())
            || self.bound.values().any(|b| b.running.is_some())
    }

    fn has_work(&self) -> bool {
        !(self.turns.is_empty()
            && self.chores.is_empty()
            && self.seats.is_empty()
            && self.bound.is_empty())
    }

    /// Take no note and no request any more, and let go of each seat with no turn.
    ///
    /// The service waits for each request that it is at, so none may wait for this loop:
    /// without its reply it is answered by what the hub shows.
    pub(super) async fn step_down(&mut self, requests: &mut mpsc::Receiver<RunRequest>) {
        self.state.leaving = true;
        requests.close();
        while requests.recv().await.is_some() {}
        self.binds.clear();
        // Its readings and its reports of the logins end here.
        self.accounts = Default::default();
        self.astray.clear();
        // The next bridge replays what is left of these, from their documents.
        self.state.retirements.shutdown().await;
        let mut held = Vec::new();
        for seat in self.seats.values_mut() {
            held.extend(seat.close());
        }
        for bound in self.bound.values_mut() {
            held.extend(bound.close());
        }
        return_notes(held, self.state.tuning.return_after()).await;
        self.release_idle().await;
    }

    /// Let go of each seat that has no turn and no chore here any more. Its documents say
    /// what the next bridge still has to do for it.
    async fn release_idle(&mut self) {
        let after = self.state.tuning.return_after();
        let idle = self.seats.iter().filter(|(_, seat)| seat.idle());
        for name in idle.map(|(name, _)| name.clone()).collect::<Vec<_>>() {
            if let Some(mut seat) = self.seats.remove(&name) {
                // Before its lock goes, which it has until it is dropped.
                seat.replays.shutdown().await;
                return_notes(seat.give_up(), after).await;
                bound::retire_reader(
                    &self.bus,
                    &seat.cfg.name,
                    &format!("control-{}", seat.cfg.name),
                    true,
                )
                .await;
            }
        }
        let idle = self.bound.iter().filter(|(_, bound)| !bound.stays());
        for name in idle.map(|(name, _)| name.clone()).collect::<Vec<_>>() {
            if let Some(mut bound) = self.bound.remove(&name) {
                return_notes(bound.release().await, after).await;
                bound.retire_reader(&self.bus, true).await;
            }
        }
    }

    /// Refresh the seats that are left, and state that their turns still run.
    async fn beat_leaving(&mut self, bus: &Bus, beat: Time, expiry: Time) -> Result<()> {
        self.beat_seats(bus).await?;
        self.beat_bound(self.after_refresh(beat, expiry)).await;
        let busy = |seat: &&mut SeatRt| seat.running.is_some() && seat.held.is_none();
        for seat in self.seats.values_mut().filter(busy) {
            if let Err(error) = seat.beat(bus, &self.state).await {
                seat.failed(bus, error).await?;
            }
        }
        self.advertise_bound().await;
        Ok(())
    }

    /// End what still runs, and only then let its seats go. The next bridge recovers them.
    async fn cut_short(&mut self) {
        self.turns.shutdown().await;
        self.chores.shutdown().await;
        self.seats.clear();
        self.bound.clear();
    }

    /// Whether this bridge, which leaves, still has the seat that a request is about.
    pub(super) fn still_has(&self, body: &Value) -> Result<bool> {
        use kit::hub::Seat;
        let Some(wait) = body.get("wait") else {
            return Ok(self.runs(&body["turn"]));
        };
        let seat: Seat = serde_json::from_value(wait["seat"].clone())?;
        Ok(match &seat {
            Seat::Control { name } | Seat::Topic { name, .. } => self.seats.contains_key(name),
            Seat::Worker { .. } => self.bound.contains_key(&seat::key(&seat)?),
        })
    }
}

/// Return notes to the hub, so that the next bridge is given each soon, not when its
/// acknowledgement wait ends. The inboxes are closed before, but the hub may hear of that
/// after the return: a note returned to come at once could go to this process's own pull
/// and be lost until that wait ends.
pub(super) async fn return_notes(held: Vec<Delivery>, after: std::time::Duration) {
    for d in held {
        if let Err(error) = d.nak(after).await {
            tracing::warn!("a held note comes again later: {error}");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::Clock;

    #[tokio::test(start_paused = true)]
    async fn a_ready_completion_gets_a_turn_after_an_overrun() {
        let clock = kit::ScriptedClock::at_epoch();
        let beat = clock.now() + tuning::beat();
        clock.advance(chrono::Duration::seconds(32));
        let mut turns = tokio::task::JoinSet::new();
        let (sent, ready) = oneshot::channel();
        turns.spawn(async move { sent.send(()).unwrap() });
        ready.await.unwrap();
        tokio::select! {
            biased;
            ()=tuning::wait_beat(&clock,beat,true)=>panic!("overdue beat displaced a completed turn"),
            result=turns.join_next()=>result.unwrap().unwrap(),
        }
        // A continuing supply of work cannot displace the next renewal.
        tokio::select! {
            biased;
            ()=tuning::wait_beat(&clock,beat,false)=>{},
            ()=std::future::ready(())=>panic!("missed the next renewal"),
        }
    }
}
