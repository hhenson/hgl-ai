//! An idle follow has a projected Ready and no writer turn. A reproducible
//! merge explains that gap. Only an unchanged PR diff can also carry review.
use super::{Checked, Review, Target, VisitCutoff, Writers, carry, ready, reviews, turn};
use crate::git::{GitWorkspace, MOST_LIST, full_head};
use crate::{
    journal::Asked,
    review_facts::{Carry, Fact, MainFact},
    review_judge::Judgement,
    review_policy::PolicyDoc,
};
use anyhow::Result;
use hgl_ai_kit::Message;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) async fn links<'a>(
    ws: &GitWorkspace,
    t: Target<'a>,
    events: &[&'a Message],
    published: &str,
) -> Result<BTreeMap<&'a str, &'a str>> {
    let mut tips = BTreeSet::new();
    let mut needed = vec![t.head];
    let mut projected = BTreeSet::new();
    for &m in events {
        let b = &m.body;
        if turn(m)
            && b["task"]["repo"] == t.repo
            && b["task"]["issue"] == t.issue
            && b["can_write"] != false
        {
            let start = b["start_head"].as_str();
            needed.extend(start);
            if let Some(end) = b["end_head"].as_str()
                && Some(end) != start
            {
                tips.insert(end);
            }
        }
        if let Some(head) = m.env.about.as_ref().and_then(|a| a.head.as_deref())
            && full_head(head)
            && ready(m, Target { head, ..t })
        {
            projected.insert(head);
        }
    }
    let mut links = BTreeMap::new();
    for mut at in needed {
        while projected.contains(at) && !tips.contains(at) && !links.contains_key(at) {
            if !ws.commit_exists(at).await? {
                break;
            }
            let parents = ws.parents_of(at).await?;
            let [before, main] = parents.as_slice() else {
                break;
            };
            let Some(&parent) = tips
                .get(before.as_str())
                .or_else(|| projected.get(before.as_str()))
            else {
                break;
            };
            if !ws.is_ancestor(main, published).await?
                || ws.merge_tree(parent, main).await? != Some(ws.tree_of(at).await?)
            {
                break;
            }
            links.insert(at, parent);
            at = parent;
        }
    }
    Ok(links)
}

// Compare both names, modes and full object IDs, including binary files.
// Recomputing the merge alone would also accept edits to a shared file.
async fn diff(ws: &GitWorkspace, base: &str, head: &str) -> Result<String> {
    ws.run_checked_limited(
        &[
            "diff",
            "--raw",
            "--no-abbrev",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            "--no-ext-diff",
            base,
            head,
            "--",
        ],
        "the reviewed change",
        MOST_LIST,
    )
    .await
}

// The source must have been observed by the receiver. It may have missed
// intermediate pushes, but every visit it did observe must be on this path.
pub(super) fn bounds(asked: &Asked, path: &[&str]) -> Option<(u64, u64)> {
    let (head, after) = asked.trail.last()?;
    if head != path[0] || *after != asked.after {
        return None;
    }
    let source = *path.last()?;
    let mut steps = path.iter();
    let mut through = *after;
    for (head, bound) in asked.trail.iter().rev() {
        steps.find(|&&step| step == head.as_str())?;
        if *bound > through {
            return None;
        }
        if head == source {
            return Some((*bound, through));
        }
        through = *bound;
    }
    None
}

pub(super) async fn unchanged(
    ws: &GitWorkspace,
    path: &[&str],
    target: &str,
    global: &[String],
) -> Result<bool> {
    for pair in path.windows(2) {
        let (at, parent) = (pair[0], pair[1]);
        let parents = ws.parents_of(at).await?;
        let [_, main] = parents.as_slice() else {
            return Ok(false);
        };
        let (base, _) = carry::comparison(ws, main, parent).await?;
        if !carry::main_carries(ws, parent, &base, target, global)
            .await?
            .carries()
            || (main.as_str() != target
                && !carry::main_carries(ws, parent, &base, main, global)
                    .await?
                    .carries())
            || diff(ws, &base, parent).await? != diff(ws, main, at).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

// The coordinator keeps findings across earlier heads even though only one
// visit supplies clean credit. Include the whole checkout history of each
// disputed head so reviews can recognize revoked answers and redeliveries.
pub(super) fn other_finding<'a>(
    t: Target<'_>,
    source: &str,
    events: &[&'a Message],
    writers: &Writers,
    revoked: impl Fn(&str, u64) -> bool,
) -> Result<Option<Review<'a>>, String> {
    let mut groups = BTreeMap::<&str, Vec<&Message>>::new();
    for &m in events {
        if m.env.kind == "evt.roles.receipt"
            && m.body["repo"] == t.repo
            && m.body["pr"] == t.pr
            && let Some(head) = m.body["head"].as_str()
            && head != source
            && head != t.head
            && full_head(head)
        {
            groups.entry(head).or_default().push(m);
        }
    }
    let mut latest: Option<Review<'a>> = None;
    for (head, group) in groups {
        if !group.iter().any(|m| m.body["verdict"] == "findings") {
            continue;
        }
        let prior = reviews(
            Target { head, ..t },
            &group,
            writers,
            VisitCutoff::ForgePush(0),
            &revoked,
        )?;
        latest = latest
            .into_iter()
            .chain(prior.eligible)
            .filter(|r| r.event.body["verdict"] == "findings")
            .max_by_key(Review::seq);
    }
    Ok(latest)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn extend(
    ws: &GitWorkspace,
    events: &[&Message],
    writers: &Writers,
    links: &BTreeMap<&str, &str>,
    global: &[String],
    revoked: impl Fn(&str, u64) -> bool,
    asked: &Asked,
    policy: Result<&PolicyDoc, &str>,
    rule: &Judgement,
    current: &mut Checked<'_>,
) {
    let t = current.target;
    let mut path = vec![t.head];
    let mut at = t.head;
    while let Some(&parent) = links.get(at) {
        path.push(parent);
        at = parent;
        if !events
            .iter()
            .any(|m| m.env.kind == "evt.roles.receipt" && m.body["head"] == parent)
        {
            continue;
        }
        let old = Target { head: parent, ..t };
        let Some((after, until)) = crate::tier::carry_visit(t, events, &path) else {
            return;
        };
        let Some((observed, through)) = bounds(asked, &path) else {
            return;
        };
        let Ok(mut prior) = reviews(
            old,
            events,
            writers,
            VisitCutoff::ForgePush(after.max(observed)),
            &revoked,
        ) else {
            return;
        };
        // Leaving the visit ends positive credit. A delayed finding still
        // disputes the review, even when it arrives after the next push.
        prior.eligible.retain(|r| {
            !r.signoff
                && (r.event.body["verdict"] == "findings"
                    || (r.seq() < until && r.seq() <= through))
        });
        if prior.eligible.is_empty() {
            continue;
        }
        let Ok(finding) = other_finding(t, parent, events, writers, &revoked) else {
            return;
        };
        prior.eligible.extend(finding);

        // Only the latest reviewed visit can contribute. First judge the
        // strongest possible proof, without reading any receipt-named SHA.
        let mains: BTreeMap<_, _> = prior
            .eligible
            .iter()
            .filter_map(|r| r.reviewed_main(|_| false).map(|main| (r.seq(), main)))
            .collect();
        let mut candidate = Checked::from_originals(
            old,
            &[],
            writers.clone(),
            prior,
            |_| false,
            |_| MainFact::Disjoint,
        );
        candidate.receipts.retain_mut(|r| {
            if !mains.contains_key(&r.seq) || r.carry != Carry::Exact {
                return false;
            }
            r.carry = Carry::Merge;
            rule.can_fill(policy, &current.change, r)
        });
        if candidate.receipts.is_empty()
            || !unchanged(ws, &path, t.main, global).await.unwrap_or(false)
        {
            return;
        }
        // Inconclusive comparisons only withhold reuse. In particular a
        // bounded Git read cannot keep an exact new review from counting.
        let distinct: BTreeSet<_> = candidate.receipts.iter().map(|r| mains[&r.seq]).collect();
        let mut proven = BTreeSet::new();
        for main in distinct {
            if carry::main_carries(ws, parent, main, t.main, global)
                .await
                .is_ok_and(|fact| fact.carries())
            {
                proven.insert(main);
            }
        }
        candidate
            .receipts
            .retain(|r| proven.contains(mains[&r.seq]));
        // An earlier finding may be answered on either visit. The current
        // head's own finding is checked separately, without carried credit.
        let answers = current
            .receipts
            .iter()
            .filter(|r| r.carry == Carry::Exact)
            .chain(&candidate.receipts);
        if candidate.finding_here.is_none_or(|at| {
            current
                .unanswered_among(policy, Some(rule), at, answers)
                .is_none()
        }) {
            // An answer settles the dispute. Each stage still decides
            // whether its own review must follow the finding.
            if let (Fact::Known(here), Fact::Known(prior)) = (
                &mut current.change.last_finding,
                candidate.change.last_finding,
            ) {
                *here = (*here).max(prior);
            }
            current.receipts.extend(candidate.receipts);
            current.receipts.sort_by_key(|r| r.seq);
        }
        return;
    }
}
