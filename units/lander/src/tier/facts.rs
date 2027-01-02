use crate::{
    evidence::{Target, complete_originals},
    risk::{HIGH, Issues, SENSITIVE, Stay, short},
    schema, standing,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Message;

/// One subject's labels as the forge has them now, and whether its
/// risk-high still counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LabelHistory {
    pub current: Vec<String>,
    /// Why risk-high still counts, and what ends it, as the status says it.
    pub high: Option<String>,
    /// Why `risk:sensitive` counts: it is there, or was or may have been once.
    /// No later label takes that back.
    pub sensitive: Option<String>,
}

/// By the risk document alone (`risk.rs`). An event cannot show who removed
/// a label, nor what was labelled before the hub existed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Labels {
    /// The task where it is now, as a reason names it.
    pub task: String,
    pub issue: LabelHistory,
    pub pr: LabelHistory,
    pub closing: Vec<LabelHistory>,
    /// All of them, by every name, for the owner's questions.
    pub subjects: Issues,
}

/// What the events show of the change.
#[derive(Debug)]
pub(crate) struct Seen {
    /// Where an event ever showed risk-high. A later snapshot without it
    /// clears nothing.
    pub high: Issues,
    /// Where an event ever showed `risk:sensitive`.
    pub sensitive: Issues,
    pub stay: Stay,
    /// Only original evidence after this EVT place can earn credit.
    pub after: u64,
}

fn names(m: &Message, schema_id: &str) -> Result<Vec<String>> {
    ensure!(schema::accepts(schema_id, &m.body), "invalid label event");
    let names: Vec<String> = serde_json::from_value(m.body["names"].clone())?;
    ensure!(
        m.body["labels"]
            .as_array()
            .is_some_and(|ids| ids.len() == names.len())
            && names.iter().all(|s| !s.is_empty()),
        "incomplete labels"
    );
    Ok(names)
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Visit {
    #[default]
    Initial,
    Established,
    AwaitingPush,
    UnknownPush,
    Closed,
}

impl Visit {
    fn needs_push(&self) -> bool {
        matches!(self, Self::AwaitingPush | Self::UnknownPush)
    }
}

#[derive(Default)]
struct Pull<'a> {
    head: Option<&'a str>,
    visit: Visit,
    last_push: u64,
    after: u64,
    comparison: Option<&'a Message>,
    read: Option<&'a Message>,
}

impl<'a> Pull<'a> {
    fn invalidate(&mut self) {
        self.comparison = None;
        self.read = None;
    }

    // A label or thread count can be the only observation of an intervening
    // head when publication stops before the push.
    fn observe_head(&mut self, head: &'a str) {
        if self.head.replace(head).is_some_and(|old| old != head) {
            self.invalidate();
            if !matches!(self.visit, Visit::UnknownPush | Visit::Closed) {
                self.visit = Visit::AwaitingPush;
            }
        }
    }

    fn observe(&mut self, m: &'a Message) -> Result<()> {
        let head = m
            .env
            .about
            .as_ref()
            .and_then(|a| a.head.as_deref())
            .filter(|s| super::full_head(s));
        if let Some(head) = head {
            self.observe_head(head);
        }
        let kind = m.body["kind"].as_str();
        match kind {
            Some("pull-request-merged") => return Err(standing::gone("BLOCKED", "PR merged")),
            Some("pull-request-closed") => {
                self.invalidate();
                self.visit = Visit::Closed;
            }
            // Forge reports a reopen as opened. A delayed historical push
            // can arrive while closed, so keep its number without admitting
            // its comparison. Require a distinct push after the reopen.
            _ if self.visit == Visit::Closed => match kind {
                Some("pull-request-opened") if head.is_some() => {
                    ensure!(
                        schema::accepts("evt.forge.pr.v1", &m.body),
                        "invalid PR reopen"
                    );
                    self.visit = Visit::AwaitingPush;
                }
                Some("pull-request-synchronized") => {
                    self.last_push = self.last_push.max(push_number(m)?);
                }
                _ => {}
            },
            // The paths are against the base. A title can make a draft, so
            // each edit needs a new read (hgl-ai#3738).
            Some("pull-request-edited") if m.body["base_changed"] == false => self.read = None,
            Some("pull-request-edited") => self.invalidate(),
            Some("pull-request-labelled") => {}
            Some("pull-request-synchronized") => {
                let push = push_number(m)?;
                if head.is_none() {
                    self.invalidate();
                    self.last_push = self.last_push.max(push);
                    self.visit = Visit::UnknownPush;
                    return Ok(());
                }
                if push < self.last_push || (push == self.last_push && self.visit.needs_push()) {
                    self.invalidate();
                    return Ok(());
                }
                // A read can come first only on initial observation or after
                // a visible move. It might otherwise belong to the preceding
                // push, including one whose head we could not identify.
                if push > self.last_push
                    && matches!(self.visit, Visit::Established | Visit::UnknownPush)
                {
                    self.read = None;
                }
                // A later push can return to the same SHA. A repeat of
                // the same comparison must not age out fresh evidence.
                if push > self.last_push {
                    self.after = m.place.seq;
                }
                self.last_push = push;
                self.visit = Visit::Established;
                self.comparison = Some(m);
            }
            _ if head.is_none() => self.invalidate(),
            Some("pull-request-read") => self.read = Some(m),
            Some("pull-request-opened") if !self.visit.needs_push() => {
                self.visit = Visit::Established;
                // The forge's own webhook can follow the bound opening. One
                // that carries no comparison replaces none (evt.forge.pr.v1).
                let bare = m.body.get("files").is_none() && m.body.get("whole").is_none();
                if self.comparison.is_none() || !bare {
                    self.comparison = Some(m);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn event(&mut self, m: &'a Message) -> Result<()> {
        let a = m.env.about.as_ref().context("missing pull request")?;
        // Only a thread snapshot reports the current head. A delayed review
        // names the commit it reviewed, even if the PR has since moved.
        if m.env.kind == "evt.forge.review" && m.body["kind"] == "review-threads" {
            let head = a
                .head
                .as_deref()
                .filter(|s| super::full_head(s))
                .context("missing thread snapshot head")?;
            ensure!(
                schema::accepts("evt.forge.review.v1", &m.body),
                "invalid thread snapshot"
            );
            self.observe_head(head);
        }
        if m.env.kind != "evt.forge.pr" {
            return Ok(());
        }
        self.observe(m)
    }

    fn draft(self, t: Target<'_>) -> Result<bool> {
        if self.visit == Visit::Closed {
            return Err(standing::gone("BLOCKED", "PR closed"));
        }
        ensure!(self.head == Some(t.head), "stale PR head");
        ensure!(!self.visit.needs_push(), "missing push for PR head change");
        let comparison = self.comparison.context("missing current PR comparison")?;
        ensure!(
            comparison.env.about.as_ref().and_then(|a| a.issue) == Some(t.issue),
            "PR comparison lacks the task binding"
        );
        ensure!(
            schema::accepts("evt.forge.pr.v1", &comparison.body)
                && comparison.body["whole"] == true,
            "incomplete PR comparison"
        );
        let read = self.read.context("missing current PR read")?;
        ensure!(
            read.env
                .about
                .as_ref()
                .and_then(|a| a.issue)
                .is_none_or(|issue| issue == t.issue)
                && schema::accepts("evt.forge.pr.v1", &read.body),
            "invalid PR read"
        );
        read.body["draft"]
            .as_bool()
            .context("missing PR draft state")
    }
}

fn push_number(m: &Message) -> Result<u64> {
    m.body["push"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing push number")
}

/// Rebuild what was seen on every replay, including after restart.
pub(super) fn seen(t: Target<'_>, events: &[Message]) -> Result<Seen> {
    from_originals(
        t,
        &complete_originals(events, &[]).map_err(anyhow::Error::msg)?,
    )
}

pub(crate) fn from_originals(t: Target<'_>, originals: &[&Message]) -> Result<Seen> {
    let (seen, draft) = bound(t, originals)?;
    require_ready(draft)?;
    Ok(seen)
}

pub(crate) fn require_ready(draft: bool) -> Result<()> {
    ensure!(!draft, "draft PR");
    Ok(())
}

/// Only draft eligibility is optional. Always prove the live head, task,
/// current comparison and read before consulting the matching flow row.
pub(crate) fn bound(t: Target<'_>, originals: &[&Message]) -> Result<(Seen, bool)> {
    let (mut high, mut sensitive) = (Issues::new(), Issues::new());
    let mut note = |repo: &str, number: u64, names: Vec<String>| {
        for (label, shown) in [(HIGH, &mut high), (SENSITIVE, &mut sensitive)] {
            if super::has_label(&names, label) {
                shown.insert((short(repo), number));
            }
        }
    };
    let mut pull = Pull::default();
    for &m in originals {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge" || m.env.v != 1 {
            continue;
        }
        // A closing issue can be in another repository.
        if m.env.kind == "evt.forge.issue"
            && m.body["kind"] == "issue-labelled"
            && let (Some(repo), Some(number)) = (&a.repo, m.body["number"].as_u64())
        {
            ensure!(
                a.issue.is_none_or(|n| n == number),
                "conflicting issue labels"
            );
            note(repo, number, names(m, "evt.forge.issue.v1")?);
        }
        if a.repo.as_deref() != Some(t.repo) || a.pr != Some(t.pr) {
            continue;
        }
        pull.event(m)?;
        if m.env.kind == "evt.forge.pr" && m.body["kind"] == "pull-request-labelled" {
            note(t.repo, t.pr, names(m, "evt.forge.pr.v1")?);
        }
    }
    let after = pull.after;
    let stay = match pull.last_push {
        0 => Stay::Opened,
        push => Stay::Push(push),
    };
    let seen = Seen {
        high,
        sensitive,
        stay,
        after,
    };
    Ok((seen, pull.draft(t)?))
}

/// The active Ready head for `(repo, pr)` from deduplicated original events, if any.
/// Reuses [Pull] so closed states, delayed reads, thread-snapshot excursions, and
/// same-SHA higher-push returns match [bound]. Returns `(issue, head)`.
pub(crate) fn ready_head(
    repo: &str,
    pr: u64,
    task: Option<u64>,
    originals: &[&Message],
) -> Option<(u64, String)> {
    let mut pull = Pull::default();
    let mut retired = std::collections::BTreeSet::new();
    let mut ready_after = 0;
    let mut last_head_at = 0;
    let mut returning = false;
    for &m in originals {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge"
            || m.env.v != 1
            || a.repo.as_deref() != Some(repo)
            || a.pr != Some(pr)
        {
            continue;
        }
        if m.env.kind != "evt.forge.pr"
            && !(m.env.kind == "evt.forge.review" && m.body["kind"] == "review-threads")
        {
            continue;
        }
        let prev_head = pull.head;
        let prev_visit = pull.visit;
        let prev_after = pull.after;
        if pull.event(m).is_err() {
            return None;
        }
        if pull.visit == Visit::Closed {
            if let Some(old) = prev_head {
                retired.insert(old);
            }
            ready_after = m.place.seq;
            last_head_at = m.place.seq;
            returning = false;
            continue;
        }
        if prev_visit == Visit::Closed {
            if let Some(old) = prev_head
                && Some(old) != pull.head
            {
                retired.insert(old);
            }
            ready_after = m.place.seq;
            last_head_at = m.place.seq;
            returning = true;
            continue;
        }
        if pull.visit == Visit::UnknownPush {
            if let Some(old) = prev_head {
                retired.insert(old);
            }
            ready_after = m.place.seq;
            last_head_at = m.place.seq;
            returning = false;
            continue;
        }
        if pull.head != prev_head {
            if let Some(old) = prev_head {
                retired.insert(old);
            }
            let was_retired = pull.head.is_some_and(|h| retired.contains(h));
            if pull.visit == Visit::Established && pull.after > prev_after {
                if let Some(h) = pull.head {
                    retired.remove(h);
                }
                ready_after = if was_retired {
                    m.place.seq
                } else {
                    last_head_at
                };
                returning = false;
            } else if was_retired {
                returning = true;
                ready_after = m.place.seq;
            } else if prev_head.is_some() {
                ready_after = last_head_at;
                returning = false;
            } else {
                ready_after = 0;
                returning = false;
            }
        } else if pull.visit == Visit::Established
            && pull.after > prev_after
            && (prev_visit == Visit::Established || returning || prev_visit == Visit::UnknownPush)
        {
            if let Some(h) = pull.head {
                retired.remove(h);
            }
            ready_after = m.place.seq;
            returning = false;
        }
        if pull.head != prev_head
            || pull.after > prev_after
            || matches!(
                m.body["kind"].as_str(),
                Some("pull-request-opened" | "pull-request-synchronized")
            )
        {
            last_head_at = m.place.seq;
        }
    }
    if pull.visit == Visit::Closed || (pull.visit == Visit::Initial && pull.head.is_none()) {
        return None;
    }
    let pr_head = pull.head;
    let mut best: Option<(u64, u64, &str, bool)> = None;
    for &m in originals {
        if m.env.kind != "evt.roles.ready" {
            continue;
        }
        let Some(a) = &m.env.about else { continue };
        let Some(head) = a.head.as_deref().filter(|s| super::full_head(s)) else {
            continue;
        };
        let Some(ready_issue) = a.issue.filter(|&i| i > 0) else {
            continue;
        };
        let named_pr = a.pr == Some(pr);
        let issue = match task {
            Some(t) if t != ready_issue => continue,
            Some(t) => t,
            None if named_pr => ready_issue,
            None => continue,
        };
        if !named_pr && pr_head != Some(head) {
            continue;
        }
        let target = Target {
            repo,
            issue,
            pr,
            head,
            main: "",
        };
        if !crate::evidence::ready(m, target) {
            continue;
        }
        best = Some((m.place.seq, issue, head, named_pr));
    }
    let (ready_seq, issue, head, named_pr) = best?;
    match pr_head {
        Some(current) if current == head => {
            if returning || ready_seq <= ready_after {
                return None;
            }
            Some((issue, head.to_owned()))
        }
        _ => (named_pr && ready_seq > last_head_at).then(|| (issue, head.to_owned())),
    }
}

// Reuse the same head observations as the tier check. A read or label can
// precede the sync for that move. A second push to the same head is a return.
pub(crate) fn carry_visit(t: Target<'_>, events: &[&Message], path: &[&str]) -> Option<(u64, u64)> {
    if path.len() < 2 || path[0] != t.head {
        return None;
    }
    let mut pull = Pull::default();
    let mut moves = Vec::new();
    for (i, &m) in events.iter().enumerate() {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge"
            || m.env.v != 1
            || a.repo.as_deref() != Some(t.repo)
            || a.pr != Some(t.pr)
        {
            continue;
        }
        let (head, after) = (pull.head, pull.after);
        pull.event(m).ok()?;
        if matches!(pull.visit, Visit::Closed | Visit::UnknownPush) {
            moves.clear();
            continue;
        }
        if pull.head != head {
            moves.push((pull.head?, i, false));
        }
        if pull.after != after {
            let Some((_, _, confirmed)) = moves.last_mut() else {
                moves.push((pull.head?, i, true));
                continue;
            };
            if *confirmed {
                moves.clear();
                moves.push((pull.head?, i, true));
            } else {
                *confirmed = true;
            }
        }
    }
    let start = moves.len().checked_sub(path.len())?;
    let steps = &moves[start..];
    if !steps.iter().map(|s| s.0).eq(path.iter().rev().copied())
        || steps[1..].iter().any(|s| !s.2)
        || moves[..start]
            .iter()
            .any(|s| path[..path.len() - 1].contains(&s.0))
    {
        return None;
    }
    let end = steps[1].1;
    let old = Target {
        head: steps[0].0,
        ..t
    };
    let seen = from_originals(old, &events[..end]).ok()?;
    Some((seen.after, events[end].place.seq))
}
