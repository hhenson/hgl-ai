//! A turn can be outstanding, answered with evidence that needs renewal,
//! or answered with a verdict the gate accepts. Body text cannot identify a turn.
use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
pub(crate) struct Requests {
    pending: bool,
    objection: bool,
    pub handoff: u64,
    pub answered: u64,
    pub clean: Vec<(u64, Seat)>,
}

impl Requests {
    pub(crate) fn blocked(&self) -> bool {
        self.pending || self.objection
    }

    pub(crate) async fn current(
        &self,
        forge: &impl crate::forge::Forge,
        bus: &Bus,
        reviewers: &StageReviewers<'_>,
        pr: u64,
        head: &str,
        main: &str,
    ) -> Result<bool> {
        let verified = Box::pin(VerifiedReviews::read(
            bus,
            reviewers.settings,
            reviewers.repo,
            pr,
            (head, main),
            self.clean.iter().map(|(seq, seat)| (*seq, seat.as_str())),
        ))
        .await?;
        if let Some(proof) = verified {
            for receipt in proof.originals() {
                if let Some(base) = &receipt.review_base
                    && !crate::gate::stack::on_main(forge, reviewers.repo, main, base).await?
                {
                    continue;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
struct Turn {
    sequence: u64,
    at_head: usize,
    active: bool,
    answered: bool,
}

impl StageReviewers<'_> {
    pub(crate) async fn requests(
        &self,
        bus: &Bus,
        pr: u64,
        head: &str,
        authors: &BTreeSet<String>,
    ) -> Result<Requests> {
        let s = self.settings;
        let generation = bus.notes_tail().await?.0;
        let mut keys = s.review_publishers.keys(&s.controller, &s.coord_seat);
        let mut turns = BTreeMap::new();
        let mut state = Requests::default();
        let mut from = 1;
        while let (notes, Some(last)) = bus.read_note_history_page_with_ids(from, 1000).await? {
            for (item, _) in notes {
                let n = &item.note;
                if n.repo.as_deref() != Some(self.repo) || n.issue != pr {
                    continue;
                }
                if n.kind == Kind::Review
                    && (n.sender == s.controller || n.sender == s.coord_seat)
                    && !authors.contains(n.recipient.as_str())
                    && authenticated(bus, &keys, &item).await?
                {
                    let turn = turns
                        .entry(n.recipient.clone())
                        .or_insert_with(Turn::default);
                    turn.sequence = item.seq;
                    turn.at_head += usize::from(n.head.as_deref() == Some(head));
                    turn.active = n.head.as_deref() == Some(head)
                        && n.review.is_some()
                        && self.assigned(&n.recipient);
                } else if n.kind == Kind::Note
                    && n.sender == s.controller
                    && n.recipient == s.controller
                    && n.head.as_deref() == Some(head)
                    && n.body.contains("Review handoff:")
                    && authenticated(bus, &keys, &item).await?
                {
                    state.handoff = item.seq;
                }
            }
            from = last + 1;
        }
        if let Some(pins) = reviewer_keys(s, self.repo) {
            for seat in turns.keys() {
                if let Some(pin) = pins.get(seat.as_str()) {
                    keys.insert(seat.clone(), vec![pin.clone()]);
                }
            }
        }
        let mut finding = 0;
        let mut next = turns
            .values()
            .filter(|turn| turn.active)
            .map(|turn| turn.sequence)
            .min();
        while let Some(from) = next {
            let (notes, last) = bus.read_page(&s.review_inboxes(), from, 512).await?;
            next = last.map(|seq| seq + 1);
            for item in notes {
                let n = &item.note;
                let Some(turn) = turns.get_mut(&n.sender).filter(|turn| turn.active) else {
                    continue;
                };
                if item.seq <= turn.sequence
                    || crate::state::forwarded_from(item.msg_id.as_deref()).is_some()
                {
                    continue;
                }
                let Some(r) = crate::state::bound_receipt(
                    s.owner_for(self.repo),
                    n,
                    n.recipient == s.controller,
                ) else {
                    continue;
                };
                if r.repo != self.repo
                    || r.pr != pr
                    || r.head != head
                    || r.reviewer != n.sender
                    || !authenticated(bus, &keys, &item).await?
                {
                    continue;
                }
                if let Some(c) = &n.receipt_checkout {
                    if c.request != turn.sequence || c.stream.as_ref() != Some(&generation) {
                        continue;
                    }
                } else if turn.at_head != 1 {
                    continue;
                }
                turn.answered = true;
                state.answered = state.answered.max(item.seq);
                match r.verdict {
                    Verdict::Clean => state.clean.push((item.seq, r.reviewer)),
                    Verdict::Findings => finding = finding.max(item.seq),
                }
            }
        }
        if finding != 0 {
            state.clean.retain(|(seq, _)| *seq > finding);
            // A verified answer can resolve the objection even if main has
            // since advanced and the answer itself now needs renewal.
            state.objection = Box::pin(VerifiedReviews::verify(
                bus,
                s,
                self.repo,
                pr,
                head,
                state.clean.iter().map(|(seq, seat)| (*seq, seat.as_str())),
                Purpose::ResolveFinding,
            ))
            .await?
            .is_none();
        }
        state.pending = turns.values().any(|t| t.active && !t.answered)
            || bus.notes_tail().await?.0 != generation;
        Ok(state)
    }
}
