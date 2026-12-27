//! A replacement can have the landed train on main but only a fence in
//! its mark history. Renewal needs the operator's original decision then.
use super::*;

impl Sorter<'_> {
    /// Each confirmation binds its own fence and override ID. All the
    /// other fields must describe the same decision on this receiver.
    pub(super) async fn confirmed_train(
        &self,
        attempt: &Value,
        known: &BTreeMap<String, Known>,
        kept: &Kept,
        drops: &[Dropped],
        asides: &[Value],
    ) -> Result<Option<Record>> {
        let gate = kept.train_gate.as_ref();
        let landed = |a: &Value| {
            a["outcome"] == Said::Landed.word()
                && (a.get("members").is_some() || a.get("decision").is_some())
        };
        let names = |a: &Value| {
            gate.is_some_and(|g| a["merge"] == g.tip().merge)
                || (!attempt["nonce"].is_null() && a["attempt"] == attempt["nonce"])
        };
        let pointer = &attempt["train"]["aside"];
        let mut owed = !pointer.is_null() || asides.iter().any(|a| landed(a) && names(a));
        // The same override can be in the dispatch and its archive.
        // Look at both before falling back to the damaged attempt.
        let mut candidates = BTreeMap::<&str, Option<&Value>>::new();
        for drop in drops {
            let active = known.get(&drop.ask.request).is_some_and(|k| k.own);
            let Some(answer) = drop
                .aside
                .as_ref()
                .filter(|a| landed(a) && (names(a) || active || *pointer == drop.by))
            else {
                ensure!(
                    !active || drop.confirmed.is_none(),
                    "missing train set-aside outcome"
                );
                continue;
            };
            owed = true;
            if answer["receiver"] != self.r.receiver {
                continue;
            }
            let saved = candidates.entry(&drop.by).or_default();
            if let Some(copy) = &drop.confirmed {
                ensure!(
                    *saved.get_or_insert(copy) == copy,
                    "conflicting train set-aside"
                );
            }
        }
        if !owed {
            return Ok(None);
        }
        let remote = self.r.remotes;
        let current = remote
            .current_mark()
            .await?
            .context("missing train fence")?;
        let mut decision = None;
        let mut newest: Option<Record> = None;
        for (by, copy) in candidates {
            let copy = copy
                .or_else(|| (*pointer == by).then_some(attempt))
                .context("missing confirmed train set-aside")?;
            let record = self.attempt(copy)?;
            ensure!(
                record.state == State::Landed
                    && copy["train"]["aside"] == by
                    && record.primary == self.r.receiver,
                "conflicting train set-aside"
            );
            record.verify_aside(by, kept, self.hub.as_ref()).await?;
            if gate.is_some() {
                record.check_train_gate(gate)?;
            }
            let mut common = record.clone();
            common.mark.clear();
            common.train.as_mut().context("missing train")?.aside = None;
            if let Some(other) = &decision {
                ensure!(other == &common, "conflicting train set-aside");
            } else {
                decision = Some(common);
            }
            if remote.ws.is_ancestor(&record.mark, &current).await? {
                if let Some(old) = &newest {
                    if remote.ws.is_ancestor(&record.mark, &old.mark).await? {
                        continue;
                    }
                    ensure!(
                        remote.ws.is_ancestor(&old.mark, &record.mark).await?,
                        "conflicting train fences"
                    );
                }
                newest = Some(record);
            }
        }
        ensure!(newest.is_some(), "missing confirmed train set-aside");
        Ok(newest)
    }

    /// Neither losing a drop nor finding an unrelated older mark proves a
    /// miss. Leave the gate in place when publication may still be owed.
    pub(super) async fn check_unstated(
        &self,
        gate: &TrainGate,
        active: bool,
        drops: &[Dropped],
    ) -> Result<()> {
        let tip = &gate.tip().merge;
        for member in &gate.members {
            let m = &member.staged;
            let id = landed_id(self.repo, m.pr, &m.merge);
            if let Some(event) = self.hub.fetch(&id).await? {
                ensure!(
                    event.place.stream != hub::EVENTS
                        || event.body["merge"]["resulting_main"] != *tip,
                    "missing decision for published train {tip}"
                );
            }
        }
        if !active {
            return Ok(());
        }
        let last = gate.members.last().context("empty train")?;
        let missed = drops.iter().any(|drop| {
            drop.confirmed.is_none()
                && drop.ask.request == last.request
                && drop.ask.pr == last.staged.pr
                && drop.ask.head == last.staged.head
                && drop.aside.as_ref().is_some_and(|a| {
                    decides(a)
                        && a["outcome"] == Said::Missed.word()
                        && a.get("decision").is_none()
                        && a["merge"] == *tip
                        && a["receiver"] == self.r.receiver
                        && a["members"]
                            == json!(gate.members.iter().map(|m| m.staged.pr).collect::<Vec<_>>())
                })
        });
        let remote = self.r.remotes;
        ensure!(
            missed
                || !remote
                    .ws
                    .is_ancestor(tip, &remote.required_main().await?)
                    .await?,
            "missing decision for train on main {tip}"
        );
        Ok(())
    }
}
