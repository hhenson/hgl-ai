use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_item(
    row: &Row,
    c: &Candidate,
    doc: &PolicyDoc,
    checked: &Checked<'_>,
    pool: &Pool<'_>,
    main: Option<&str>,
    tuning: Tuning,
    read: Option<&contract_read::Gate>,
    kept: Option<&Order>,
    // Set to whether the review asked for is the last of its path.
    last: &mut bool,
    waiting: &mut BTreeMap<String, BTreeSet<crate::allowance::Offered>>,
) -> Result<Option<Intent>, Why> {
    if checked.conflict {
        return Err("conflicting evidence for review request".into());
    }
    if !c.assessment.review_receipt {
        return Ok(None);
    }
    let held = contract_read::held(read, checked);
    let judged = |t: &Tuning| judge_held(Ok(doc), &checked.change, &checked.receipts, t, &held);
    let judgement = judged(&tuning);
    let Outcome::Stage {
        rule, path, stage, ..
    } = &judgement.outcome
    else {
        let whole = match &judgement.outcome {
            Outcome::Holds { .. } => return Ok(None),
            // It quotes nothing that a bound cuts, so do not search again.
            Outcome::SearchLimit { .. } => judgement.to_string(),
            _ => judged(&tuning.uncut()).to_string(),
        };
        return Err(Why {
            text: judgement.to_string(),
            whole,
        });
    };
    // The designer reads such a change before the last review is asked for.
    let unread = read.filter(|r| !r.open());
    let turn = row
        .routing
        .read
        .as_ref()
        .and_then(|read| read.turn())
        .map(|(id, _)| id);
    if let Some(read) = unread
        && misses_last(doc, &judgement.outcome)
    {
        return Ok(read.reason(c, pool.rules, &tuning, turn));
    }
    let mut waits = false;
    let mut stage_waits = BTreeMap::new();
    let mut allowance_wait = false;
    let mut plan = |kept: Option<&Order>| {
        alternatives_for(
            doc,
            &checked.change,
            &checked.receipts,
            &judgement,
            &held,
            |path, index, refuses| {
                let row_stage = &path.stage[index];
                if unread.is_some() && index + 1 == path.stage.len() {
                    waits |= kept.is_none();
                    return Err("waits for the designer's read".into());
                }
                let stage = &row_stage.id;
                // MainNeed::Any is independent of a baseline. For the other two
                // relations the lander has refused what the checkouts showed.
                if main.is_none()
                    && !checked.receipts.is_empty()
                    && row_stage.main != crate::review_policy::MainNeed::Any
                {
                    return Err("current main unknown".into());
                }
                let w = row.task.worker(&row_stage.role(index));
                let seat = w.seat();
                let key = seat.key()?;
                let is_last = index + 1 == path.stage.len();
                let needs_effort = doc.rows().is_ok_and(|p| p.needs_effort(row_stage));
                if let Some(order) = kept {
                    if let Some((worker, binding)) = &order.intent.reviewer
                        && *worker == w
                        && !(is_last
                            && read
                                .and_then(|r| r.through())
                                .is_some_and(|through| row.asked_by(through)))
                        && row
                            .review_offer(
                                &key,
                                &w,
                                binding,
                                pool.rules,
                                pool.snapshot,
                                Basis::Bound,
                                refuses,
                            )
                            .is_ok()
                    {
                        *last = is_last;
                        let mut ask = order.intent.planned();
                        ask.needs_effort = Some(needs_effort);
                        return Ok(Some(ask));
                    }
                    return Err("the outstanding review does not fit this stage".into());
                }
                let b = pool.pick_reviewer_waiting(
                    &w,
                    c.class.complexity,
                    &mut stage_waits,
                    &mut allowance_wait,
                    |b| {
                        let (rules, snapshot) = (pool.rules, pool.snapshot);
                        row.review_offer(&key, &w, b, rules, snapshot, Basis::Offer, refuses)
                    },
                )?;
                let mut reason = format!("rule {rule} path {} stage {stage}", path.id);
                let family = b.model.as_deref().map(|m| pool.rules.family(m));
                if let Some(Ok(family)) = family
                    && c.writers.contains(family)
                {
                    reason += &format!("; {family} also wrote the change, which this stage allows");
                }
                let mut ask = Intent::new(c, "review", Some(seat.clone()), reason);
                ask.answered = checked.latest(&seat, &c.head, &b);
                // An answer to a last review from before the designer's read can
                // come after the new request. It asks for no third one.
                *last = is_last;
                if *last && let Some(through) = read.and_then(|r| r.through()) {
                    ask.answered = ask.answered.filter(|request| *request > through);
                }
                ask.reviewer = Some((w, b));
                ask.needs_effort = Some(needs_effort);
                ask.stamp = Some(checked.stamp(&seat, c, &row.task));
                Ok(Some(ask))
            },
        )
    };
    // Check all paths for the outstanding review before picking a replacement.
    if let Some(order) = kept
        && let Ok(want) = plan(Some(order))
    {
        return Ok(want);
    }
    plan(None).or_else(|why| {
        if waits && let Some(read) = unread {
            return Ok(read.reason(c, pool.rules, &tuning, turn));
        }
        let mut pass = Intent::refused(c, pool.rules, why, tuning.escalation_bytes);
        if allowance_wait && matches!(pass.waits, Some(For::Room | For::Allowance)) {
            for (role, offers) in stage_waits {
                waiting.entry(role).or_default().extend(offers);
            }
        }
        pass.missing = Some(Missing {
            rule: rule.clone(),
            path: path.clone(),
            stage: stage.clone(),
        });
        Ok(Some(pass))
    })
}

/// Proof inputs shared by ordinary routing and controller repeat admission.
pub(super) struct ReviewChecks<'a> {
    pub(super) row: &'a Row,
    pub(super) candidate: &'a Candidate,
    pub(super) rules: &'a Rules,
    pub(super) snapshot: &'a Snapshot,
    pub(super) landing: &'a crate::LandingSettings,
    pub(super) after: At,
    pub(super) denied: At,
}

/// Collect the policy-eligible offers of each currently missing stage,
/// including alternatives. An empty entry prevents a generic mix claim.
pub(in super::super) fn review_claim_offers(
    row: &Row,
    mut candidate: Candidate,
    snapshot: &Snapshot,
    (rules, landing, tuning): (&Rules, &crate::LandingSettings, Tuning),
    doc: &PolicyDoc,
    main: Option<&str>,
) -> BTreeMap<String, BTreeSet<crate::allowance::Offered>> {
    let visit = row.review.visit();
    candidate.writers.extend(row.routing.wrote(visit.as_ref()));
    let checks = ReviewChecks {
        row,
        candidate: &candidate,
        rules,
        snapshot,
        landing,
        after: row.routing.signoff_after(visit.as_ref()),
        denied: row.routing.denied(visit.as_ref()),
    };
    let assumed = checks.assumed_main(main);
    let main = main.or(assumed.as_deref());
    let mut offers = BTreeMap::new();
    let Ok(checked) = checks.check(main, None) else {
        return offers;
    };
    let read = contract_read::claim_gate(row, &candidate, rules, landing, &tuning);
    let held = contract_read::held(read.as_ref(), &checked);
    let judgement = judge_held(Ok(doc), &checked.change, &checked.receipts, &tuning, &held);
    let _: Result<(), Refusal> = alternatives_for(
        doc,
        &checked.change,
        &checked.receipts,
        &judgement,
        &held,
        |path, index, refuses| {
            let stage = &path.stage[index];
            let worker = row.task.worker(&stage.role(index));
            let eligible: &mut BTreeSet<_> = offers.entry(worker.role.clone()).or_default();
            let key = worker.seat().key()?;
            let last_unread =
                index + 1 == path.stage.len() && read.as_ref().is_some_and(|g| !g.open());
            let needs_main = main.is_none()
                && !checked.receipts.is_empty()
                && stage.main != crate::review_policy::MainNeed::Any;
            if !checked.conflict && !last_unread && !needs_main {
                for offer in rules.offers(&worker, candidate.class.complexity) {
                    for login in &offer.accounts {
                        let Some(account) = rules.accounts.get(login) else {
                            continue;
                        };
                        let binding = Binding {
                            number: 0,
                            host: account.host.clone(),
                            account: Some(login.clone()),
                            model: Some(offer.model.clone()),
                            effort: offer.effort.clone(),
                        };
                        if row
                            .review_offer(
                                &key,
                                &worker,
                                &binding,
                                rules,
                                snapshot,
                                Basis::Offer,
                                refuses,
                            )
                            .is_ok()
                        {
                            eligible.insert(crate::allowance::Offered {
                                account: login.clone(),
                                model: offer.model.clone(),
                            });
                        }
                    }
                }
            }
            // Visit every path so an eligible alternative can still reserve.
            Err(Refusal::plain("collect review offers"))
        },
    );
    offers
}
