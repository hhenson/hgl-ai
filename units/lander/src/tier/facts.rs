use crate::{
    evidence::{Target, complete_originals},
    schema, standing,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Message;

/// v1 snapshots have no removal actor. Only current labels set the named
/// tier, but an observed risk-high survives every subsequent snapshot.
#[derive(Default)]
pub(super) struct LabelHistory {
    pub current: Vec<String>,
    pub high: bool,
}

impl LabelHistory {
    pub fn replace(&mut self, names: Vec<String>) {
        self.high |= super::has_label(&names, "risk-high");
        self.current = names;
    }
}

pub(crate) struct Labels {
    pub(super) issue: LabelHistory,
    pub(super) pr: LabelHistory,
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

#[derive(Default, PartialEq, Eq)]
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
            Some("pull-request-merged") => return Err(standing::blocked("PR merged")),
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
                self.comparison = Some(m);
            }
            _ => {}
        }
        Ok(())
    }

    fn eligible(self, t: Target<'_>) -> Result<()> {
        if self.visit == Visit::Closed {
            return Err(standing::blocked("PR closed"));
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
        ensure!(read.body["draft"] == false, "draft PR");
        Ok(())
    }
}

fn push_number(m: &Message) -> Result<u64> {
    m.body["push"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing push number")
}

/// Rebuild both independent floors on every replay, including after restart.
/// Git supplies the actual paths for tier and signoff.
pub(super) fn labels(t: Target<'_>, events: &[Message]) -> Result<Labels> {
    from_originals(
        t,
        &complete_originals(events, &[]).map_err(anyhow::Error::msg)?,
    )
}

pub(crate) fn from_originals(t: Target<'_>, originals: &[&Message]) -> Result<Labels> {
    let mut issue = None;
    let mut pr = LabelHistory::default();
    let mut current_labels = None;
    let mut pull = Pull::default();
    for &m in originals {
        let Some(a) = &m.env.about else { continue };
        if a.repo.as_deref() != Some(t.repo) || m.env.sender != "forge" || m.env.v != 1 {
            continue;
        }
        if m.env.kind == "evt.forge.issue"
            && m.body["kind"] == "issue-labelled"
            && m.body["number"] == t.issue
        {
            ensure!(
                a.issue.is_none_or(|n| n == t.issue),
                "conflicting task labels"
            );
            issue
                .get_or_insert_with(LabelHistory::default)
                .replace(names(m, "evt.forge.issue.v1")?);
        }
        if a.pr != Some(t.pr) {
            continue;
        }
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
            pull.observe_head(head);
        }
        if m.env.kind != "evt.forge.pr" {
            continue;
        }
        pull.observe(m)?;
        if m.body["kind"] == "pull-request-labelled" {
            pr.replace(names(m, "evt.forge.pr.v1")?);
            current_labels = Some(a);
        }
        if pull.visit == Visit::Closed {
            // Keep the risk floor, but require a fresh label snapshot.
            current_labels = None;
        }
    }
    let after = pull.after;
    pull.eligible(t)?;
    ensure!(
        current_labels
            .context("missing current PR labels")?
            .head
            .as_deref()
            .is_none_or(|head| head == t.head),
        "stale PR labels"
    );
    Ok(Labels {
        issue: issue.context("missing task labels")?,
        pr,
        after,
    })
}
