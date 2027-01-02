use super::*;

/// The work that proved one target on one platform: its EVT places and the
/// revision of each record behind them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct Proved {
    pub(super) unit: String,
    pub(super) platform: String,
    pub(super) build: u64,
    pub(super) verdict: u64,
    /// The earlier main that it was on, whose gate still counts ([crate::past]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) main: Option<String>,
    pub(super) records: BTreeMap<String, u64>,
}

/// What the landing of an override rests on, in place of evidence. The request is
/// that of the record's ask, which is in no queue.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Over {
    /// Who asked.
    pub by: String,
    pub reason: String,
    /// Each line of the status that did not hold.
    pub unmet: Vec<Value>,
    /// Each unit that the change touches.
    pub units: Vec<GateUnit>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub ask: LandAsk,
    pub staged: Staged,
    /// The authoritative primary's identity. A copy can share its marks.
    pub(super) primary: String,
    pub mark: String,
    /// The attempt's own name, in its mark commit and in the forge's log.
    pub nonce: String,
    /// What changed. The landed event names it, if it is a unit.
    pub unit: GateUnit,
    /// True when `unit` is a shared library (`libs/<name>/`), which is not deployed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) library: bool,
    /// All that was proved, which can be more than what changed. A record from
    /// before this field has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) proofs: Vec<Proved>,
    /// The designer's read, of a change that needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) read: Option<crate::contract_read::Read>,
    pub review: Judgement,
    /// In a train the active queue entry is the last member. The single
    /// attempt owns every earlier entry until settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) train: Option<Box<SavedTrain>>,
    /// The whole mark of a scoped single landing, saved right before its push.
    /// Without it nothing scoped was pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) scoped: Option<Box<Attempt>>,
    /// Of an override. Then `unit`, `proofs` and `review` state nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) over: Option<Over>,
    pub(super) state: State,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Dispatched,
    Landed,
    Missed,
    Finished,
}

/// Whether the receiver takes `landing-attempt.v6` for this landing: only for a
/// repository with one gate, passed on the main that the change lands on. The
/// others keep v1, which refuses more and never less.
pub(super) fn takes_scope<M>(gate: &Gate<'_, M>, proofs: &[Proved]) -> bool {
    gate.write_scoped
        && gate.rows.is_some_and(crate::plan::whole)
        && !proofs.is_empty()
        && proofs.iter().all(|p| p.main.is_none())
}

/// Only a failed push gets the short retry, after settlement against Git.
#[derive(Debug)]
pub(crate) struct PushRefused(pub(super) String);

/// What this lander knows of its own outstanding push.
pub(super) enum Sent {
    /// Nothing: another run of the lander made the attempt.
    Lost,
    /// It stopped before the push.
    No,
    /// The push has no answer yet.
    Pending,
    /// The push failed. The forge's own reason, where one came.
    Yes(Option<attempt::Refusal>),
}

/// An ask whose risk the forge is to read again before its attempt. It borrows
/// nothing of the journal, so a drop is taken while the forge is waited for.
pub struct Proving {
    pub(super) hub: Arc<dyn Hub>,
    pub(super) ask: LandAsk,
    /// When the lease ends.
    pub(super) until: Time,
}

impl Journal {
    /// What became of an attempt that did not land. `None`: it was never pushed.
    pub(super) fn missed(&self) -> Option<Fate> {
        match &self.sent {
            Sent::No => None,
            Sent::Lost => Some(Fate::Lost),
            Sent::Pending => Some(Fate::Unknown),
            Sent::Yes(refusal) => Some(Fate::refused(refusal.clone(), self.reason_chars)),
        }
    }

    /// The merge of the last landing that is stated, and the forge's identity then.
    pub fn stated(&self) -> Option<(String, String)> {
        let done = self.record().filter(|r| r.state == State::Finished)?;
        Some((done.staged.merge.clone(), done.primary.clone()))
    }

    /// The entry whose refusal is not stated yet.
    pub fn refusing(&self) -> Option<&LandAsk> {
        self.kept.refusal.as_ref().map(|r| &r.ask)
    }

    /// The identity of the forge, where an attempt can be made on it. Before any
    /// write: the receiver that answered for the change takes it.
    pub(super) async fn primary<M>(&self, remote: &Remotes, gate: &Gate<'_, M>) -> Result<String> {
        let primary = remote.identity().await?;
        if let Ok(asked) = gate.asked {
            ensure!(asked.receiver == primary, OTHER_PRIMARY);
        }
        self.follows(remote, &primary).await?;
        Ok(primary)
    }

    /// The ask of this head, for the proof that [Self::dispatch] needs. A copy of the
    /// forge gets no read of the risk either.
    pub async fn proving<M>(
        &mut self,
        remote: &Remotes,
        gate: &Gate<'_, M>,
        staged: &Staged,
    ) -> Result<Proving> {
        self.primary(remote, gate).await?;
        ensure!(self.overriding().is_none(), UNSETTLED);
        self.refresh().await?;
        let ask = self.to_dispatch(staged)?;
        // Not worth a read of the forge where it cannot begin.
        self.kept.queue.clone().begin(&ask)?;
        Ok(Proving {
            hub: self.hub.clone(),
            ask,
            until: self.until(),
        })
    }

    pub(super) fn to_dispatch(&self, staged: &Staged) -> Result<LandAsk> {
        let mut asks = self.queue().asks().iter();
        let ask = asks.find(|a| a.pr == staged.pr && a.head == staged.head);
        let ask = ask.context("not queued")?;
        ensure!(self.refusing() != Some(ask), "the ask is being refused");
        Ok(ask.clone())
    }

    /// Re-read the retained policy under the lease. Save the exact review,
    /// task, gate and one-use Git mark before the only push of this attempt.
    /// On any ambiguous result the next action is recovery, never a resend.
    /// `proof`: of [Self::proving], for this one attempt.
    /// `read`: how far EVT was read, after the last call of `current_evt`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch<F: Future<Output = Result<u64>>, M: std::borrow::Borrow<Message>>(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_, M>,
        proof: &Proof,
        current_evt: impl Fn() -> F,
        read: impl Fn() -> u64,
    ) -> Result<()> {
        self.dispatch_inner(remote, staged, mark, gate, proof, current_evt, read, None)
            .await
    }

    /// [Self::dispatch], writing `judgement` under this lease before `gate.held` publishes
    /// `evt.lander.status`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_telling<
        F: Future<Output = Result<u64>>,
        M: std::borrow::Borrow<Message>,
    >(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_, M>,
        proof: &Proof,
        current_evt: impl Fn() -> F,
        read: impl Fn() -> u64,
        judgement: Value,
    ) -> Result<()> {
        self.dispatch_inner(
            remote,
            staged,
            mark,
            gate,
            proof,
            current_evt,
            read,
            Some(judgement),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_inner<F: Future<Output = Result<u64>>, M: std::borrow::Borrow<Message>>(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_, M>,
        proof: &Proof,
        current_evt: impl Fn() -> F,
        read: impl Fn() -> u64,
        ready_judgement: Option<Value>,
    ) -> Result<()> {
        self.sent = Sent::No;
        // Again: the forge was waited for since [Self::proving].
        let primary = self.primary(remote, gate).await?;
        ensure!(self.overriding().is_none(), UNSETTLED);
        self.refresh().await?;
        let mut kept = self.kept.clone();
        let ask = self.to_dispatch(&staged)?;
        let active = kept.queue.begin(&ask)?;
        let owners = gate::Owners::default();
        let (decision, _) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &ask,
                &staged,
                &mark,
                proof,
                None,
                &owners,
                current_evt(),
            )
            .await?;
        let asked = gate.asked.map_err(|why| anyhow::anyhow!("{why}"))?;
        ensure!(
            decision.flow.mark.is_none(),
            "flow rules changed, re-form as a train"
        );
        let before = decision.before(self.hub.as_ref()).await?;
        self.unspent(&staged, &mark, &primary)?;
        let mut record = Record {
            ask: active,
            staged,
            primary,
            mark,
            nonce: hub::new_id(),
            review: decision.review.clone(),
            train: None,
            scoped: None,
            unit: decision.changed()?.clone(),
            library: decision.library,
            proofs: decision.proofs(),
            read: decision.read.clone(),
            over: None,
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        self.refresh().await?;
        let owners = owners.next();
        let (current, facts) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &record.ask,
                &record.staged,
                &record.mark,
                proof,
                None,
                &owners,
                current_evt(),
            )
            .await?;
        ensure!(current == decision, "landing decision changed");
        remote.ready(&record.staged, &record.mark).await?;
        match ready_judgement {
            Some(judgement) => {
                let written = self.write_judgement(record.ask.pr, judgement).await?;
                if !self.judgement_told(record.ask.pr, written).await? {
                    (gate.held)().await?;
                    self.mark_judgement_told(record.ask.pr, written).await?;
                }
            }
            None => (gate.held)().await?,
        }
        let hub = self.hub.clone();
        let rules = current
            .before_acceptance(hub.as_ref(), &facts, gate.settings, &owners.next())
            .await?;
        self.refresh().await?;
        crate::tier::require_current(gate.events, gate.passed, current_evt().await?)?;
        // The documents are read last, so a write during the tail read or
        // any earlier read changes a revision here. The receiver compares
        // each place again under its locks.
        current.unchanged(hub.as_ref(), &owners.next()).await?;
        let land = Land {
            repo: None,
            issue: None,
            pr: record.staged.pr,
            base: record.staged.main.clone(),
            head: record.staged.head.clone(),
            visit: asked.visit.clone(),
            by: By::Rules,
            evidence: Some(current.evidence(asked, before, read())),
        };
        let attempt = if takes_scope(gate, &record.proofs) {
            let task = record.ask.task();
            let mark =
                Attempt::scoped(&record.primary, &record.nonce, land, &record.ask.repo, task);
            record.scoped = Some(Box::new(mark.clone()));
            self.save_mark(&record).await?;
            // The save took time after the last read of the documents.
            current.unchanged(hub.as_ref(), &owners.next()).await?;
            mark
        } else {
            Attempt::new(&record.primary, &record.nonce, Some(land))
        };
        let next = remote.mark(&record.mark, &attempt).await?;
        let holds = (gate.hold_labels)();
        let now = hub.clock().now();
        current.settled(gate.settings, &rules, &record.ask.repo, now, &holds)?;
        // One delivered since the tail read is known, though the documents do
        // not show it yet.
        ensure!(!(gate.news)(), "news of the change during the last checks");
        self.push(remote, &record, &next).await
    }

    /// Recovery compares the entire accepted mark. Save the exact one under
    /// the lease before the only possible push of it.
    pub(super) async fn save_mark(&mut self, record: &Record) -> Result<()> {
        record.validate(&self.repo)?;
        let mut kept = self.kept.clone();
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        self.refresh().await
    }

    /// Whether another attempt can follow the last one on this primary. One that is
    /// over binds none to its identity, which `renew` replaces (#4297). A backup need
    /// not have its mark then.
    pub(super) async fn follows(&self, remote: &Remotes, primary: &str) -> Result<()> {
        let Some(old) = &self.kept.attempt else {
            return Ok(());
        };
        let bound = match old.primary == primary {
            true => remote.bound(&old.mark).await.map(drop),
            false if old.outstanding() => Err(anyhow::anyhow!(OTHER_PRIMARY)),
            false => Ok(()),
        };
        Ok(bound.map_err(|e| self.stuck(&e, primary))?)
    }

    /// Neither the mark nor the merge is the last attempt's.
    pub(super) fn unspent(&self, staged: &Staged, mark: &str, primary: &str) -> Result<()> {
        let Some(old) = &self.kept.attempt else {
            return Ok(());
        };
        let landed = old.state == State::Finished && old.staged.merge == staged.merge;
        let why = match (old.mark == mark, landed) {
            (true, _) => "spent mark",
            (_, true) => "already landed",
            _ => return Ok(()),
        };
        Err(self.stuck(&anyhow::anyhow!(why), primary).into())
    }

    /// The one push of an override (#4306). It sets the evidence aside and nothing
    /// else: the receiver, the head, the base, the visit and the mark are checked as
    /// in [Self::dispatch], and it is settled in the same way. `ask` names the
    /// override's request, and `answered` the receiver and the visit. `allowed` is asked
    /// last before the push. An attempt that stops before its push is saved as missed:
    /// with nothing on its way there is nothing to fence, so no mark moves for it. Where
    /// that cannot be saved, it is settled as one that may have been pushed.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_over(
        &mut self,
        remote: &Remotes,
        ask: LandAsk,
        staged: Staged,
        mark: String,
        answered: (&str, &str),
        over: Over,
        allowed: &Allowed<'_>,
    ) -> Result<()> {
        ensure!(!self.outstanding(), UNSETTLED);
        ensure!(self.train_gate().is_none(), "a train still owns the gate");
        self.sent = Sent::No;
        let (receiver, visit) = answered;
        let primary = remote.identity().await?;
        ensure!(receiver == primary, OTHER_PRIMARY);
        self.follows(remote, &primary).await?;
        self.unspent(&staged, &mark, &primary)?;
        let nonce = override_nonce(&ask.request);
        let record = Record {
            ask,
            staged,
            primary,
            mark,
            nonce,
            unit: GateUnit {
                unit: crate::plan::REPOSITORY.into(),
                platforms: Vec::new(),
            },
            library: false,
            proofs: Vec::new(),
            read: None,
            review: Judgement {
                judged: None,
                revision: None,
                outcome: Outcome::Unreadable("set aside by an override".into()),
            },
            over: Some(over),
            train: None,
            scoped: None,
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        self.refresh().await?;
        let mut kept = self.kept.clone();
        kept.attempt = Some(record.clone());
        self.save(kept).await?;
        let next = async {
            remote.ready(&record.staged, &record.mark).await?;
            let land = Land {
                repo: None,
                issue: None,
                pr: record.staged.pr,
                base: record.staged.main.clone(),
                head: record.staged.head.clone(),
                visit: visit.into(),
                by: By::Override,
                evidence: None,
            };
            let attempt = Attempt::new(&record.primary, &record.nonce, Some(land));
            let next = remote.mark(&record.mark, &attempt).await?;
            self.refresh().await?;
            allowed()?;
            Ok::<_, anyhow::Error>(next)
        }
        .await;
        match next {
            Ok(next) => self.push(remote, &record, &next).await,
            // Nothing can be saved now. The next holder settles it.
            Err(e) if e.is::<LeaseError>() || e.is::<HubError>() => Err(e),
            Err(e) => {
                let mut kept = self.kept.clone();
                kept.attempt = Some(Record {
                    state: State::Missed,
                    ..record
                });
                self.save(kept).await?;
                Err(e)
            }
        }
    }

    /// Push an attempt that is saved, once.
    pub(super) async fn push(
        &mut self,
        remote: &Remotes,
        record: &Record,
        next: &str,
    ) -> Result<()> {
        // After the blocking settings read and immediately before the push.
        // A former holder stops here even before a successor advances the mark.
        self.require_held()?;
        self.sent = Sent::Pending;
        let mut movement = record.staged.clone();
        if let Some(train) = &record.train {
            movement.main.clone_from(&train.attempt.land.base);
        }
        let pushed = remote.land(&movement, &record.mark, next).await?;
        if pushed.taken {
            return Ok(());
        }
        let refusal = match attempt::Refusal::read(&pushed.receiver, &record.nonce) {
            None if pushed.stale => Some(attempt::Refusal {
                nonce: None,
                reason: "main or the mark moved before the push".into(),
                hub: None,
            }),
            refusal => refusal,
        };
        let message = match &refusal {
            Some(refusal) => {
                let mut message = format!(
                    "the forge refused attempt {}: {}",
                    record.nonce, refusal.reason
                );
                if let Some(hub) = &refusal.hub {
                    message.push_str(&format!(
                        " ({} {} at {}, after {})",
                        hub.stream, hub.subject, hub.found, hub.after
                    ));
                }
                message
            }
            None => format!("attempt {}: {}", record.nonce, pushed.output),
        };
        self.sent = Sent::Yes(refusal);
        Err(PushRefused(message).into())
    }

    /// Only after Git settlement. A new judgement checks the current
    /// head and all needs again even when Forge supplied no detail.
    pub(crate) async fn flow_retry(&self) -> Option<&'static str> {
        let record = self.record()?;
        let train = &record.train.as_ref()?.attempt;
        if train.v != 5 {
            return None;
        }
        let Sent::Yes(Some(refusal)) = &self.sent else {
            return Some("wait, then judge again");
        };
        let revision = crate::review_policy::PolicyDoc::current_revision(self.hub.as_ref()).await;
        let now = self.hub.clock().now();
        let expired = record
            .prefix()
            .map(|m| &m.review)
            .chain([&record.review])
            .filter_map(|r| r.judged.as_ref()?.get("exceptions")?.as_array())
            .flatten()
            .filter_map(|e| hgl_ai_kit::clock::parse_stamp(e["until"].as_str()?))
            .any(|end| now >= end);
        let changed = expired || revision.is_ok_and(|rev| rev != train.land.rules_rev);
        Some(refusal.action(changed, self.train_refusals() > 1))
    }

    /// The local deadline, without a read. A takeover still needs the
    /// mark fence for a write already in flight.
    pub(super) fn require_held(&self) -> Result<()> {
        ensure!(
            self.hub.clock().now() < self.lease.record().until,
            "lost dispatch lease"
        );
        Ok(())
    }

    /// Fence a possibly delayed push before settling the saved attempt.
    /// A landed entry remains active until its original decision is published.
    pub async fn recover(&mut self, remote: &Remotes) -> Result<Option<&Record>> {
        // Another primary, even a copy holding the saved mark and old
        // main, cannot establish a miss. Leave the journal untouched.
        if let Some(record) = self.record().filter(|r| r.outstanding()) {
            remote.require(&record.primary).await?;
        }
        self.refresh().await?;
        let Some(mut record) = self.kept.attempt.clone() else {
            return Ok(None);
        };
        match record.state {
            State::Dispatched => {
                let landed = record.resolve(remote).await?;
                let mut kept = self.kept.clone();
                let outcome = match landed {
                    true => Some(Fate::Landed),
                    false => self.missed(),
                };
                if let Some(outcome) = outcome {
                    let first = self.count_first;
                    kept.counted.add(&record.nonce, outcome, first);
                }
                if landed {
                    record.state = State::Landed;
                } else {
                    if record.over.is_none()
                        && (kept.train_gate.is_some() || record.gate_free())
                        && matches!(self.sent, Sent::Yes(_))
                    {
                        kept.train_refusals = kept.train_refusals.saturating_add(1);
                    }
                    // A fenced miss settles the push only. Retain the passed
                    // group and its jobs until the next look revalidates them.
                    if record.over.is_none() {
                        if kept.untold.as_ref() == Some(&record.ask.request) {
                            // The fence made the miss final, so this holds also if the save
                            // after it fails. It is stated once the miss is saved.
                            owe(self.hub.as_ref(), &self.repo, &record.ask, true).await?;
                            self.owes = true;
                        }
                        kept.queue.settle(&record.ask, false)?;
                    }
                    record.state = State::Missed;
                }
                kept.attempt = Some(record);
                self.save(kept).await?;
            }
            State::Landed => {
                record
                    .verify_landed(remote, &self.kept, self.hub.as_ref())
                    .await?;
                self.refresh().await?;
            }
            State::Missed | State::Finished => return Ok(None),
        }
        Ok(self.record().filter(|r| r.state == State::Landed))
    }

    #[cfg(test)]
    pub(crate) async fn confirmed_tip(&mut self, tip: &str, ask: &LandAsk) -> Result<()> {
        let mut kept = self.kept.clone();
        let active = kept.queue.begin(ask)?;
        kept.settle_tip(tip, &active)?;
        self.save(kept).await
    }

    pub async fn finish(&mut self, remote: &Remotes) -> Result<()> {
        let mut record = self
            .recover(remote)
            .await?
            .context("no landed record to finish")?
            .clone();
        for event in record.events()? {
            state_once(self.hub.as_ref(), event).await?;
        }
        for ask in record.asks() {
            self.end_fences(ask.pr).await?;
            if !self.owes {
                continue;
            }
            // Before the save: until then a restart does all this again.
            let (hub, repo) = (self.hub.clone(), self.repo.clone());
            let asks = self.queue().asks().iter().chain([ask]);
            let same = asks.filter(|a| a.pr == ask.pr && a.head == ask.head);
            let requests: Vec<_> = same.map(|a| a.request.clone()).collect();
            let landed = (ask.pr, ask.head.as_str());
            let queue = self.queue().clone();
            let asked = |id: &str| queue.asked(id);
            self.while_held(end_owed(hub.as_ref(), &repo, landed, &requests, asked))
                .await?;
        }
        let mut kept = self.kept.clone();
        kept.remember_refs(&record);
        if let Some(over) = &record.over {
            // An ask for this head has what it asked for. One whose refusal is still to
            // be stated ends by that.
            let refusing = self.refusing().map(|a| a.request.as_str());
            kept.queue.landed(record.ask.pr, &record.ask.head, refusing);
            let landed = Ended::Landed(Merged {
                merge: record.staged.merge.clone(),
                previous_main: record.staged.main.clone(),
                unmet: over.unmet.clone(),
            });
            self.end(&mut kept, &record.ask.request, landed).await?;
        } else {
            if record.train.is_some() {
                for member in record.prefix() {
                    kept.queue.landed(member.ask.pr, &member.ask.head, None);
                }
                record.archive_overlaps(self.hub.as_ref()).await?;
            }
            kept.settle_tip(&record.staged.merge, &record.ask)?;
            if record.train.as_ref().is_some_and(|train| !train.stack) {
                let open: BTreeSet<_> = kept.queue.asks().iter().map(|ask| &ask.request).collect();
                for member in &mut kept.train {
                    if open.contains(&member.request)
                        && let Some(waited) = &mut member.recipe_wait
                    {
                        *waited = waited.saturating_add(1);
                    }
                }
                let requests: BTreeSet<_> = kept
                    .train
                    .iter()
                    .filter(|member| open.contains(&member.request))
                    .map(|member| member.request.clone())
                    .collect();
                kept.train_wait = (!requests.is_empty()).then(|| TrainWait {
                    since: hgl_ai_kit::clock::whole_second_up(self.hub.clock().now()),
                    requests,
                });
            }
        }
        kept.fences.retain(|f| !record.asks().any(|a| a.pr == f.pr));
        record.state = State::Finished;
        kept.attempt = Some(record);
        self.save(kept).await
    }

    /// One conditional delete per settlement. Keep the lease through a slow mirror read.
    pub async fn unstage(&mut self, remote: &Remotes) -> Result<()> {
        self.clean_one(async |pr, merge: String| remote.unstage_pair(pr, &merge).await)
            .await
    }

    async fn clean_one(
        &mut self,
        delete: impl AsyncFnOnce(u64, String) -> Result<()>,
    ) -> Result<()> {
        let Some((pr, merge)) = self.kept.unstage.front().cloned() else {
            return Ok(());
        };
        // Only a mirror failure can be deferred. Propagate a lost lease.
        let result = self
            .while_held(async { Ok(delete(pr, merge).await) })
            .await?;
        let mut kept = self.kept.clone();
        if let Err(e) = result {
            tracing::warn!(pr, why = %e, "staged ref not deleted");
            if kept.unstage.len() == 1 {
                return Ok(());
            }
            kept.unstage.rotate_left(1);
        } else {
            kept.unstage.pop_front();
        }
        self.save(kept).await
    }
}

impl Kept {
    pub(super) fn remember_refs(&mut self, record: &Record) {
        let mut enqueue = |pair| {
            if !self.unstage.contains(&pair) {
                self.unstage.push_back(pair);
            }
        };
        if let Some(train) = &record.train {
            // Batch merges are local. Only individual gates staged mirror refs.
            for pair in &train.mirror_refs {
                enqueue(pair.clone());
            }
        } else if self.train_gate.is_none() {
            // A repository train of one uses a single mark until settle_tip.
            enqueue((record.staged.pr, record.staged.merge.clone()));
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn slow_cleanup_renews_the_lease_and_a_rejected_ref_yields_across_takeover() -> Result<()> {
    use crate::settings::seconds;
    use hgl_ai_kit::{clock::Clock, hub::memory::MemoryHub};
    let (memory, clock) = MemoryHub::scripted();
    let hub = Arc::new(memory.connect("lander"));
    let ttl = seconds(120);
    let mut journal = Journal::acquire(hub.clone(), "demo", "one", ttl).await?;
    let mut kept = journal.kept.clone();
    kept.unstage
        .extend([(1, "a".repeat(40)), (2, "b".repeat(40))]);
    journal.save(kept).await?;
    journal
        .clean_one(async |pr, _| {
            assert_eq!(pr, 1);
            anyhow::bail!("rejected")
        })
        .await?;
    journal.release().await?;
    let mut next = Journal::acquire(hub.clone(), "demo", "two", ttl).await?;
    {
        let end = clock.now() + seconds(130);
        let cleanup = next.clean_one(async |pr, merge| {
            assert_eq!((pr, merge), (2, "b".repeat(40)));
            clock.until(end).await;
            Ok(())
        });
        tokio::pin!(cleanup);
        assert!(futures::poll!(&mut cleanup).is_pending());
        clock.advance(ttl / 2);
        assert!(futures::poll!(&mut cleanup).is_pending());
        clock.advance(seconds(70));
        cleanup.await?;
    }
    next.release().await?;
    let last = Journal::acquire(hub, "demo", "three", ttl).await?;
    assert_eq!(
        last.kept.unstage.into_iter().collect::<Vec<_>>(),
        [(1, "a".repeat(40))]
    );
    Ok(())
}
