//! An idle follow has a projected Ready and no writer turn. A reproducible
//! merge explains that gap. Only an unchanged PR diff can also carry review.
use super::{Reviews, Target, Writers, carry, ready, reviews, turn};
use crate::git::{GitWorkspace, MOST_LIST, full_head};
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

// Only the last uninterrupted run of pushes can connect two visits. A
// return, a close, or an unknown head cannot refresh an old receipt.
fn visit(t: Target<'_>, events: &[&Message], path: &[&str]) -> Option<(u64, u64)> {
    let mut pushes = Vec::new();
    let mut newest = 0;
    for (i, m) in events.iter().enumerate() {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge"
            || a.repo.as_deref() != Some(t.repo)
            || a.pr != Some(t.pr)
            || m.env.kind != "evt.forge.pr"
            || m.env.v != 1
        {
            continue;
        }
        match m.body["kind"].as_str() {
            Some("pull-request-closed" | "pull-request-merged") => pushes.clear(),
            Some("pull-request-synchronized") => {
                let n = m.body["push"].as_u64()?;
                if n > newest {
                    newest = n;
                    pushes.push((i, a.head.as_deref()));
                }
            }
            _ => {}
        }
    }
    let mut pushes = pushes.into_iter().rev();
    let mut end = None;
    for head in &path[..path.len() - 1] {
        let (i, observed) = pushes.next()?;
        if observed? != *head {
            return None;
        }
        end = Some(i);
    }
    let end = end?;
    // A branch that left one of the later heads and came back needs
    // evidence from the new visit, even if the Git commits are identical.
    if events[..end].iter().any(|m| {
        m.env.sender == "forge"
            && m.env.kind == "evt.forge.pr"
            && m.env.about.as_ref().is_some_and(|a| {
                a.repo.as_deref() == Some(t.repo)
                    && a.pr == Some(t.pr)
                    && a.head
                        .as_deref()
                        .is_some_and(|head| path[..path.len() - 1].contains(&head))
            })
    }) {
        return None;
    }
    let old = Target {
        head: path.last()?,
        ..t
    };
    let seen = crate::tier::from_originals(old, &events[..end]).ok()?;
    Some((seen.after, events[end].place.seq))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn extend<'a>(
    ws: &GitWorkspace,
    t: Target<'_>,
    events: &[&'a Message],
    writers: &Writers,
    links: &BTreeMap<&str, &str>,
    global: &[String],
    revoked: impl Fn(&str, u64) -> bool,
    current: &mut Reviews<'a>,
) -> Result<()> {
    if !links.contains_key(t.head)
        || !events.iter().any(|m| {
            m.env.kind == "evt.roles.receipt"
                && m.body["head"]
                    .as_str()
                    .is_some_and(|h| links.values().any(|&old| old == h))
        })
    {
        return Ok(());
    }
    let mut path = vec![t.head];
    let mut at = t.head;
    while let Some(&parent) = links.get(at) {
        path.push(parent);
        let old = Target { head: parent, ..t };
        // Contradictory old answers give no credit. An exact new review
        // can still settle this head.
        let Ok(prior) = reviews(old, events, writers, 0, &revoked) else {
            break;
        };
        if prior
            .eligible
            .iter()
            .any(|r| !r.signoff && r.event.body["verdict"] == "findings")
        {
            break;
        }
        let parents = ws.parents_of(at).await?;
        let [_, main] = parents.as_slice() else { break };
        let (base, _) = carry::comparison(ws, main, parent).await?;
        if !carry::main_carries(ws, parent, &base, t.main, global)
            .await?
            .carries()
            || (main.as_str() != t.main
                && !carry::main_carries(ws, parent, &base, main, global)
                    .await?
                    .carries())
            || diff(ws, &base, parent).await? != diff(ws, main, at).await?
        {
            break;
        }
        if prior.eligible.iter().any(|r| !r.signoff) {
            // As in the coordinator, use one earlier head. Never assemble
            // a multi-stage review from different earlier visits.
            if let Some((after, until)) = visit(t, events, &path) {
                for mut review in prior.eligible {
                    if review.seq() > after
                        && review.seq() < until
                        && review.event.body.get("review_base").is_none()
                        // A reviewer may already have checked out the incoming
                        // main. Both endpoints were proved disjoint above.
                        && review.reviewed_main(|_| false).is_some_and(|s| s == base.as_str() || s == main.as_str())
                    {
                        review.merged = true;
                        current.eligible.push(review);
                    }
                }
            }
            break;
        }
        at = parent;
    }
    current.eligible.sort_by_key(super::Review::seq);
    Ok(())
}
