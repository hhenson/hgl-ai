//! Outstanding work depends on availability. Completed coverage depends on
//! authenticated originals, including direct reviews without a typed turn.
use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
pub(crate) struct Requests {
    pending: bool,
    objection: bool,
    handoff: Option<u64>,
    /// Last authenticated answer, even if a changed live binding prevents credit.
    pub answered: u64,
    pub clean: Option<VerifiedReviews>,
}

impl Requests {
    pub(crate) fn blocked(&self) -> bool {
        self.pending || self.objection
    }

    /// Ready can assign the requested review while the train waits for it.
    pub(crate) fn train_waiting(&self) -> bool {
        self.blocked() || self.handoff.is_some()
    }

    /// For scheduling only. A delta can wait for its exact predecessor.
    /// Landing still requires the omitted history on actual main.
    pub(crate) async fn covered(
        &self,
        forge: &impl crate::forge::Forge,
        repo: &str,
        main: &str,
        pending_base: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        if let Some(proof) = &self.clean {
            for receipt in proof.originals() {
                match &receipt.review_base {
                    None if receipt.main == main => return Ok(true),
                    Some(base)
                        if pending_base(base)
                            || crate::gate::stack::on_main(forge, repo, main, base).await? =>
                    {
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
struct Turn {
    request: Option<StreamNote>,
    at_head: usize,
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
        let keys = s.review_publishers.keys(&s.controller, &s.coord_seat);
        let pins = reviewer_keys(s, self.repo);
        let mut turns = BTreeMap::<Seat, Turn>::new();
        let mut state = Requests::default();
        let mut finding = 0;
        let mut candidates = Vec::new();
        let mut from = 1;
        while let (notes, Some(last)) = bus.read_note_history_page_with_ids(from, 1000).await? {
            for (item, _) in notes {
                let n = &item.note;
                if n.kind == Kind::Receipt {
                    if !s.is_review_inbox(&n.recipient)
                        || n.head.as_deref() != Some(head)
                        || authors.contains(n.sender.as_str())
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
                    if r.repo != self.repo || r.pr != pr || !Seats::review_stamp_matches(n, &r) {
                        continue;
                    }
                    // Only authenticated replies can close the outstanding turn.
                    // A pin never substitutes for a stamped checkout's assignment.
                    let pin = pins.and_then(|p| p.get(n.sender.as_str()));
                    let direct = item.signed_sender() || pin.is_some();
                    let turn = turns.get_mut(&n.sender).filter(|turn| {
                        turn.request.as_ref().is_some_and(|request| {
                            item.seq > request.seq
                                && checkout_matches(request, &r, n.receipt_checkout.as_deref())
                                && n.receipt_checkout.as_ref().map_or(turn.at_head == 1, |c| {
                                    c.stream.as_ref() == Some(&generation)
                                })
                        })
                    });
                    if turn.is_none()
                        && !(direct && n.receipt_checkout.is_none() && n.receipt_identity.is_some())
                    {
                        continue;
                    }
                    let signed = if let Some(pin) = pin {
                        item.signed_sender()
                            || bus
                                .signed_note(item.seq, std::slice::from_ref(pin))
                                .await?
                                .as_ref()
                                == Some(n)
                    } else {
                        authenticated(bus, &keys, &item).await?
                    };
                    if !signed {
                        continue;
                    }
                    if let Some(turn) = turn {
                        turn.answered = true;
                        // Only the answer to a subsequent assignment completes
                        // a handoff. Direct originals can still cover the head.
                        if let (Some(seq), Some(request)) = (state.handoff, &turn.request)
                            && request.seq > seq
                        {
                            state.handoff = None;
                        }
                    }
                    state.answered = state.answered.max(item.seq);
                    match r.verdict {
                        Verdict::Clean => candidates.push((item.seq, r.reviewer)),
                        Verdict::Findings => finding = finding.max(item.seq),
                    }
                    continue;
                }
                if n.repo.as_deref() != Some(self.repo) || n.issue != pr {
                    continue;
                }
                if n.kind == Kind::Review
                    && (n.sender == s.controller || n.sender == s.coord_seat)
                    && !authors.contains(n.recipient.as_str())
                    && authenticated(bus, &keys, &item).await?
                {
                    let turn = turns.entry(n.recipient.clone()).or_default();
                    turn.at_head += usize::from(n.head.as_deref() == Some(head));
                    turn.request =
                        (n.head.as_deref() == Some(head) && n.review.is_some()).then_some(item);
                    turn.answered = false;
                } else if n.kind == Kind::Note
                    && n.sender == s.controller
                    && n.recipient == s.controller
                    && n.head.as_deref() == Some(head)
                    && n.body.contains("Review handoff:")
                    && authenticated(bus, &keys, &item).await?
                {
                    state.handoff = Some(item.seq);
                }
            }
            from = last + 1;
        }
        // Recheck original assignment, checkout and role before using history.
        // A later clean may resolve an objection even after main has moved.
        let history = Box::pin(VerifiedReviews::verify(
            bus,
            s,
            self.repo,
            pr,
            head,
            candidates
                .iter()
                .filter(|(seq, _)| *seq > finding)
                .map(|(seq, seat)| (*seq, seat.as_str())),
            Purpose::History,
        ))
        .await?;
        state.objection = finding != 0 && !history.completed;
        state.clean = history.current;
        state.pending = turns
            .iter()
            .any(|(seat, t)| t.request.is_some() && !t.answered && self.assigned(seat))
            || bus.notes_tail().await?.0 != generation;
        Ok(state)
    }
}
