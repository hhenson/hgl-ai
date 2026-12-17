//! Outstanding work depends on availability. Completed coverage depends on
//! authenticated originals, including direct reviews without a typed turn.
use super::*;

#[derive(Default)]
pub(crate) struct Requests {
    pending: bool,
    pub objection: bool,
    awaiting_handoff: bool,
    /// Last authenticated answer, even if a changed live binding prevents credit.
    pub answered: u64,
    pub excluded: Vec<Family>,
    pub clean: Option<VerifiedReviews>,
}

impl Requests {
    pub(crate) fn blocked(&self) -> bool {
        self.pending || self.objection
    }

    /// Ready can assign the requested review while the train waits for it.
    pub(crate) fn train_waiting(&self) -> bool {
        self.blocked() || self.awaiting_handoff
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

impl Verification {
    /// A signed answer can complete a turn without ever covering a landing
    /// revision. Look for any eligible clean after the last finding, so an
    /// unrelated later reply cannot erase a resolution either.
    async fn resolves(
        &self,
        finding: u64,
        forge: &impl crate::forge::Forge,
        repo: &str,
        main: &mut Option<String>,
        ineligible: &BTreeSet<u64>,
    ) -> Result<bool> {
        let revisions: BTreeSet<_> = self
            .completed
            .range((
                std::ops::Bound::Excluded(finding),
                std::ops::Bound::Unbounded,
            ))
            .filter(|(seq, _)| !ineligible.contains(*seq))
            .map(|(_, answer)| answer.review_base.as_deref().unwrap_or(&answer.main))
            .collect();
        if revisions.is_empty() {
            return Ok(false);
        }
        let tip = match main {
            Some(tip) => tip,
            None => main.insert(forge.main_head(repo).await?),
        };
        if revisions.contains(tip.as_str()) {
            return Ok(true);
        }
        for revision in revisions {
            if crate::gate::stack::on_main(forge, repo, tip, revision).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
struct Turn {
    request: Option<StreamNote>,
    at_head: usize,
}

// Older coordinator passes wrote the controller into the sender field.
// Recognize only the old train notice as a coordinator scheduling event.
// This never authenticates a controller assignment or confirmation.
async fn legacy_coord_handoff(
    bus: &Bus,
    s: &Settings,
    keys: &BTreeMap<Seat, Vec<String>>,
    item: &StreamNote,
) -> Result<bool> {
    let n = &item.note;
    let (Some(repo), Some(head), Some(coord)) = (&n.repo, &n.head, s.review_coordinator()) else {
        return Ok(false);
    };
    let Some(key) = keys.get(coord) else {
        return Ok(false);
    };
    if n.sender != s.controller
        || n.base.is_some()
        || bus.permits_note_sender(repo, coord).is_some()
        || item.msg_id.as_ref() != Some(&n.msg_id())
        || !n.body.strip_prefix('[').and_then(|b| b.split_once("] ")).is_some_and(|(tag, body)| {
            tag.parse::<hgl_ai_proto::Runtime>().is_ok() && body.starts_with(&format!(
                "Review handoff: {repo}#{} at {head}\n\nSelect an eligible first reviewer for a full review at the new head.",
                n.issue
            ))
        })
    {
        return Ok(false);
    }
    Ok(bus.signed_note(item.seq, key).await?.as_ref() == Some(n))
}

impl StageReviewers<'_> {
    pub(crate) async fn requests(
        &self,
        bus: &Bus,
        pr: u64,
        head: &str,
        authors: &BTreeSet<String>,
        forge: &impl crate::forge::Forge,
        main: &mut Option<String>,
    ) -> Result<Requests> {
        Box::pin(self.requests_after(bus, (pr, head), authors, forge, main, 0)).await
    }

    /// The train also supplies the last gate objection, including findings
    /// that could not be attributed to a particular assigned turn.
    pub(crate) async fn requests_after(
        &self,
        bus: &Bus,
        (pr, head): (u64, &str),
        authors: &BTreeSet<String>,
        forge: &impl crate::forge::Forge,
        main: &mut Option<String>,
        mut finding: u64,
    ) -> Result<Requests> {
        let s = self.settings;
        let generation = bus.notes_tail().await?.0;
        let keys = s.review_publishers.keys(&s.controller, &s.coord_seat);
        let pins = reviewer_keys(s, self.repo);
        let mut turns = BTreeMap::<Seat, Turn>::new();
        let mut answered_requests = BTreeSet::new();
        let mut handoff: Option<(u64, Option<String>)> = None;
        let mut legacy_answers = BTreeMap::new();
        let mut state = Requests::default();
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
                    let request = turns.get(&n.sender).and_then(|turn| {
                        turn.request.as_ref().filter(|request| {
                            item.seq > request.seq
                                && checkout_matches(request, &r, n.receipt_checkout.as_deref())
                                && n.receipt_checkout.as_ref().map_or(turn.at_head == 1, |c| {
                                    c.stream.as_ref() == Some(&generation)
                                })
                        })
                    });
                    if request.is_none()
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
                    if let Some(request) = request {
                        // Checkout stamps identify the exact turn. A legacy
                        // reply must establish the revision of the handoff
                        // and pass the original evidence checks below.
                        let prior = handoff.as_ref().filter(|(seq, _)| request.seq > *seq);
                        if n.receipt_checkout.is_none() && r.verdict == Verdict::Clean {
                            // Ready can assign a full review without a train notice.
                            // Its unstamped answer must also be on actual main.
                            let base = prior.and_then(|(_, base)| base.clone());
                            legacy_answers.insert(item.seq, (request.seq, base, r.main));
                        } else if n.receipt_checkout.is_some()
                            || prior.is_none_or(|(_, base)| base.as_ref() == Some(&r.main))
                        {
                            answered_requests.insert(request.seq);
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
                } else if n.kind == Kind::Note
                    && (n.sender == s.controller || n.sender == s.coord_seat)
                    && n.recipient == s.controller
                    && n.head.as_deref() == Some(head)
                    && n.body.contains("Review handoff:")
                    && (authenticated(bus, &keys, &item).await?
                        || legacy_coord_handoff(bus, s, &keys, &item).await?)
                {
                    handoff = Some((item.seq, n.base.clone()));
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
                .filter(|(seq, _)| *seq > finding || legacy_answers.contains_key(seq))
                .map(|(seq, seat)| (*seq, seat.as_str())),
            Purpose::History { finding },
        ))
        .await?;
        let mut advances = Vec::new();
        for (reply, (request, base, reviewed)) in legacy_answers {
            let Some(answer) = history.completed.get(&reply) else {
                continue;
            };
            if base.as_ref() == Some(&reviewed) {
                answered_requests.insert(request);
            } else if base.is_some() || answer.assignment == Some(request) {
                // A retained handoff can predate the signed base. In that
                // case the verified original itself must bind this turn.
                advances.push((request, base, reviewed));
            }
        }
        let exclusions = if s.gate_rules(self.repo).owner_bar {
            let tip = match main {
                Some(tip) => tip,
                None => main.insert(forge.main_head(self.repo).await?),
            };
            Box::pin(crate::gate::signoff::review_exclusions(
                forge,
                s,
                bus,
                self.repo,
                (pr, head),
                tip,
                history
                    .completed
                    .iter()
                    .rev()
                    .take_while(|(seq, _)| finding != 0 && **seq > finding)
                    .map(|(&seq, answer)| crate::gate::signoff::Answer {
                        seq,
                        family: answer.family,
                        owner_approval: answer.owner_approval,
                        main: &answer.main,
                        published_at: answer.published_at,
                    }),
            ))
            .await?
        } else {
            Default::default()
        };
        state.excluded = exclusions.current;
        let mut pending: BTreeSet<_> = turns
            .iter()
            .filter_map(|(seat, t)| {
                let seq = t.request.as_ref()?.seq;
                (!answered_requests.contains(&seq)
                    && self.assigned(seat)
                    && reviewer(self.hosts, seat)
                        .is_some_and(|(_, r)| !state.excluded.contains(&r.family)))
                .then_some(seq)
            })
            .collect();
        let mut waiting = handoff
            .map(|(seq, _)| seq)
            .filter(|seq| answered_requests.last().is_none_or(|r| r <= seq));
        // The full assignment checks out moving main. Only an authenticated
        // answer on actual main, descending from the signed base when
        // present, can close that turn. Landing coverage stays exact.
        for (request, base, reviewed) in advances.into_iter().rev() {
            let follows_handoff = waiting.is_some_and(|seq| request > seq);
            if !(pending.contains(&request) || follows_handoff)
                || base.as_ref().is_some_and(|b| check_head(b).is_err())
                || check_head(&reviewed).is_err()
            {
                continue;
            }
            let tip = match main {
                Some(tip) => tip,
                None => main.insert(forge.main_head(self.repo).await?),
            };
            if base.as_ref() == Some(tip)
                || !crate::gate::stack::on_main(forge, self.repo, tip, &reviewed).await?
            {
                continue;
            }
            if let Some(base) = base
                && !forge.is_ancestor(self.repo, &base, &reviewed).await?
            {
                continue;
            }
            pending.remove(&request);
            if follows_handoff {
                waiting = None;
            }
        }
        state.awaiting_handoff = waiting.is_some();
        state.objection = finding != 0
            && !Box::pin(history.resolves(finding, forge, self.repo, main, &exclusions.ineligible))
                .await?;
        state.clean = history.current.and_then(|mut proof| {
            proof
                .reviews
                .retain(|_, original| !state.excluded.contains(&original.receipt.family));
            (!proof.reviews.is_empty()).then_some(proof)
        });
        state.pending = !pending.is_empty() || bus.notes_tail().await?.0 != generation;
        Ok(state)
    }
}
