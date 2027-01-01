//! A control seat whose document cannot be read any more while it is served here
//! (hgl-ai#4393). It keeps its lock and its notes, takes and writes nothing, and each
//! beat looks at the document again. The other seats go on.
use super::*;

/// The deliveries of the turns that have no written end yet.
pub(super) fn kept<'a>(
    running: &'a Option<RunningTurn>,
    ends: &'a BTreeMap<String, (RunningTurn, TurnOut)>,
) -> impl Iterator<Item = &'a Delivery> {
    let runs = running.iter().chain(ends.values().map(|(run, _)| run));
    runs.flat_map(|run| run.deliveries())
}

impl SeatRt {
    /// Whether nothing of the seat runs. The result of a held seat's last turn waits
    /// for no retirement: the next holder ends that turn as cut short.
    pub(super) fn idle(&self) -> bool {
        (self.running.is_none() || (self.held.is_some() && self.done.is_some()))
            && !self.desk.forgetting
    }

    /// A step of the seat failed. Where its document or a topic's cannot be read, that
    /// seat alone is held. Any other error is the loop's.
    pub(super) async fn failed(&mut self, bus: &Bus, error: anyhow::Error) -> Result<()> {
        let error = seat::cause(bus, &self.cfg.name, error).await;
        match seat::Unread::of(&error).cloned() {
            Some(unread) if unread.name == self.cfg.name => {
                tracing::warn!("{} is held: {unread}", unread.name);
                // What is sent again is sent from a document that can be read.
                self.replays = requests::Replays::new();
                self.keeper = None;
                self.held = Some(unread);
                Ok(())
            }
            _ => self.hold_topic(error),
        }
    }

    /// Look at the document of a held seat again. It is served on where the document
    /// can be read, has this host's lease, and has no turn but the one that runs here.
    /// False: it is to be taken anew, as at a start.
    pub(super) async fn look_again(&mut self, bus: &Bus) -> Result<bool> {
        if self.held.is_none() {
            return Ok(true);
        }
        let mut live = Record::unknown(&self.cfg.name);
        if let Err(error) = seat::read(bus, &mut live).await {
            self.held = Some(error.downcast()?);
            return Ok(true);
        }
        let turn = live.value["turn"]["id"].as_str();
        let own = self.running.as_ref().filter(|run| run.topic.is_none());
        let gone = own.is_some() && turn.is_none();
        let ours = live.value["serving"] == bus.host()?
            && turn.is_none_or(|id| own.is_some_and(|run| run.id == id));
        if (gone || !ours)
            && self.done.is_none()
            && let Some(run) = &mut self.running
        {
            let end = json!({"decision":{"action":"end"},"reason":"the seat moved"});
            run.answer(&end, bus.hub.identity());
            if !ours {
                // Its command still runs, so the seat is not taken yet.
                return Ok(true);
            }
        }
        if !ours {
            return Ok(false);
        }
        let mut doc = self.doc.lock().await;
        // A readable repair can already have expired. On a lost comparison
        // stay held and inspect the new owner's document next beat.
        let Some(confirmed) = live.claim(bus, live.value.clone()).await? else {
            return Ok(true);
        };
        *doc = live;
        drop(doc);
        self.keep(bus, confirmed).await?;
        self.renewed = gone;
        self.held = None;
        Ok(true)
    }

    /// The seat was held until this beat. Its document may have other ends to state and
    /// other topics than the one before, and notes came that its inbox has not given yet.
    async fn resumed(&mut self, bus: &Bus) -> Result<()> {
        let now = bus.hub.clock().now();
        self.owed.resumed(now);
        self.gather.resumed(now);
        let mut doc = bus.record(&self.doc).await?;
        completion::publish_owed(bus, &mut doc).await?;
        drop(doc);
        if self.retiring {
            return Ok(());
        }
        self.relist_topics(bus).await
    }

    async fn on_beat(&mut self, bus: &Bus, was_held: bool) -> Result<()> {
        self.desk.rested();
        if self.held.is_none() {
            self.activity.serving(bus.hub.clock().now());
            if was_held {
                self.resumed(bus).await?;
            }
        }
        self.end(bus).await?;
        self.refresh(bus).await?;
        self.settle_end(bus).await;
        self.resume_sends(bus).await
    }

    /// Close the inbox, and give the deliveries that no turn has.
    pub(super) fn close(&mut self) -> Vec<Delivery> {
        self.inbox = futures::stream::pending().boxed();
        self.gather.close();
        self.pending.drain(..).collect()
    }

    /// The same with those of its turns: every delivery that the seat has.
    pub(super) fn give_up(&mut self) -> Vec<Delivery> {
        let mut held = self.close();
        let ends = self.ends.values_mut().map(|(run, _)| run);
        let runs = self.running.iter_mut().chain(ends);
        for run in runs {
            held.extend(run.delivery.take());
            held.append(&mut run.more);
        }
        held
    }
}

impl Bridge {
    pub(super) async fn beat_seats(&mut self, bus: &Bus) -> Result<()> {
        // Each seat owns its documents. Keep its steps in order, but
        // don't add the latency of every other seat to its renewal.
        let mut passes = Vec::with_capacity(self.seats.len());
        for (name, seat) in &mut self.seats {
            passes.push(async move {
                let was_held = seat.held.is_some();
                if !seat.look_again(bus).await? {
                    return Ok::<_, anyhow::Error>(Some(name.clone()));
                }
                if let Err(error) = seat.on_beat(bus, was_held).await {
                    seat.failed(bus, error).await?;
                }
                Ok(None)
            });
        }
        let released = futures::future::try_join_all(passes).await?;
        for name in released.into_iter().flatten() {
            self.let_go(&name).await;
        }
        Ok(())
    }

    /// Stop serving a seat that another host may have, and ask for it as at a start.
    async fn let_go(&mut self, name: &str) {
        let Some(mut seat) = self.seats.remove(name) else {
            return;
        };
        tracing::warn!("{name} is taken anew: its document changed while it was held");
        let after = self.state.tuning.return_after();
        for d in seat.give_up() {
            if let Err(error) = d.nak(after).await {
                tracing::warn!("a held note comes again later: {error}");
            }
        }
        let key = seat::document(name);
        if !self.state.retiring_docs.contains(&key) {
            self.state.retiring_docs.push(key);
        }
        if !seat.retiring {
            self.state.unavailable.push(seat.cfg);
        }
    }
}
