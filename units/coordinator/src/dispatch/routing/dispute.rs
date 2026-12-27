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
use crate::{allowance::Offered, proof::ARCHITECT, redact::quoted, review::Visit};
use hgl_ai_kit::{Place, hub};

/// The findings of one reviewer, or an architect's objection, at one head. It
/// is kept once it is answered: each head and stage has one such round.
#[derive(Serialize, Deserialize)]
pub(super) struct Dispute {
    pr: u64,
    head: String,
    /// The reviewer's role, which names its stage, or [`ARCHITECT`].
    role: String,
    /// The EVT place of the author's Ready.
    pub(super) ready: u64,
    /// The EVT places of the receipts with the findings, or of the objection.
    findings: BTreeSet<u64>,
}

impl Dispute {
    fn open(&self, now: &Visit, task: &Task, facts: &Checked<'_>) -> bool {
        let last = self.findings.last().copied().unwrap_or_default();
        self.pr == now.pr
            && self.head == now.head
            && now.holds(self.ready)
            && !facts.answered_after(&task.worker(&self.role).seat(), last)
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
    /// Whether the author has had this reviewer's round at the head.
    pub(super) fn disputed(&self, pr: u64, head: &str, role: &str) -> bool {
        let mut all = self.disputes.iter();
        all.any(|d| d.pr == pr && d.head == head && d.role == role)
    }

    /// Whether the receipt at this EVT place was disputed. It sends nothing
    /// back again: the answer to the dispute does.
    pub(super) fn in_dispute(&self, seq: u64) -> bool {
        self.disputes.iter().any(|d| d.findings.contains(&seq))
    }

    /// The EVT place of the Ready that disputes the objection at this one.
    pub(super) fn contested(&self, seq: u64) -> Option<u64> {
        let mut all = self.disputes.iter();
        all.find(|d| d.role == ARCHITECT && d.findings.contains(&seq))
            .map(|d| d.ready)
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
    /// beside the findings, or a reviewer has answered a dispute here before. It is empty if the objection
    /// that was sent back is over: the send-back ends, and nobody is asked for it.
    pub(super) fn disputes(
        &self,
        c: &Candidate,
        facts: Option<&Checked<'_>>,
        entry: (Option<(u64, &str)>, Option<&str>),
    ) -> Option<Vec<Dispute>> {
        let facts = facts.filter(|f| !f.conflict)?;
        if !self.faults(entry).is_empty() {
            return None;
        }
        let mut found: BTreeMap<&str, BTreeSet<u64>> = BTreeMap::new();
        for s in &facts.objections {
            if !self.routing.in_dispute(s.place()) {
                found.entry(s.role()?).or_default().insert(s.place());
            }
        }
        // Only the objection that the author has can be disputed. One that came
        // later goes to the author first, once this send-back has ended.
        let live = facts
            .withheld
            .filter(|_| c.assessment.bar == Some(Bar::Architect))
            .map(Withheld::place);
        let sent = self.routing.sendback.as_ref();
        if sent.is_some_and(|order| order.intent.edits.is_some()) {
            return None;
        }
        let untold = sent.is_some_and(|order| order.intent.untold);
        let sent = sent.and_then(|order| order.intent.objection);
        if let Some(at) = sent.filter(|_| sent == live && !untold) {
            found.entry(ARCHITECT).or_default().insert(at);
        }
        // Without findings the objection was signed away or has a newer one.
        // One that stands and was not told keeps its send-back.
        let over = sent.filter(|_| sent != live);
        let last = found.values().flatten().copied().max().or(over)?;
        // One that was sent before the findings came disputes none of them.
        let claims = self.routing.repeated.iter().map(|(ready, _)| *ready);
        let ready = claims.filter(|ready| *ready > last).min()?;
        if found
            .keys()
            .any(|role| self.routing.disputed(c.pr, &c.head, role))
        {
            return None;
        }
        let each = found.into_iter().map(|(role, findings)| Dispute {
            pr: c.pr,
            head: c.head.clone(),
            role: role.to_owned(),
            ready,
            findings,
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
    let stamp = facts.stamp_dispute(&seat, c, &row.task, &d.findings);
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
        if facts.found_by(&seat, b, &d.findings) {
            Ok(())
        } else {
            Err(
                "only the binding that gave the findings can answer, and it cannot be used now"
                    .into(),
            )
        }
    });
    let places: Vec<_> = d.findings.iter().map(u64::to_string).collect();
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
        o.place()
    )
}

/// The objection, for the note of the request that names it.
pub(super) async fn objected(hub: &dyn Hub, o: &Withheld, tuning: &Tuning) -> Result<String> {
    let whole = hub.read_at(&Place::new(hub::EVENTS, o.place())).await?;
    let whole = whole.filter(|m| m.env.kind == "evt.roles.blocked");
    let text = whole.as_ref().and_then(|m| m.body["text"].as_str());
    let head = format!("\nThe objection of {}, at EVT {}:\n\n", o.seat(), o.place());
    let room = tuning.sendback_evidence_bytes + encoded(&head) + encoded(CUT);
    let item = Item {
        seq: o.place(),
        head,
        parts: vec![quoted(text.unwrap_or(o.text()).trim_start(), usize::MAX)],
    };
    Ok(fit(String::new(), &[item], room))
}

/// The author's text of the Ready at this EVT place, for the note of a round
/// after the reviewer's first.
pub(super) async fn words(hub: &dyn Hub, at: u64, head: &str, tuning: &Tuning) -> Result<String> {
    let m = hub.read_at(&Place::new(hub::EVENTS, at)).await?;
    let m = m.filter(|m| {
        let about = m.env.about.as_ref();
        m.env.kind == "evt.roles.ready" && about.and_then(|a| a.head.as_deref()) == Some(head)
    });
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
