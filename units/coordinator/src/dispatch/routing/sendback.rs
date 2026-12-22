//! Send failed work back to the seat that wrote it, once for each visit of a
//! head. From verdict.rs (verdict), state.rs (author_seats, current_seats)
//! and the findings branch of routing.rs.
//!
//! A bound author gets the note first, then the decision that names it. A pin
//! update has no author to answer, so its failure starts an implementor: the
//! bind, the decision with the binding, then the note.
use super::*;
use crate::{
    proof::Objection,
    redact::quoted,
    refusal::{Fault, Refusal},
};
use hgl_ai_kit::{Place, hub};
use std::fmt::Write;

enum Author {
    /// The task's bound implementor, or the topic of the control seat that
    /// works the task itself.
    Bound(Seat),
    /// A pin worker answers nothing.
    Pin,
}

fn author(row: &Row, c: &Candidate, pool: &Pool<'_>) -> Result<Author, String> {
    let task = &row.task;
    let worker = task.worker("impl");
    if pool
        .snapshot
        .workers
        .get(&worker)
        .is_some_and(|h| !h.cleared && h.current.is_some())
    {
        return Ok(Author::Bound(worker.seat()));
    }
    let seat = match &row.work.control {
        Some(name) => Seat::Topic {
            name: name.clone(),
            repo: task.repo.clone(),
            issue: task.issue,
        },
        None => row.review.writers.unassigned_author(&c.head)?,
    };
    match &seat {
        Seat::Topic { name, .. } if pool.rules.seat.iter().any(|s| &s.name == name) => {
            Ok(Author::Bound(seat))
        }
        Seat::Topic { name, .. } => Err(format!("control seat {name} is not configured")),
        _ => Ok(Author::Pin),
    }
}

/// Bind an implementor for the pin update, by the rules that start any task.
/// Its open PR is the work being admitted, so it takes no second place there.
fn take_over(task: &Task, c: &Candidate, pool: &Pool<'_>) -> Result<crate::Recommendation, String> {
    let mut snapshot = pool.snapshot.clone();
    if let Some(open) = snapshot.pulls.get_mut(&task.repo) {
        open.remove(&c.pr);
    }
    snapshot.slots.remove(task);
    let pool = Pool {
        snapshot: &snapshot,
        ..*pool
    };
    pool.recommend(
        &task.worker("impl"),
        c.class.complexity,
        Request::Bind,
        None,
    )
}

async fn text(
    hub: &dyn Hub,
    task: &Task,
    c: &Candidate,
    what: &str,
    objections: &[Objection],
    faults: &[(&Refusal, Fault)],
    tuning: &Tuning,
) -> Result<String> {
    let shown = |s: &str| quoted(s, tuning.sendback_evidence_bytes);
    let mut out = format!(
        "[coord] Sendback {}#{} at {}: {what}.\n",
        task.repo, c.pr, c.head
    );
    for o in objections {
        // The saved receipt keeps one bounded line. Give the author the whole
        // text while EVT still holds the original.
        let whole = hub.read_at(&Place::new(hub::EVENTS, o.seq)).await?;
        let field = |k: &str| {
            whole
                .as_ref()
                .and_then(|m| m.body[k].as_str())
                .filter(|s| !s.trim().is_empty())
        };
        write!(
            out,
            "\nFindings from {} ({}), receipt at EVT {}:\n\n{}",
            o.reviewer,
            o.model,
            o.seq,
            shown(field("evidence").unwrap_or(&o.summary))
        )?;
        if let Some(limits) = field("limitations") {
            write!(out, "\nLimitations:\n\n{}", shown(limits))?;
        }
    }
    for (r, fault) in faults {
        let onto = r.main.as_deref().unwrap_or("main");
        let what = match fault {
            Fault::Gate => "The gate failed on this head merged onto",
            Fault::Conflict => "This head has a merge conflict with",
        };
        write!(
            out,
            "\n{what} {onto} (land ask {}, {} at EVT {}):\n\n{}",
            r.request,
            r.failure,
            r.seq,
            // Bounded when it was kept.
            quoted(&r.line, usize::MAX)
        )?;
    }
    Ok(out)
}

/// What to do about this visit's findings and failed gates, if it has any.
pub(super) async fn correct(
    hub: &dyn Hub,
    row: &Row,
    c: &Candidate,
    pool: &Pool<'_>,
    objections: Vec<Objection>,
    tuning: &Tuning,
) -> Result<Option<Intent>> {
    let faults = row.refusals.faults(c.pr, &c.head, row.review.ready_after());
    let mut why = Vec::new();
    if !objections.is_empty() {
        why.push(("receipt-findings", "review findings"));
    }
    for (fault, rule, what) in [
        (Fault::Conflict, "merge-conflict", "merge conflict"),
        (Fault::Gate, "gate-failed", "failed gate"),
    ] {
        if faults.iter().any(|(_, f)| *f == fault) {
            why.push((rule, what));
        }
    }
    let Some((rule, _)) = why.first() else {
        return Ok(None);
    };
    let what = why.iter().map(|(_, w)| *w).collect::<Vec<_>>().join(", ");
    let mut intent = match author(row, c, pool) {
        Err(e) => {
            let why = format!("{what}: {e}").into();
            Intent::escalate(c, pool.rules, why, tuning.escalation_bytes)
        }
        Ok(Author::Bound(seat)) => {
            let reason = format!("{what}; {} stays bound", seat.written());
            Intent::new(c, "sendback", Some(seat), reason)
        }
        Ok(Author::Pin) => match take_over(&row.task, c, pool) {
            Ok(pick) => {
                let worker = row.task.worker("impl");
                let reason = format!("{what} on a pin update: {}", pick.reason);
                let mut intent = Intent::new(c, "sendback", Some(worker.seat()), reason);
                intent.reviewer = Some((worker, pick.binding));
                intent
            }
            Err(e) => {
                let reason = format!("{what} on a pin update: no implementor yet: {e}");
                Intent::new(
                    c,
                    "park",
                    None,
                    single_line(&reason, tuning.escalation_bytes),
                )
            }
        },
    };
    intent.rule = Some((*rule).into());
    if intent.action == "sendback" {
        intent.text = Some(text(hub, &row.task, c, &what, &objections, &faults, tuning).await?);
    }
    Ok(Some(intent))
}

impl Row {
    /// Whether this candidate may have to go back. `correct` decides.
    pub(super) fn faulted(&self, c: &Candidate) -> bool {
        let after = self.review.ready_after();
        self.proofs.may_object(c.pr, &c.head, after)
            || !self.refusals.faults(c.pr, &c.head, after).is_empty()
    }

    /// A decision applies to one visit of one head.
    fn visits(&self, order: &Order) -> bool {
        !self.work.ended
            && self.review.visit().is_some_and(|(pr, head, after)| {
                order.visit == after && order.intent.pr == pr && order.intent.head == head
            })
    }
}

impl Order {
    /// A send-back that binds nobody. Its decision names the note.
    pub(super) fn told_first(&self) -> bool {
        self.intent.action == "sendback" && self.intent.reviewer.is_none()
    }

    fn told(&self, t: &Task, note: &Message) -> Draft {
        let mut decision = self.decision(t);
        decision.body["note"] = json!({"stream":note.place.stream,"seq":note.place.seq,
            "id":note.env.id,"time":hgl_ai_kit::clock::utc_stamp(note.env.time)});
        if let Some(seat @ Seat::Worker { .. }) = &self.intent.recipient {
            decision.body["worker"] = json!(seat);
        }
        decision
    }
}

impl Dispatch {
    /// The send-back in force for the current visit. It stays as decided when
    /// more evidence comes or the candidate has to wait, so its author gets
    /// one note. Only a bind that nobody has carried out yet follows new rules.
    pub(super) async fn standing(
        &self,
        hub: &dyn Hub,
        row: &Row,
        rules: Revision,
    ) -> Result<Option<Intent>> {
        let Some(order) = row
            .routing
            .sendback
            .as_ref()
            .filter(|o| o.intent.action == "sendback" && row.visits(o))
        else {
            return Ok(None);
        };
        if !order.sent
            && order.revision != rules
            && let Some(step) = order.step()
            && hub.fetch(&order.id).await?.is_none()
            && reconcile(hub, &step, "", &mut None).await? != Evidence::Written
        {
            return Ok(None);
        }
        Ok(Some(order.intent.clone()))
    }

    /// Finish a send-back that was cut short, before anything else moves on.
    /// A note that is out gets its decision, even when its head has gone. A
    /// bind for a head that has gone is made void, or recorded if it won.
    pub(super) async fn settle(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        let Some(mut order) = j
            .row
            .routing
            .sendback
            .clone()
            .filter(|o| !o.sent && o.intent.action == "sendback")
        else {
            return Ok(());
        };
        let current = j.row.visits(&order);
        if order.told_first() {
            let note = order
                .note(&j.row.task, self.notes.as_ref())
                .context("missing send-back note")?;
            match published(hub, &note, order.intent.recipient.as_ref()).await? {
                Some(seq) => self.decide(hub, &j.row.task, &order, seq).await?,
                None if current => return Ok(()),
                None => (),
            }
        } else if current {
            return Ok(());
        } else if self.retire(hub, j, &order).await? == Evidence::Written {
            let decision = order.decision(&j.row.task);
            if published(hub, &decision, None).await?.is_none() {
                hub.publish(decision).await?;
            }
        }
        order.sent = true;
        j.row.routing.sendback = current.then_some(order);
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(())
    }

    pub(super) async fn tell(&self, hub: &dyn Hub, task: &Task, order: &Order) -> Result<()> {
        let to = order.intent.recipient.as_ref().context("missing author")?;
        let note = order
            .note(task, self.notes.as_ref())
            .context("missing send-back note")?;
        let seq = match published(hub, &note, Some(to)).await? {
            Some(seq) => seq,
            None => self.notes.send(hub, to, note).await?,
        };
        self.decide(hub, task, order, seq).await
    }

    async fn decide(&self, hub: &dyn Hub, task: &Task, order: &Order, seq: u64) -> Result<()> {
        let note = hub
            .read_at(&Place::new(hub::NOTES, seq))
            .await?
            .context("send-back note unavailable")?;
        let decision = order.told(task, &note);
        if published(hub, &decision, None).await?.is_none() {
            hub.publish(decision).await?;
        }
        Ok(())
    }
}
