//! The dispute round (#3082, #3107). The first Ready at a head after a
//! send-back for findings there disputes them: the author changed nothing. The
//! reviewer that found them answers once, at that head. A clean answer moves
//! the change on. Findings go back once more, and then only a new head enters
//! review again.
//!
//! An architect's objection goes the same way (#6103), but for the ask: the
//! architect gets a new sign-off request at that head, which names the objection.
//!
//! What is disputed is saved in the row before anything is asked, so that a
//! restart neither loses the round nor gives a second one.
use super::sendback::{CUT, Item, encoded, fit};
use super::*;
use crate::{
    allowance::Offered,
    evt::{event_at, in_order},
    proof::{ARCHITECT, Named},
    redact::quoted,
    review::Visit,
};

/// The findings of one reviewer, or an architect's objection, at one head. It
/// is kept once it is answered: each head and stage has one such round.
#[derive(Serialize, Deserialize)]
pub(super) struct Dispute {
    pr: u64,
    head: String,
    /// The reviewer's role, which names its stage, or [`ARCHITECT`].
    role: String,
    /// The EVT place of the author's Ready.
    ready: u64,
    /// The EVT that `ready` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ready_origin: Option<Origin>,
    /// The EVT places of the receipts with the findings, or of the objection.
    findings: BTreeSet<u64>,
    /// The same with the EVT of each, oldest first. Two EVTs can each give one
    /// place. An earlier version saved the places alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    finding_places: Vec<Named>,
    /// The open review carried through an architect-only dispute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kept_review: Option<String>,
}

impl Dispute {
    fn open(&self, now: &Visit, task: &Task, facts: &Checked<'_>) -> bool {
        let last = self.finding_places.last();
        let last = last.map(|named| named.at).unwrap_or_default();
        self.pr == now.pr
            && self.head == now.head
            && now.holds(self.ready())
            && !facts.answered_after(&task.worker(&self.role).seat(), last)
    }

    /// The EVT place of the author's Ready.
    pub(super) fn ready(&self) -> At {
        At {
            seq: self.ready,
            origin: self.ready_origin,
        }
    }

    fn has(&self, item: &Named) -> bool {
        self.finding_places.iter().any(|named| named.is(item))
    }

    /// Find the EVT of its places if an earlier version saved it without them.
    pub(super) async fn date(
        &mut self,
        hub: &dyn Hub,
        history: &History,
        proofs: &Proofs,
    ) -> Result<()> {
        if self.ready_origin.is_none() {
            self.ready_origin = history.ready_origin(hub, &self.head, self.ready).await?;
        }
        if self.finding_places.is_empty() {
            let place = |&seq| proofs.said(self.pr, &self.head, &self.role, seq);
            self.finding_places = self.findings.iter().map(place).collect();
        }
        Ok(())
    }

    /// The account and model that its reviewer is bound to.
    pub(super) fn offer(&self, task: &Task, snapshot: &Snapshot) -> Option<Offered> {
        let history = snapshot.workers.get(&task.worker(&self.role))?;
        let binding = history.current.clone()?;
        Some(Offered {
            account: binding.account?,
            model: binding.model?,
        })
    }
}

impl Routing {
    pub(super) fn kept_review(&self, order: &Order) -> bool {
        self.disputes
            .iter()
            .any(|d| d.kept_review.as_deref() == Some(order.id.as_str()))
    }

    /// Whether the author has had this reviewer's round at the head.
    pub(super) fn disputed(&self, pr: u64, head: &str, role: &str) -> bool {
        let mut all = self.disputes.iter();
        all.any(|d| d.pr == pr && d.head == head && d.role == role)
    }

    /// Whether the receipt at this EVT place was disputed. It sends nothing
    /// back again: the answer to the dispute does.
    pub(super) fn in_dispute(&self, item: &Named) -> bool {
        self.disputes.iter().any(|d| d.has(item))
    }

    /// The EVT place of the Ready that disputes the objection at this one.
    pub(super) fn contested(&self, item: &Named) -> Option<At> {
        let mut all = self.disputes.iter();
        all.find(|d| d.role == ARCHITECT && d.has(item))
            .map(Dispute::ready)
    }

    /// The dispute of this visit that its reviewer has yet to answer. An
    /// architect answers by the sign-off, and is asked for that.
    pub(super) fn dispute<'a>(
        &'a self,
        now: Option<&Visit>,
        task: &Task,
        facts: &Checked<'_>,
    ) -> Option<&'a Dispute> {
        let now = now.filter(|_| !facts.conflict)?;
        let mut reviews = self.disputes.iter().filter(|d| d.role != ARCHITECT);
        reviews.find(|d| d.open(now, task, facts))
    }
}

impl Row {
    /// Whether a Ready that came after this order can still dispute it. A
    /// failed gate or a conflict alone leaves nothing to dispute.
    pub(super) fn disputable(&self, order: &str) -> bool {
        self.routing.sendback.as_ref().is_some_and(|o| {
            o.id == order && self.visits(o) && o.intent.rule.as_deref() == Some(sendback::FINDINGS)
        })
    }

    /// What the Readies kept after the send-back dispute, or nothing if only a
    /// new head goes on: a fault of the head or an edit of the designer stands
    /// beside the findings, or a reviewer has answered a dispute here before. It is
    /// empty if the send-back ends and nobody is asked for it: its objection is over,
    /// or a finding of another EVT is not in it. That goes to the author first.
    pub(super) fn disputes(
        &self,
        c: &Candidate,
        facts: Option<&Checked<'_>>,
        entry: (Option<(At, &str)>, Option<&str>),
    ) -> Option<Vec<Dispute>> {
        let facts = facts.filter(|f| !f.conflict)?;
        if !self.found(entry).is_empty() {
            return None;
        }
        let sent = self.routing.sendback.as_ref();
        // A finding of another EVT than the send-back's goes to the author first,
        // unless the note has it. So does one whose EVT is not known.
        let made = sent.and_then(|order| order.trigger_origin);
        let told = sent.and_then(|order| order.intent.told_findings.as_ref());
        let untold_yet = |item: &Named| {
            let evts = item.at.origin.zip(made);
            !evts.is_some_and(|(origin, made)| origin.same_evt(&made))
                && !told.is_some_and(|told| told.iter().any(|t| t.is(item)))
        };
        let mut found: BTreeMap<&str, Vec<Named>> = BTreeMap::new();
        let mut news = false;
        for s in &facts.objections {
            let item = s.named();
            if self.routing.in_dispute(&item) {
                continue;
            }
            if untold_yet(&item) {
                news = true;
            } else {
                found.entry(s.role()?).or_default().push(item);
            }
        }
        // Only the objection that the author has can be disputed. One that came
        // later goes to the author first, once this send-back has ended.
        let live = facts
            .withheld
            .filter(|_| c.assessment.bar == Some(Bar::Architect))
            .map(Withheld::named);
        if sent.is_some_and(|order| order.intent.edits.is_some()) {
            return None;
        }
        let untold = sent.is_some_and(|order| order.intent.untold);
        let sent = sent.and_then(|order| order.intent.objected.as_ref());
        let stands = sent.zip(live).is_some_and(|(sent, live)| sent.is(&live));
        if let Some(item) = sent.filter(|_| stands && !untold) {
            found.entry(ARCHITECT).or_default().push(item.clone());
        }
        // Without findings the objection was signed away or has a newer one.
        // One that stands and was not told keeps its send-back.
        let over = sent.filter(|_| !stands || news).map(|item| item.at);
        let known = found.values().flatten().map(|item| item.at);
        let last = known.reduce(At::or_newer).or(over);
        // One that was sent before the findings came disputes none of them. Nor
        // does one of an EVT that has gone, however high its place is.
        let claims = self.routing.repeated_at().into_iter();
        let mut claims = claims.filter(|ready| match &last {
            Some(last) => ready.newer(last),
            // All that was sent back is answered. The news is all there is.
            None => news,
        });
        let first = claims.next()?;
        let ready = claims.fold(first, |a, b| if a.newer(&b) { b } else { a });
        if news {
            return Some(Vec::new());
        }
        if found
            .keys()
            .any(|role| self.routing.disputed(c.pr, &c.head, role))
        {
            return None;
        }
        let kept_review = self
            .routing
            .review
            .as_ref()
            .filter(|order| {
                found.len() == 1
                    && found.contains_key(ARCHITECT)
                    && facts.open_finding.is_none()
                    && order.sent
                    && self.reviews_now(order)
            })
            .map(|order| order.id.clone());
        let each = found.into_iter().map(|(role, findings)| Dispute {
            pr: c.pr,
            head: c.head.clone(),
            role: role.to_owned(),
            ready: ready.seq,
            ready_origin: ready.origin,
            findings: findings.iter().map(|item| item.at.seq).collect(),
            finding_places: in_order(findings, |item| item.at),
            kept_review: kept_review.clone(),
        });
        Some(each.collect())
    }
}

/// The request for the answer: a delta at the same head, to the reviewer in the
/// binding that gave the findings. No other one has read the change, so while
/// that one cannot be used the dispute waits. The controller is told, unless a
/// place or an allowance is all that is short.
pub(super) fn ask(
    row: &Row,
    c: &Candidate,
    d: &Dispute,
    facts: &Checked<'_>,
    pool: &Pool<'_>,
    tuning: &Tuning,
) -> Intent {
    let w = row.task.worker(&d.role);
    let seat = w.seat();
    let items = &d.finding_places;
    let stamp = facts.stamp_dispute(&seat, c, &row.task, items);
    // A request that is out stands, whatever becomes of its account, unless
    // its turn ran out with no answer.
    let out = row.routing.review.as_ref().filter(|o| {
        o.sent
            && o.intent.recipient.as_ref() == Some(&seat)
            && o.intent.stamp.as_ref() == Some(&stamp)
            && row.reviews_now(o)
            && !row.routing.unread(Some(*o))
    });
    if let Some(order) = out {
        return order.intent.planned();
    }
    let picked = pool.pick_reviewer(&w, c.class.complexity, |b| {
        if facts.found_by(&seat, b, items) {
            Ok(())
        } else {
            Err(
                "only the binding that gave the findings can answer, and it cannot be used now"
                    .into(),
            )
        }
    });
    let places: Vec<_> = items.iter().map(|item| item.at.seq.to_string()).collect();
    let what = format!(
        "the Ready at EVT {} disputes the findings at EVT {}",
        d.ready,
        places.join(", ")
    );
    match picked {
        Ok(b) => {
            let reason = format!("{what}: the same reviewer answers them, once for this head");
            let mut ask = Intent::new(c, "review", Some(seat.clone()), reason);
            ask.answered = facts.latest(&seat, &c.head, &b);
            ask.stamp = Some(stamp);
            ask.reviewer = Some((w, b));
            // Only the binding that gave the findings can answer, whatever it is.
            ask.needs_effort = Some(false);
            ask
        }
        Err(why) => {
            let why =
                why.told(|why| format!("{what}, and {} cannot be asked: {why}", seat.written()));
            let mut stop = Intent::refused(c, pool.rules, why, tuning.escalation_bytes);
            stop.missing = Some(Missing {
                rule: "dispute".into(),
                path: String::new(),
                stage: d.role.clone(),
            });
            stop
        }
    }
}

/// Why the architect is asked again at a head that it objected to.
pub(super) fn sign_again(o: &Withheld, ready: u64) -> String {
    format!(
        "architect bar applies; {} objected to this head at EVT {}, and the Ready at EVT {ready} \
         disputes that: sign off only if the objection is settled, else object again",
        o.seat(),
        o.at().seq
    )
}

/// The objection, for the note of the request that names it.
pub(super) async fn objected(hub: &dyn Hub, o: &Withheld, tuning: &Tuning) -> Result<String> {
    let place = o.at();
    let whole = event_at(hub, place).await?;
    let whole = whole.filter(|m| m.env.kind == "evt.roles.blocked");
    let text = whole.as_ref().and_then(|m| m.body["text"].as_str());
    let head = format!("\nThe objection of {}, at EVT {}:\n\n", o.seat(), place.seq);
    let room = tuning.sendback_evidence_bytes + encoded(&head) + encoded(CUT);
    let item = Item {
        seq: place.seq,
        head,
        parts: vec![quoted(text.unwrap_or(o.text()).trim_start(), usize::MAX)],
    };
    Ok(fit(String::new(), &[item], room))
}

/// The Ready at this EVT place for this head, if EVT still has it.
pub(super) async fn ready(hub: &dyn Hub, at: At, head: &str) -> Result<Option<Message>> {
    let m = event_at(hub, at).await?;
    Ok(m.filter(|m| {
        let about = m.env.about.as_ref();
        m.env.kind == "evt.roles.ready" && about.and_then(|a| a.head.as_deref()) == Some(head)
    }))
}

/// The author's text of that Ready.
pub(super) async fn words(hub: &dyn Hub, at: At, head: &str, tuning: &Tuning) -> Result<String> {
    let m = ready(hub, at, head).await?;
    let at = at.seq;
    let Some(text) = m.as_ref().and_then(|m| m.body["text"].as_str()) else {
        return Ok(format!(
            "\nThe author's text is not here: EVT no longer has the Ready at EVT {at}.\n"
        ));
    };
    let head = format!("\nThe author's words, from the Ready at EVT {at}:\n\n");
    let room = tuning.sendback_evidence_bytes + encoded(&head) + encoded(CUT);
    let item = Item {
        seq: at,
        head,
        parts: vec![quoted(text, usize::MAX)],
    };
    Ok(fit(String::new(), &[item], room))
}
