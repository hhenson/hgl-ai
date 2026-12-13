//! The coordinator responder (hgl-ai#1466): claims and starts the immediate successor of a
//! confirmed landing, recovers an interrupted start, and persists and reports blocks.
//!
//! One pass holds the sequence's lease in `HGL_LOCKS`, so racing consumers (two
//! coordinators, a manual start) take turns. The claim is one CAS on the sequence record
//! that also records the predecessor's proof. The instruction is published under the
//! intent's stable message ID after the lease is confirmed. Recovery looks the ID up in the
//! retained notes before any resend; one older than the notes stream's retention becomes a
//! visible `delivery_ambiguous` block. Sequence, Forge and guard decisions stay here, out of
//! the bridge (hgl-ai#1022).

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError, Lease};
use hgl_ai_proto::{
    Kind, Note, SEQUENCE_PREFIX, SEQUENCE_STATE_KEYS, Seat, TaskKey, dispatch_hold, usage_dispatch,
    utc_stamp,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::intent::{self, Delivery, Intent};
use super::{
    Binding, Block, LandingProof, Phase, Sequence, TaskSequence, Verdict, digest, key, lease_name,
};
use crate::cap::Admission;
use crate::forge::Forge;
use crate::{Result, Settings, invalid, state};

/// Blocks that clear on their own as part of a normal start; recorded, never reported.
const QUIET: &[&str] = &["predecessor_cleanup"];
/// Passes within one call: each write is followed by a fresh evaluation.
const STEPS: usize = 6;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Reported {
    pub code: String,
    pub reference: String,
    pub since: String,
    pub detail: String,
    pub clears: String,
}

impl From<&Block> for Reported {
    fn from(block: &Block) -> Self {
        Self {
            code: block.code.into(),
            reference: block.reference.clone(),
            since: block.since.clone(),
            detail: block.detail.clone(),
            clears: block.clears.into(),
        }
    }
}

impl Reported {
    fn id(&self) -> String {
        format!("{} {}", self.code, self.reference)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Notice {
    pub message_id: String,
    pub body: String,
}

/// `sequence.<digest>.blocks`: what blocks the item and what the controller was told.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Recorded {
    pub item: String,
    pub seat: Seat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<String>,
    pub reasons: Vec<Reported>,
    /// Blockers already reported for this item; a blocker that clears and returns is new.
    #[serde(default)]
    pub notified: BTreeSet<String>,
    /// A report saved before sending, retried until the broker accepts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Notice>,
    pub updated_at: String,
}

/// `sequence.<digest>.blocks`, the state key of a sequence's [`Recorded`] blockers.
pub fn blocks_key(task: &TaskKey) -> String {
    format!("{}.blocks", key(task))
}

/// Purge the blockers record only if it is still at `revision`, the one a pass read under
/// its lease. A newer record, written by another holder after that lease lapsed, is kept
/// with its pending notice. Returns whether it purged.
pub async fn purge_superseded(bus: &Bus, task: &TaskKey, revision: u64) -> Result<bool> {
    match bus.state_update(&blocks_key(task), "", revision).await {
        Ok(_) => Ok(true),
        Err(BusError::Conflict { .. }) => {
            tracing::info!(%task, revision, "keeping a newer sequence blocks record");
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// The recorded blockers of a sequence, for status.
pub(super) async fn recorded(bus: &Bus, task: &TaskKey) -> Result<Option<Recorded>> {
    Ok(bus
        .state_get(&blocks_key(task))
        .await?
        .and_then(|entry| serde_json::from_str(&entry.value).ok()))
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Unregistered,
    /// The responder is switched off for this sequence.
    Off,
    /// Another pass holds the sequence's lease.
    Busy {
        holder: String,
    },
    /// Nothing to start: the current item is unbound, open or awaiting confirmation.
    Waiting {
        phase: Phase,
    },
    /// The broker holds the start at this sequence (published now or found retained).
    Queued {
        item: String,
        seq: u64,
    },
    /// The seat's bridge took the start into a tree or turn.
    Admitted {
        item: String,
        seq: u64,
    },
    Blocked {
        item: String,
        codes: Vec<String>,
    },
    /// The final item landed or the parent closed; no work note.
    Complete,
}

/// Decide what a new set of blockers owes the controller. Pure for unit tests.
fn plan_notice(
    previous: Option<&Recorded>,
    item: &str,
    reasons: &[Reported],
) -> (BTreeSet<String>, bool) {
    let reportable: BTreeSet<String> = reasons
        .iter()
        .filter(|r| !QUIET.contains(&r.code.as_str()))
        .map(Reported::id)
        .collect();
    let notified = previous
        .filter(|p| p.item == item)
        .map(|p| p.notified.clone())
        .unwrap_or_default();
    let new = reportable.difference(&notified).next().is_some();
    let kept = if new {
        reportable
    } else {
        notified.intersection(&reportable).cloned().collect()
    };
    (kept, new)
}

fn notice_body(task: &TaskKey, record: &Recorded) -> String {
    let mut body = format!(
        "[sequence] {}#{} item {} for {} is blocked from starting.\n",
        task.repo, task.issue, record.item, record.seat
    );
    if let Some(landing) = &record.landing {
        body.push_str(&format!("Landing: {landing}\n"));
    }
    for reason in &record.reasons {
        body.push_str(&format!(
            "- {} · {} · since {} · To clear, {}\n",
            reason.detail, reason.reference, reason.since, reason.clears
        ));
    }
    body.push_str(&format!(
        "The responder starts {} itself when the last blocker clears.\n",
        record.item
    ));
    body
}

fn landing(proof: &LandingProof) -> String {
    format!(
        "PR #{} at {} merged as {} into {} (acknowledged {})",
        proof.binding.pr,
        proof.binding.head,
        proof.merge,
        proof.target_branch,
        proof.acknowledged_at
    )
}

/// The registered sequences, by the task each record names.
pub async fn tasks(bus: &Bus) -> Result<Vec<TaskKey>> {
    #[derive(Deserialize)]
    struct Head {
        task: TaskKey,
    }
    let mut out = Vec::new();
    for name in bus.state_keys(SEQUENCE_PREFIX).await? {
        let Some(hex) = name.strip_prefix(SEQUENCE_PREFIX) else {
            continue;
        };
        if hex.len() != 40 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Some(entry) = bus.state_get(&name).await? else {
            continue;
        };
        match serde_json::from_str::<Head>(&entry.value) {
            Ok(head) if key(&head.task) == name => out.push(head.task),
            _ => tracing::warn!("{name}: not a readable task sequence"),
        }
    }
    Ok(out)
}

/// The state keys whose change wakes the responder: the operator's landing log, the
/// coordinator's PR table (each round, the deployed tick), the guards and the sequences.
pub fn wake_keys() -> Vec<&'static str> {
    vec![
        state::KEY_LANDED,
        state::KEY_PRS,
        hgl_ai_proto::capacity::KEY,
        dispatch_hold::KEY,
        "mode",
        usage_dispatch::KEY,
        SEQUENCE_STATE_KEYS,
    ]
}

/// The Forge port and landing target for one parent task.
pub struct Port<F> {
    pub forge: F,
    pub full_repo: String,
    pub target_branch: String,
    pub branch_prefix: String,
}

/// One pass over every registered sequence whose responder is on.
pub async fn round<F: Forge>(
    bus: &Bus,
    settings: &Settings,
    sender: &Seat,
    holder: &str,
    port: &impl Fn(&TaskKey) -> std::result::Result<Port<F>, String>,
) -> Result<Vec<(TaskKey, Result<Outcome>)>> {
    let mut out = Vec::new();
    for task in tasks(bus).await? {
        let result = match port(&task) {
            Ok(port) => {
                TaskSequence {
                    bus,
                    forge: &port.forge,
                    task: &task,
                    full_repo: &port.full_repo,
                    target_branch: &port.target_branch,
                    branch_prefix: &port.branch_prefix,
                }
                .respond(settings, Utc::now, sender, holder, false)
                .await
            }
            Err(reason) => Err(invalid(reason)),
        };
        out.push((task, result));
    }
    Ok(out)
}

/// Reconcile at startup, then on each change to a wake key. Returns when the watch fails,
/// so the coordinator restarts rather than serving without wakeups.
pub async fn serve<F: Forge>(
    bus: &Bus,
    settings: &Settings,
    sender: &Seat,
    holder: &str,
    port: impl Fn(&TaskKey) -> std::result::Result<Port<F>, String>,
) -> Result<()> {
    let mut changes = bus.state_watch(&wake_keys()).await?;
    loop {
        let unit = hgl_ai_bus::upgrade::work().unit().await;
        match round(bus, settings, sender, holder, &port).await {
            Ok(results) => {
                for (task, result) in results {
                    match result {
                        Ok(Outcome::Off | Outcome::Unregistered) => {}
                        Ok(outcome) => tracing::info!(%task, ?outcome, "sequence responder"),
                        Err(e) => tracing::warn!(%task, "sequence responder: {e}"),
                    }
                }
            }
            Err(e) => tracing::warn!("listing task sequences: {e}"),
        }
        drop(unit);
        match changes.next().await {
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
            None => return Err(invalid("the sequence wake watch ended")),
        }
    }
}

enum ClaimStop {
    Blocked(Vec<Reported>),
    Complete,
    Changed,
}

enum AdmissionProof {
    Exact(String),
    Watermark(String),
}

impl<F: Forge> TaskSequence<'_, F> {
    async fn load(&self) -> Result<Option<(Sequence, u64)>> {
        let (entry, revision) = self.bus.state_last(&key(self.task)).await?;
        entry
            .map(|entry| Ok((self.decode(entry)?, revision)))
            .transpose()
    }

    /// One responder pass. `manual` is the operator's takeover through the same claim path,
    /// which also runs while the responder is switched off.
    pub async fn respond(
        &self,
        settings: &Settings,
        now: impl Fn() -> DateTime<Utc> + Copy,
        sender: &Seat,
        holder: &str,
        manual: bool,
    ) -> Result<Outcome> {
        let Some((sequence, _)) = self.load().await? else {
            return Ok(Outcome::Unregistered);
        };
        if !sequence.responder && !manual {
            return Ok(Outcome::Off);
        }
        let mut lease = match self.bus.lock_acquire(&lease_name(self.task), holder).await {
            Ok(lease) => lease,
            Err(BusError::Held { holder, .. }) => return Ok(Outcome::Busy { holder }),
            Err(e) => return Err(e.into()),
        };
        let mut result = Ok(Outcome::Busy {
            holder: "a concurrent sequence edit".into(),
        });
        for _ in 0..STEPS {
            match self.step(settings, now, sender, holder, &mut lease).await {
                Ok(Some(outcome)) => {
                    result = Ok(outcome);
                    break;
                }
                Ok(None) => {}
                Err(crate::Error::Bus(BusError::Conflict { .. })) => {
                    // A concurrent note can occupy our reserved position. Only
                    // the current holder may start another attempt.
                    if let Err(e) = lease.refresh().await {
                        result = Err(e.into());
                        break;
                    }
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if let Err(e) = lease.release().await {
            tracing::warn!(task = %self.task, "releasing the sequence lease: {e}");
        }
        result
    }

    /// `None`: a write was made; evaluate again.
    async fn step(
        &self,
        settings: &Settings,
        now: impl Fn() -> DateTime<Utc> + Copy,
        sender: &Seat,
        holder: &str,
        lease: &mut Lease,
    ) -> Result<Option<Outcome>> {
        let Some((mut sequence, revision)) = self.load().await? else {
            return Ok(Some(Outcome::Unregistered));
        };
        if matches!(
            sequence.intent.as_ref().map(|i| &i.delivery),
            Some(Delivery::Claimed | Delivery::Publishing { .. })
        ) {
            return Box::pin(self.deliver(settings, sequence, revision, now, lease)).await;
        }
        let Some(status) = Box::pin(self.status(settings, now)).await? else {
            return Ok(Some(Outcome::Unregistered));
        };
        if revision != status.revision {
            return Ok(None);
        }
        let index = sequence.completed.len();
        let current = sequence.plan.items[index].clone();
        if self.observe_start(&mut sequence, now()).await? {
            self.save(&sequence, revision).await?;
            return Ok(None);
        }
        if let Some(intent) = sequence.intent.clone() {
            match intent.delivery {
                Delivery::Claimed | Delivery::Publishing { .. } => {
                    unreachable!("claims reconciled before reading status")
                }
                Delivery::Ambiguous { since, .. } => {
                    let reason = Reported {
                        code: "delivery_ambiguous".into(),
                        reference: intent.message_id.clone(),
                        since,
                        detail: format!(
                            "the start for {} is no longer verifiable",
                            intent.recipient
                        ),
                        clears: "check the seat, then switch the responder on again to resend \
                                 or adopt the item's pull request"
                            .into(),
                    };
                    let proof = sequence.completed.last().cloned();
                    self.record(
                        settings,
                        sender,
                        now(),
                        &sequence,
                        &current.id,
                        proof.as_ref(),
                        vec![reason],
                    )
                    .await?;
                    return Ok(Some(Outcome::Blocked {
                        item: current.id,
                        codes: vec!["delivery_ambiguous".into()],
                    }));
                }
                Delivery::Queued { .. } | Delivery::Admitted { .. } => {}
            }
            if sequence.binding.is_none() {
                self.clear().await?;
                let seq = intent.queued_seq().expect("delivered intent");
                return Ok(Some(match intent.delivery {
                    Delivery::Admitted { .. } => Outcome::Admitted {
                        item: current.id,
                        seq,
                    },
                    _ => Outcome::Queued {
                        item: current.id,
                        seq,
                    },
                }));
            }
        }
        let dispatch = status.dispatch;
        match (status.phase, dispatch.verdict) {
            (Phase::Due, Verdict::Eligible) => {
                let (Some(next), Some(start)) = (status.next_due, dispatch.start) else {
                    return Err(invalid("an eligible successor has no start"));
                };
                let Some(super::Observation::Confirmed(proof)) = status.evidence else {
                    return Err(invalid("an eligible successor has no landing proof"));
                };
                let recipient = sequence.plan.seat.clone();
                let class = self
                    .bus
                    .trees()
                    .await?
                    .iter()
                    .filter(|tree| tree.task == *self.task && !tree.review)
                    .find_map(|tree| tree.class);
                sequence.completed.push(proof);
                sequence.binding = None;
                sequence.intent = Some(Intent {
                    message_id: intent::message_id(
                        &digest(self.task),
                        sequence.generation,
                        &next.id,
                        &recipient,
                    ),
                    item: next.id,
                    generation: sequence.generation,
                    recipient,
                    sender: sender.clone(),
                    start,
                    class,
                    claimed_at: utc_stamp(intent::hub_time(lease).await?),
                    hub_claim: true,
                    by: holder.into(),
                    delivery: Delivery::Claimed,
                });
                // The claim: whoever writes this revision first starts the item.
                self.save(&sequence, revision).await?;
                Ok(None)
            }
            (
                Phase::Due | Phase::WaitingForConfirmation | Phase::ParentUnavailable,
                Verdict::Blocked { reasons },
            ) => {
                let proof = match &status.evidence {
                    Some(super::Observation::Confirmed(proof)) => Some(proof),
                    _ => None,
                };
                let reported: Vec<Reported> = reasons.iter().map(Reported::from).collect();
                let codes = reported.iter().map(|r| r.code.clone()).collect();
                self.record(
                    settings,
                    sender,
                    now(),
                    &sequence,
                    &dispatch.item,
                    proof,
                    reported,
                )
                .await?;
                Ok(Some(Outcome::Blocked {
                    item: dispatch.item,
                    codes,
                }))
            }
            (Phase::Complete | Phase::ParentClosed, _) => {
                self.clear().await?;
                Ok(Some(Outcome::Complete))
            }
            (phase, _) => {
                self.clear().await?;
                Ok(Some(Outcome::Waiting { phase }))
            }
        }
    }

    /// Only an unbound, unsent claim needs eligibility checks. Read the parent
    /// after the predecessor, owner-question labels and other dispatch inputs.
    async fn check_claim(
        &self,
        settings: &Settings,
        sequence: &Sequence,
        revision: u64,
        now: impl Fn() -> DateTime<Utc> + Copy,
    ) -> Result<Option<ClaimStop>> {
        let started = sequence.intent.as_ref().expect("claimed intent");
        let proof = sequence.completed.last().expect("claim has a predecessor");
        let prior = self
            .forge
            .pull_identity(&self.task.repo, proof.binding.pr)
            .await?;
        let dispatch = Box::pin(self.due_dispatch(
            settings,
            now,
            &started.recipient,
            &sequence.plan.items[sequence.completed.len()],
            proof,
            Some(&prior.pr.branch),
        ))
        .await;
        let Some(status) = Box::pin(self.status(settings, now)).await? else {
            return Ok(Some(ClaimStop::Changed));
        };
        if status.revision != revision {
            return Ok(Some(ClaimStop::Changed));
        }
        if status.phase == Phase::ParentClosed {
            return Ok(Some(ClaimStop::Complete));
        }
        let dispatch = if status.phase == Phase::Unbound {
            dispatch
        } else {
            status.dispatch
        };
        if let Verdict::Blocked { reasons } = dispatch.verdict {
            return Ok(Some(ClaimStop::Blocked(
                reasons.iter().map(Reported::from).collect(),
            )));
        }
        if dispatch.start != Some(started.start) || dispatch.item != started.item {
            return Ok(Some(ClaimStop::Blocked(vec![Reported {
                code: "assignment_changed".into(),
                reference: started.item.clone(),
                since: utc_stamp(now()),
                detail: "the current start no longer matches the claim".into(),
                clears: "reconcile the assignment and recheck the item".into(),
            }])));
        }
        Ok(None)
    }

    async fn check_hub_gates(
        &self,
        settings: &Settings,
        recipient: &Seat,
        revision: u64,
        now: impl Fn() -> DateTime<Utc>,
    ) -> Result<Option<ClaimStop>> {
        if self.bus.state_last(&key(self.task)).await?.1 != revision {
            return Ok(Some(ClaimStop::Changed));
        }
        let blocks = self.publication_blocks(settings, recipient, now).await;
        Ok((!blocks.is_empty())
            .then(|| ClaimStop::Blocked(blocks.iter().map(Reported::from).collect())))
    }

    /// Publish a claimed start once: reconcile its message ID with the retained notes first.
    async fn deliver(
        &self,
        settings: &Settings,
        mut sequence: Sequence,
        revision: u64,
        now: impl Fn() -> DateTime<Utc> + Copy,
        lease: &mut Lease,
    ) -> Result<Option<Outcome>> {
        let started = sequence.intent.clone().expect("claimed intent");
        // The blocks this start supersedes, read under the lease before it is published.
        let superseded = self
            .bus
            .state_get(&blocks_key(self.task))
            .await?
            .map(|entry| entry.revision);
        let mut revision = revision;
        let mut delivery = started.reconcile_delivery(self.bus, lease).await?;
        if delivery == Delivery::Claimed {
            if sequence.binding.is_some() {
                // A manual bind already started this item. Retire only the
                // unpublished claim at the revision whose binding we saw.
                sequence.intent = None;
                self.save(&sequence, revision).await?;
                return Ok(None);
            }
            let note = self.instruction(&sequence, &started)?;
            let recheck = Box::pin(self.check_claim(settings, &sequence, revision, now));
            let hub_gates =
                Box::pin(self.check_hub_gates(settings, &started.recipient, revision, now));
            let publish = async {
                // Only reserve the broker position after both guards pass.
                // The CAS fences edits and lets a transfer close this position.
                let position = self.bus.reserve_note_position().await?;
                let mut publishing = sequence.clone();
                publishing.intent.as_mut().expect("claimed intent").delivery =
                    Delivery::Publishing {
                        after: position.after,
                        stream_created: Some(position.stream_created.clone()),
                    };
                lease.refresh().await?;
                revision = self.save(&publishing, revision).await?;
                lease.refresh().await?;
                // The reservation CAS can stall after the first gate read.
                // Leave Publishing intact on refusal so the next pass fences
                // and reconciles this exact position before it retries.
                if let Some(stop) = self
                    .check_hub_gates(settings, &started.recipient, revision, now)
                    .await?
                {
                    return Ok(Admission::Refused(stop));
                }
                Ok(Admission::Sent(
                    self.bus
                        .send_with_id_after(&note, &started.message_id, &position)
                        .await?,
                ))
            };
            let attempt = if note.kind == Kind::Assign {
                let dispatch = crate::cap::Dispatch::new(
                    settings,
                    self.bus,
                    crate::exec::GhLaunch::Unattended,
                );
                let refused = |why| {
                    ClaimStop::Blocked(vec![Reported {
                        code: "dispatch_capacity".into(),
                        reference: started.item.clone(),
                        since: utc_stamp(now()),
                        detail: why,
                        clears: "retry when capacity is available".into(),
                    }])
                };
                Box::pin(dispatch.guarded(
                    &note,
                    None,
                    None,
                    refused,
                    (recheck, hub_gates),
                    publish,
                ))
                .await?
            } else if let Some(stop) = recheck.await? {
                Admission::Refused(stop)
            } else if let Some(stop) = hub_gates.await? {
                Admission::Refused(stop)
            } else {
                publish.await?
            };
            let seq = match attempt {
                Admission::Sent(receipt) => receipt.seq,
                Admission::Refused(ClaimStop::Changed) => return Ok(None),
                Admission::Refused(ClaimStop::Complete) => {
                    self.clear().await?;
                    return Ok(Some(Outcome::Complete));
                }
                Admission::Refused(ClaimStop::Blocked(reasons)) => {
                    let codes = reasons.iter().map(|r| r.code.clone()).collect();
                    self.record(
                        settings,
                        &started.sender,
                        now(),
                        &sequence,
                        &started.item,
                        sequence.completed.last(),
                        reasons,
                    )
                    .await?;
                    return Ok(Some(Outcome::Blocked {
                        item: started.item,
                        codes,
                    }));
                }
            };
            delivery = Delivery::Queued {
                seq,
                at: utc_stamp(now()),
            };
        }
        let intent = sequence.intent.as_mut().expect("claimed intent");
        intent.delivery = delivery;
        let seq = intent.queued_seq();
        self.save(&sequence, revision).await?;
        let Some(seq) = seq else { return Ok(None) };
        // The queued start supersedes the blocks read above, so a racing pass that finds the
        // lease held leaves none behind (hgl-ai#1570). Only that revision is purged: a pass
        // stalled past its lease keeps a newer holder's record and pending notice.
        if let Some(superseded) = superseded {
            purge_superseded(self.bus, self.task, superseded).await?;
        }
        Ok(Some(Outcome::Queued {
            item: started.item,
            seq,
        }))
    }

    fn instruction(&self, sequence: &Sequence, started: &Intent) -> Result<Note> {
        let index = sequence.completed.len();
        let (Some(proof), Some(predecessor)) = (
            sequence.completed.last(),
            index.checked_sub(1).map(|i| &sequence.plan.items[i]),
        ) else {
            return Err(invalid("a start needs a confirmed predecessor"));
        };
        Ok(intent::instruction(
            self.task,
            self.target_branch,
            started,
            &sequence.plan.items[index],
            predecessor,
            proof,
            index + 1 == sequence.plan.items.len(),
        ))
    }

    /// Adopt a successor before declaring expiry or releasing a retry. The
    /// caller commits the observation and any plan change in the same CAS.
    pub(super) async fn observe_start(
        &self,
        sequence: &mut Sequence,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let Some(intent) = sequence.intent.as_ref() else {
            return Ok(false);
        };
        if matches!(
            intent.delivery,
            Delivery::Claimed | Delivery::Publishing { .. }
        ) {
            return Ok(false);
        }
        let item = intent.item.clone();
        let adopted = sequence.binding.is_none() && self.adopt_pull(sequence, &item).await?;
        let intent = sequence.intent.as_mut().expect("current item");
        let seq = match intent.delivery {
            Delivery::Queued { seq, .. } | Delivery::Ambiguous { seq: Some(seq), .. } => seq,
            Delivery::Ambiguous { seq: None, .. } if sequence.binding.is_some() => {
                // A legacy claim has no broker sequence to mark admitted.
                sequence.intent = None;
                return Ok(true);
            }
            _ => return Ok(adopted),
        };
        let evidence = self
            .admission(intent, seq, sequence.binding.as_ref())
            .await?;
        // A watermark may come from a replacement stream. Verify the
        // queued ID *after* reading it, even on the first pass after expiry.
        if !matches!(evidence, Some(AdmissionProof::Exact(_)))
            && matches!(intent.delivery, Delivery::Queued { .. })
            && self
                .bus
                .note_id_at(seq, &intent.recipient, &intent.message_id)
                .await?
                != Some(true)
        {
            intent.delivery = Delivery::Ambiguous {
                since: utc_stamp(now),
                seq: Some(seq),
                candidate: false,
            };
            return Ok(true);
        }
        if let Some(AdmissionProof::Exact(evidence) | AdmissionProof::Watermark(evidence)) =
            evidence
        {
            intent.delivery = Delivery::Admitted {
                seq,
                at: utc_stamp(now),
                evidence,
            };
            return Ok(true);
        }
        Ok(adopted)
    }

    /// Evidence that the seat's bridge took the queued start: a tree made or handed off by
    /// it, a turn admitting it, or the item's bound pull request.
    async fn admission(
        &self,
        started: &Intent,
        seq: u64,
        binding: Option<&Binding>,
    ) -> Result<Option<AdmissionProof>> {
        if let Some(binding) = binding {
            return Ok(Some(AdmissionProof::Exact(format!(
                "PR #{} bound",
                binding.pr
            ))));
        }
        // An ordinary assignment can take the exact slot, even for this task
        // and seat. Neither a tree sequence nor a turn watermark identifies it.
        let ambiguous = matches!(started.delivery, Delivery::Ambiguous { .. });
        let trees = if ambiguous {
            self.bus.trees_strict().await?
        } else {
            self.bus.trees().await?
        };
        let mut watermark = None;
        for tree in trees.iter().filter(|tree| {
            tree.seat == started.recipient && tree.task == *self.task && !tree.review
        }) {
            if tree
                .sequence_start
                .as_ref()
                .is_some_and(|start| start.seq == seq && start.message_id == started.message_id)
            {
                return Ok(Some(AdmissionProof::Exact(format!(
                    "HGL_TREES {}/{} admitted {} at note #{seq}",
                    tree.host, tree.seat, started.message_id
                ))));
            }
            if !ambiguous && let Some(n) = tree.seq.max(tree.handoff_seq).filter(|n| *n >= seq) {
                watermark = Some(AdmissionProof::Watermark(format!(
                    "HGL_TREES {}/{} at note #{n}",
                    tree.host, tree.seat
                )));
            }
        }
        if ambiguous || watermark.is_some() {
            return Ok(watermark);
        }
        Ok(self
            .bus
            .hosts()
            .await?
            .iter()
            .flat_map(|host| &host.seats)
            .filter(|seat| seat.seat == started.recipient)
            .filter_map(|seat| seat.turn.as_ref())
            .find(|turn| {
                turn.task.as_ref() == Some(self.task) && !turn.review && turn.through >= Some(seq)
            })
            .map(|turn| {
                AdmissionProof::Watermark(format!(
                    "turn through note #{}",
                    turn.through.expect("compared above")
                ))
            }))
    }

    /// Bind the started item's pull request from the coordinator's PR table (`# taskpr`),
    /// the writer's normal path, so its landing also needs no controller turn.
    async fn adopt_pull(&self, sequence: &mut Sequence, item: &str) -> Result<bool> {
        let Some(table) = self.bus.state_get(state::KEY_PRS).await? else {
            return Ok(false);
        };
        let issue = self.task.issue.to_string();
        let Some(pr) = table.value.lines().find_map(|line| {
            let mut fields = line.strip_prefix("# taskpr\t")?.split('\t');
            (fields.next()?.eq_ignore_ascii_case(&self.task.repo) && fields.next()? == issue)
                .then(|| fields.next()?.parse::<u64>().ok())
                .flatten()
        }) else {
            return Ok(false);
        };
        if sequence
            .completed
            .iter()
            .any(|proof| proof.binding.pr == pr)
        {
            return Ok(false);
        }
        let pull = self.forge.pull_identity(&self.task.repo, pr).await?;
        match self
            .prepare_binding(
                sequence,
                item,
                Binding {
                    pr,
                    head: pull.pr.head,
                },
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(crate::Error::Invalid(reason)) => {
                tracing::info!(task = %self.task, pr, "not binding the started item: {reason}");
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    async fn clear(&self) -> Result<()> {
        let name = blocks_key(self.task);
        if self.bus.state_get(&name).await?.is_some() {
            self.bus.state_del(&name).await?;
        }
        Ok(())
    }

    /// Persist the blockers, then report a new or changed one once. A failed report stays
    /// pending in the record and is retried on the next pass, across restarts.
    #[allow(clippy::too_many_arguments)]
    async fn record(
        &self,
        settings: &Settings,
        sender: &Seat,
        now: DateTime<Utc>,
        sequence: &Sequence,
        item: &str,
        proof: Option<&LandingProof>,
        reasons: Vec<Reported>,
    ) -> Result<()> {
        let name = blocks_key(self.task);
        let (entry, mut revision) = self.bus.state_last(&name).await?;
        let previous: Option<Recorded> =
            entry.and_then(|entry| serde_json::from_str(&entry.value).ok());
        let mut reasons = reasons;
        // A blocker keeps the time it was first seen, so an unchanged block writes nothing
        // (each write would wake the responder again).
        if let Some(previous) = previous.as_ref().filter(|p| p.item == item) {
            for reason in &mut reasons {
                if let Some(seen) = previous.reasons.iter().find(|p| p.id() == reason.id()) {
                    reason.since.clone_from(&seen.since);
                }
            }
        }
        let (notified, new) = plan_notice(previous.as_ref(), item, &reasons);
        let mut record = Recorded {
            item: item.into(),
            seat: sequence.plan.seat.clone(),
            landing: proof.map(landing),
            reasons,
            notified,
            pending: previous
                .as_ref()
                .filter(|p| p.item == item)
                .and_then(|p| p.pending.clone()),
            updated_at: utc_stamp(now),
        };
        if new {
            let fingerprint = Sha256::digest(
                record
                    .notified
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            record.pending = Some(Notice {
                message_id: format!(
                    "sequence-block/{}/{}/{}",
                    digest(self.task),
                    item,
                    hex::encode(&fingerprint[..8])
                ),
                body: notice_body(self.task, &record),
            });
        }
        let unchanged = previous.as_ref().is_some_and(|p| {
            p.item == record.item
                && p.reasons == record.reasons
                && p.notified == record.notified
                && p.pending == record.pending
        });
        if !unchanged {
            let value = serde_json::to_string(&record).expect("sequence blocks encode");
            revision = self.bus.state_replace(&name, &value, revision).await?;
        }
        let Some(notice) = record.pending.clone() else {
            return Ok(());
        };
        let retained = self
            .bus
            .retained_note(Some(&settings.controller), 1, &notice.message_id)
            .await?;
        if retained.is_none() {
            let mut note = Note::new(
                sender.clone(),
                settings.controller.clone(),
                Kind::Note,
                notice.body,
            );
            note.repo = Some(self.task.repo.clone());
            note.issue = self.task.issue;
            if let Err(e) = self.bus.send_with_id(&note, &notice.message_id).await {
                tracing::warn!(task = %self.task, "reporting a sequence block (retried): {e}");
                return Ok(());
            }
        }
        record.pending = None;
        let value = serde_json::to_string(&record).expect("sequence blocks encode");
        self.bus.state_replace(&name, &value, revision).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(code: &str, reference: &str) -> Reported {
        Reported {
            code: code.into(),
            reference: reference.into(),
            since: "20261207T180000Z".into(),
            detail: "detail".into(),
            clears: "clear it".into(),
        }
    }

    fn recorded(item: &str, notified: &[&str]) -> Recorded {
        Recorded {
            item: item.into(),
            seat: Seat::new("w1").unwrap(),
            landing: None,
            reasons: vec![],
            notified: notified.iter().map(|s| s.to_string()).collect(),
            pending: None,
            updated_at: "20261207T180000Z".into(),
        }
    }

    #[test]
    fn a_new_blocker_is_reported_once_and_a_cleared_one_is_forgotten() {
        let hold = reason("dispatch_hold", "dispatch.hold #1");
        let turn = reason("active_turn", "HGL_HOSTS turn");
        let (notified, new) = plan_notice(None, "B", std::slice::from_ref(&hold));
        assert!(new);
        let first = Recorded {
            notified,
            ..recorded("B", &[])
        };
        let (again, new) = plan_notice(Some(&first), "B", std::slice::from_ref(&hold));
        assert!(!new, "a repeat through restart is suppressed");
        assert_eq!(again, first.notified);
        let (both, new) = plan_notice(Some(&first), "B", &[hold.clone(), turn.clone()]);
        assert!(new, "an added blocker is a change");
        let second = Recorded {
            notified: both,
            ..recorded("B", &[])
        };
        let (narrowed, new) = plan_notice(Some(&second), "B", std::slice::from_ref(&turn));
        assert!(!new, "a blocker clearing is not reported");
        let third = Recorded {
            notified: narrowed,
            ..recorded("B", &[])
        };
        let (_, new) = plan_notice(Some(&third), "B", &[hold.clone(), turn]);
        assert!(new, "a blocker that returns is new again");
        let (_, new) = plan_notice(Some(&first), "C", std::slice::from_ref(&hold));
        assert!(new, "another item starts afresh");
    }

    #[test]
    fn the_cleanup_wait_is_recorded_but_not_reported() {
        let cleanup = reason("predecessor_cleanup", "HGL_TREES handoff #3");
        let (notified, new) = plan_notice(None, "B", &[cleanup]);
        assert!(!new);
        assert!(notified.is_empty());
    }

    #[test]
    fn the_report_names_task_item_seat_landing_reason_since_and_clearance() {
        let task = TaskKey {
            repo: "alpha".into(),
            issue: 7,
        };
        let mut record = recorded("B", &[]);
        record.landing = Some("PR #41 at 1111 merged as 4444 into trunk".into());
        record.reasons = vec![reason("dispatch_hold", "dispatch.hold #1")];
        let body = notice_body(&task, &record);
        for part in [
            "alpha#7",
            "item B",
            "for w1",
            "PR #41",
            "dispatch.hold #1",
            "since 20261207T180000Z",
            "To clear, clear it",
        ] {
            assert!(body.contains(part), "{part} missing from {body}");
        }
    }
}
