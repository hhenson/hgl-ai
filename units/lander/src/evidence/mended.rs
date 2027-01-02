//! A review of an earlier head whose findings are all small (hgl-ai#9094). Once the author
//! has changed that head, and nobody else has, the policy can ask for no second review.
//! What is not proved only withholds that: the head then needs a review of its own.
use super::{Checked, Review, Reviews, Target, VisitCutoff, Writers, carry, merged, reviews};
use crate::git::{GitWorkspace, MOST_LIST};
use crate::{
    journal::Asked,
    plan::CONTRACTS,
    review_facts::{Carry, MainFact, ProofFact, Receipt},
    review_judge::Judgement,
    review_policy::PolicyDoc,
};
use anyhow::Result;
use hgl_ai_kit::Message;
use std::collections::BTreeMap;

/// What moved the head, each from a head to the one before it.
#[derive(Clone, Copy)]
pub(crate) struct Steps<'s> {
    /// Turns of the author.
    pub author: &'s BTreeMap<&'s str, &'s str>,
    /// Merges of main that Git makes again without a conflict ([`merged::links`]).
    pub merges: &'s BTreeMap<&'s str, &'s str>,
}

impl<'s> Steps<'s> {
    /// The heads from the target's back to the last one before it that has a review of this
    /// change. `None` where there is none, or where the author did nothing since.
    pub(super) fn to_review(self, t: Target<'s>, events: &[&Message]) -> Option<Vec<&'s str>> {
        let reviewed = |head: &str| {
            events.iter().any(|m| {
                m.env.kind == "evt.roles.receipt"
                    && m.body["repo"] == t.repo
                    && m.body["pr"] == t.pr
                    && m.body["head"] == head
                    && m.env.about.as_ref().is_some_and(|a| {
                        a.repo.as_deref() == Some(t.repo)
                            && a.pr == Some(t.pr)
                            && a.issue.unwrap_or(t.pr) == t.issue
                    })
            })
        };
        let mut path = vec![t.head];
        let mut authored = false;
        let mut at = t.head;
        loop {
            let mended = self.author.get(at);
            authored |= mended.is_some();
            at = mended.or_else(|| self.merges.get(at))?;
            if path.contains(&at) {
                return None;
            }
            path.push(at);
            if reviewed(at) {
                return authored.then_some(path);
            }
        }
    }

    /// How a review of the last head of `path` reaches the first: `None` unless the author's
    /// own commits, and merges of main that leave the change as it was, are all that came
    /// since, with at least one such commit. `published`: the main that a merge can take in.
    async fn proved(
        self,
        ws: &GitWorkspace,
        path: &[&str],
        published: &str,
        target: &str,
        global: &[String],
    ) -> Result<Option<Carry>> {
        let mut carry = Carry::Exact;
        let mut mended = false;
        for pair in path.windows(2) {
            let (at, parent) = (pair[0], pair[1]);
            if !self.author.contains_key(at) {
                if !merged::unchanged(ws, pair, target, global).await? {
                    return Ok(None);
                }
                carry = Carry::Merge;
                continue;
            }
            let range = format!("{parent}..{at}");
            let commits = ws
                .run_checked_limited(
                    &["rev-list", "--first-parent", "--parents", &range],
                    "the change's commit list",
                    MOST_LIST,
                )
                .await?;
            let mut next = at;
            for line in commits.lines() {
                let ids: Vec<_> = line.split_whitespace().collect();
                next = match ids[..] {
                    [id, before] if id == next => {
                        mended = true;
                        before
                    }
                    // One that settles a conflict, or changes more, is not made again.
                    [id, before, main] if id == next => {
                        if !ws.is_ancestor(main, published).await?
                            || ws.merge_tree(before, main).await? != Some(ws.tree_of(id).await?)
                            || !merged::unchanged(ws, &[id, before], target, global).await?
                        {
                            return Ok(None);
                        }
                        carry = Carry::Merge;
                        before
                    }
                    _ => return Ok(None),
                };
            }
            if next != parent {
                return Ok(None);
            }
        }
        Ok(mended.then_some(carry))
    }
}

/// The reviews of the last head of `path`, where each of its findings came before the
/// author's next push and after every finding at another head.
pub(super) fn answered<'m>(
    t: Target<'_>,
    path: &[&str],
    events: &[&'m Message],
    writers: &Writers,
    revoked: impl Fn(&str, u64) -> bool,
    asked: &Asked,
) -> Option<Reviews<'m>> {
    let source = *path.last()?;
    let (after, until) = crate::tier::carry_visit(t, events, path)?;
    let (observed, through) = merged::bounds(asked, path)?;
    let mut found = reviews(
        Target { head: source, ..t },
        events,
        writers,
        VisitCutoff::ForgePush(after.max(observed)),
        &revoked,
    )
    .ok()?;
    let other = merged::other_finding(t, source, events, writers, &revoked).ok()?;
    let other = other.as_ref().map_or(0, Review::seq);
    let in_time = |r: &Review<'_>| (other + 1..until).contains(&r.seq()) && r.seq() <= through;
    found.eligible.retain(|r| !r.signoff);
    if found
        .eligible
        .iter()
        .any(|r| r.event.body["verdict"] == "findings" && !in_time(r))
    {
        return None;
    }
    found.eligible.retain(in_time);
    Some(found)
}

/// The receipts that could fill a stage at this head if Git proved all that they name, each
/// with the main that it reviewed.
#[allow(clippy::too_many_arguments)]
pub(super) fn candidates<'m>(
    path: &[&str],
    found: Reviews<'m>,
    writers: &Writers,
    policy: Result<&PolicyDoc, &str>,
    rule: &Judgement,
    published: Option<&str>,
    current: &Checked<'_>,
) -> Vec<(Receipt, &'m str)> {
    let (Ok(rows), Some(&source)) = (policy.and_then(PolicyDoc::rows), path.last()) else {
        return Vec::new();
    };
    let t = Target {
        head: source,
        ..current.target
    };
    let mains: BTreeMap<_, _> = found
        .eligible
        .iter()
        .filter_map(|r| Some((r.seq(), r.event.body["main"].as_str()?)))
        .collect();
    let possible = |main: &str| match published {
        Some(base) if base == main => MainFact::Disjoint.published(),
        _ => MainFact::Disjoint,
    };
    let all = Checked::from_originals(t, &[], writers.clone(), found, |_| false, possible).receipts;
    // Without a finding the author changed the head for another reason.
    if all.iter().all(|r| r.verdict == "clean") || !rows.settles(&current.change.risk, &all) {
        return Vec::new();
    }
    all.into_iter()
        .filter(|r| r.carry == Carry::Exact && matches!(r.proof, ProofFact::Proven { .. }))
        .filter_map(|mut r| {
            r.mended = Some(source.to_owned());
            let clean = Receipt {
                verdict: "clean".into(),
                ..r.clone()
            };
            let main = *mains.get(&r.seq)?;
            rule.can_fill(policy, &current.change, &clean)
                .then_some((r, main))
        })
        .collect()
}

/// Add to `current` the reviews of the earlier head that the author mended. `published`: the
/// base of the train that the head is a member of.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn extend(
    ws: &GitWorkspace,
    events: &[&Message],
    writers: &Writers,
    steps: Steps<'_>,
    global: &[String],
    revoked: impl Fn(&str, u64) -> bool,
    asked: &Asked,
    policy: Result<&PolicyDoc, &str>,
    rule: &Judgement,
    published: Option<&str>,
    current: &mut Checked<'_>,
) {
    let t = current.target;
    // A finding at this head waits for its own answer.
    if current.finding_here.is_some() {
        return;
    }
    let Some(path) = steps.to_review(t, events) else {
        return;
    };
    let Some(found) = answered(t, &path, events, writers, revoked, asked) else {
        return;
    };
    let receipts = candidates(&path, found, writers, policy, rule, published, current);
    if receipts.is_empty() {
        return;
    }
    let proved = async {
        // A contract is read again whatever was found.
        let (_, files) = carry::comparison(ws, t.main, t.head).await?;
        let contract = |path: &String| path.split('/').next() == Some(CONTRACTS);
        if files.iter().any(contract) {
            return Ok(Vec::new());
        }
        let base = published.unwrap_or(t.main);
        let Some(carry) = steps.proved(ws, &path, base, t.main, global).await? else {
            return Ok(Vec::new());
        };
        let mut facts = BTreeMap::new();
        for (_, main) in &receipts {
            if !facts.contains_key(main) {
                let fact = carry::main_carries(ws, t.head, main, t.main, global).await?;
                let fact = match published {
                    Some(base) if base == *main => fact.published(),
                    _ => fact,
                };
                facts.insert(*main, fact);
            }
        }
        let proved = receipts.into_iter().map(|(mut r, main)| {
            r.main = facts[main].clone();
            // The stage says whether a merge can carry its review.
            r.carry = carry;
            r
        });
        anyhow::Ok(proved.collect())
    };
    current.receipts.extend(proved.await.unwrap_or_default());
    current.receipts.sort_by_key(|r| r.seq);
}
