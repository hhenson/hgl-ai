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

/// The rule of a send-back for review findings.
pub(super) const FINDINGS: &str = "receipt-findings";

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
async fn take_over(
    hub: &dyn Hub,
    row: &Row,
    c: &Candidate,
    pool: &Pool<'_>,
) -> Result<Result<crate::Recommendation, String>> {
    let task = &row.task;
    let worker = task.worker("impl");
    let mut snapshot = pool.snapshot.clone();
    // A retry competes for its own reservation, never against it.
    if let Some((w, b)) = bound(row.routing.sendback.as_ref())
        && snapshot.pending.get(w) == Some(b)
    {
        snapshot.pending.remove(w);
    }
    Dispatch::slots(hub, &mut snapshot).await?;
    Dispatch::restore(hub, task, &mut snapshot).await?;
    if let Some(open) = snapshot.pulls.get_mut(&task.repo) {
        open.remove(&c.pr);
    }
    snapshot.slots.remove(task);
    let pool = Pool {
        snapshot: &snapshot,
        ..*pool
    };
    let pick = pool.recommend(&worker, c.class.complexity, Request::Bind, None);
    Ok(pick.map_err(String::from))
}

fn bound(order: Option<&Order>) -> Option<&(Worker, Binding)> {
    order?.intent.reviewer.as_ref()
}

pub(super) const CUT: &str = "> … (cut here; the EVT place has the rest)\n";

/// Bytes of a character in the note's JSON.
fn cost(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\t' => 2,
        c if c < ' ' => 6,
        c => c.len_utf8(),
    }
}

pub(super) fn encoded(s: &str) -> usize {
    s.chars().map(cost).sum()
}

/// One review or refusal: what names it, then what it says.
pub(super) struct Item {
    pub seq: u64,
    pub head: String,
    pub parts: Vec<String>,
}

/// Join the items within `max_bytes` as JSON. Every item stays named by its
/// place while there is room at all. What they say is cut first, from the end.
pub(super) fn fit(title: String, items: &[Item], max_bytes: usize) -> String {
    let more = |n: usize, seq: u64| format!("\nand {n} more, the last at EVT {seq}\n");
    let mut room = max_bytes.saturating_sub(encoded(&title));
    let mut named = 0;
    for (i, item) in items.iter().enumerate() {
        let left = items.len() - i - 1;
        let tail = if left > 0 {
            encoded(&more(left, u64::MAX))
        } else {
            0
        };
        let need = encoded(&item.head) + encoded(CUT);
        if need + tail > room {
            break;
        }
        room -= need;
        named += 1;
    }
    let rest = &items[named..];
    let last = rest.iter().map(|i| i.seq).max();
    let tail = last.map(|seq| more(rest.len(), seq)).unwrap_or_default();
    room = room.saturating_sub(encoded(&tail));
    let mut out = title;
    for item in &items[..named] {
        out.push_str(&item.head);
        for part in &item.parts {
            let need = encoded(part);
            if need <= room {
                room -= need;
                out.push_str(part);
                continue;
            }
            // The newline that ends the last line shown.
            let mut left = room.saturating_sub(2);
            let kept = part.chars().take_while(|&c| {
                let fits = cost(c) <= left;
                left = left.saturating_sub(cost(c));
                fits
            });
            let kept: String = kept.collect();
            if !kept.trim().is_empty() {
                out.push_str(kept.trim_end());
                out.push('\n');
            }
            // Its room was kept with the item's head.
            out.push_str(CUT);
            room = 0;
            break;
        }
    }
    out + &tail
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
    let title = format!(
        "[coord] Sendback {}#{} at {}: {what}.\n",
        task.repo, c.pr, c.head
    );
    let mut items = Vec::new();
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
        let evidence = shown(field("evidence").unwrap_or(&o.summary));
        let mut parts = vec![format!("\n{evidence}")];
        if let Some(limits) = field("limitations") {
            parts.push(format!("\nLimitations:\n\n{}", shown(limits)));
        }
        items.push(Item {
            seq: o.seq,
            head: format!(
                "\nFindings from {} ({}), receipt at EVT {}:\n",
                o.reviewer, o.model, o.seq
            ),
            parts,
        });
    }
    // The newest answer describes the head best.
    for (r, fault) in faults.iter().rev() {
        let onto = r.main.as_deref().unwrap_or("main");
        let what = match fault {
            Fault::Gate => "The gate failed on this head merged onto",
            Fault::Conflict => "This head has a merge conflict with",
        };
        items.push(Item {
            seq: r.seq,
            head: format!(
                "\n{what} {onto} (land ask {}, {} at EVT {}):\n",
                r.request, r.failure, r.seq
            ),
            // Bounded when it was kept.
            parts: vec![format!("\n{}", quoted(&r.line, usize::MAX))],
        });
    }
    Ok(fit(title, &items, tuning.sendback_note_bytes))
}

/// Whether this visit's faults start an implementor for a pin update. `entry`
/// is the newest `main` that is known, and the queue's entry in force.
pub(super) fn starts(
    row: &Row,
    c: &Candidate,
    pool: &Pool<'_>,
    objections: &[Objection],
    entry: (Option<(u64, &str)>, Option<&str>),
) -> bool {
    (!objections.is_empty() || !row.faults(entry).is_empty())
        && matches!(author(row, c, pool), Ok(Author::Pin))
}

/// What to do about this visit's findings and failed gates, if it has any.
pub(super) async fn correct(
    hub: &dyn Hub,
    row: &Row,
    c: &Candidate,
    pool: &Pool<'_>,
    objections: &[Objection],
    entry: (Option<(u64, &str)>, Option<&str>),
    tuning: &Tuning,
) -> Result<Option<Intent>> {
    let faults = row.faults(entry);
    let mut why = Vec::new();
    if !objections.is_empty() {
        why.push((FINDINGS, "review findings"));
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
    let mut what = why.iter().map(|(_, w)| *w).collect::<Vec<_>>().join(", ");
    // The reviewer has answered the author's dispute at this head.
    if objections
        .iter()
        .any(|o| row.routing.disputed(c.pr, &c.head, &o.role))
    {
        what += " after a dispute, so only a new head enters review again";
    }
    let mut intent = match author(row, c, pool) {
        Err(e) => {
            let why = format!("{what}: {e}").into();
            Intent::escalate(c, pool.rules, why, tuning.escalation_bytes)
        }
        Ok(Author::Bound(seat)) => {
            let reason = format!("{what}; {} stays bound", seat.written());
            Intent::new(c, "sendback", Some(seat), reason)
        }
        Ok(Author::Pin) => match take_over(hub, row, c, pool).await? {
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
        intent.text = Some(text(hub, &row.task, c, &what, objections, &faults, tuning).await?);
        let mut newest = faults.iter().rev();
        intent.conflict = newest
            .find(|(_, fault)| *fault == Fault::Conflict)
            .and_then(|(r, _)| r.main.clone());
    }
    Ok(Some(intent))
}

impl Row {
    /// This visit's faults that still stand. `entry` is as in [`starts`].
    pub(super) fn faults(
        &self,
        (main, newer): (Option<(u64, &str)>, Option<&str>),
    ) -> Vec<(&Refusal, Fault)> {
        let visit = self.review.visit();
        visit.map_or_else(Vec::new, |now| {
            let mut found = self.refusals.faults(&now, main);
            found.retain(|(r, _)| {
                newer.is_none_or(|request| r.request == request) && !self.routing.replaced(&now, r)
            });
            found
        })
    }

    /// The implementor has this send-back's note.
    pub(super) fn sent_back(&mut self, order: &Order) {
        if order.intent.action == "sendback"
            && order.intent.recipient == Some(self.task.worker("impl").seat())
        {
            self.last_note = Some(order.note_id());
        }
    }

    /// A decision applies to one visit of one head.
    pub(super) fn visits(&self, order: &Order) -> bool {
        !self.work.ended
            && self.review.visit().is_some_and(|now| {
                now.holds(order.visit) && order.intent.pr == now.pr && order.intent.head == now.head
            })
    }
}

/// A takeover whose bind the bridge refused for a reason that no new try
/// mends. Under the same rules, tell the controller and do not ask again.
#[derive(Serialize, Deserialize)]
pub(super) struct Unbound {
    revision: Revision,
    intent: Intent,
    reason: String,
}

impl Unbound {
    pub(super) fn new(order: &Order, reason: &str, tuning: &Tuning) -> Self {
        Self {
            revision: order.revision,
            intent: Self::plain(&order.intent),
            reason: single_line(reason, tuning.escalation_bytes),
        }
    }

    // What the note says is nothing of the bind, and can be long.
    fn plain(intent: &Intent) -> Intent {
        Intent {
            text: None,
            conflict: None,
            ..intent.clone()
        }
    }

    /// What to do in place of this send-back, if it is the refused one.
    pub(super) fn instead(
        &self,
        want: &Intent,
        c: &Candidate,
        rules: &Rules,
        at: Revision,
        tuning: &Tuning,
    ) -> Option<Intent> {
        if self.revision != at || self.intent != Self::plain(want) {
            return None;
        }
        let why = format!("no implementor took over the pin update: {}", self.reason);
        let mut told = Intent::escalate(c, rules, why.into(), tuning.escalation_bytes);
        told.rule = want.rule.clone();
        Some(told)
    }
}

impl Order {
    /// A send-back that binds nobody, or a contract read. Its decision names
    /// the note.
    pub(super) fn told_first(&self) -> bool {
        matches!(self.intent.action.as_str(), "sendback" | "forward")
            && self.intent.reviewer.is_none()
    }

    fn told(&self, t: &Task, note: &Message) -> Draft {
        let mut decision = self.decision(t);
        decision.body["note"] = crate::dispatch::step::noted(note);
        if let Some(seat @ Seat::Worker { .. }) = &self.intent.recipient {
            decision.body["worker"] = json!(seat);
        }
        decision
    }
}

impl Dispatch {
    /// The send-back in force for the current visit. Once its note or its
    /// bind is out it stays as decided, whatever comes later, so its author
    /// gets one note. Before that nobody was told, so it is decided again.
    pub(super) async fn standing(&self, hub: &dyn Hub, row: &Row) -> Result<Option<Intent>> {
        let Some(order) = row
            .routing
            .sendback
            .as_ref()
            .filter(|o| o.intent.action == "sendback" && row.visits(o))
        else {
            return Ok(None);
        };
        // `settle` has just finished one whose note went first.
        let out = order.sent
            || match order.step() {
                Some(step) => {
                    let step = step.again(row.reopened());
                    hub.fetch(&order.id).await?.is_some()
                        || reconcile(hub, &step, "", &mut None).await? == Evidence::Written
                }
                None => false,
            };
        Ok(out.then(|| order.intent.clone()))
    }

    /// The send-back that a Ready at the same visit comes too late for, if
    /// its author's note is out. Judge it when the Ready is folded: neither
    /// event's EVT place tells which one reached the coordinator first.
    pub(in crate::dispatch) async fn told_before(
        &self,
        hub: &dyn Hub,
        row: &Row,
        m: &Message,
    ) -> Result<Option<String>> {
        let about = m.env.about.as_ref();
        let head = about.and_then(|a| a.head.as_ref());
        let pr = about.and_then(|a| a.pr);
        let Some(order) = row.routing.sendback.as_ref().filter(|o| {
            o.intent.action == "sendback"
                && row.visits(o)
                && head == Some(&o.intent.head)
                && row.review.counts(pr, m.place.seq)
        }) else {
            return Ok(None);
        };
        if let Some(Seat::Topic { name, .. }) = m.env.seat_parts.as_ref().map(|p| &p.seat) {
            let role = m.env.role.as_deref().unwrap_or_default();
            if !row.review.writers.author(name, role, &rules(hub).await?) {
                return Ok(None);
            }
        }
        let out = order.sent
            || match order.note(&row.task, self.notes.as_ref()) {
                Some(note) => published(hub, &note, order.intent.recipient.as_ref())
                    .await?
                    .is_some(),
                None => false,
            };
        Ok(out.then(|| order.id.clone()))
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
            if !self.record_told(hub, &j.row.task, &order).await? && current {
                return Ok(());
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
        if order.told_first() {
            j.row.sent_back(&order);
        }
        j.row.routing.sendback = current.then_some(order);
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(())
    }

    /// Record a send-back, a contract read or a repeated review request whose
    /// note is out. False if it is not.
    pub(in crate::dispatch) async fn record_told(
        &self,
        hub: &dyn Hub,
        task: &Task,
        order: &Order,
    ) -> Result<bool> {
        let note = order
            .note(task, self.notes.as_ref())
            .context("missing note")?;
        let Some(seq) = published(hub, &note, order.intent.recipient.as_ref()).await? else {
            return Ok(false);
        };
        self.decide(hub, task, order, seq).await?;
        Ok(true)
    }

    /// Send an order's note, then its decision. Gives the note's place.
    pub(super) async fn tell(&self, hub: &dyn Hub, task: &Task, order: &Order) -> Result<u64> {
        let to = order
            .intent
            .recipient
            .as_ref()
            .context("missing recipient")?;
        let note = order
            .note(task, self.notes.as_ref())
            .context("missing note")?;
        let seq = match published(hub, &note, Some(to)).await? {
            Some(seq) => seq,
            None => self.notes.send(hub, to, note).await?,
        };
        self.decide(hub, task, order, seq).await?;
        Ok(seq)
    }

    async fn decide(&self, hub: &dyn Hub, task: &Task, order: &Order, seq: u64) -> Result<()> {
        let note = hub
            .read_at(&Place::new(hub::NOTES, seq))
            .await?
            .context("note unavailable")?;
        let decision = order.told(task, &note);
        if published(hub, &decision, None).await?.is_none() {
            hub.publish(decision).await?;
        }
        Ok(())
    }
}
