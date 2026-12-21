use crate::{
    evidence::{Target, complete_originals},
    schema,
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

pub(super) struct Labels {
    pub issue: LabelHistory,
    pub pr: LabelHistory,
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

#[derive(Default)]
struct Pull<'a> {
    comparison: Option<&'a Message>,
    read: Option<&'a Message>,
    push: Option<(u64, &'a str)>,
}

impl<'a> Pull<'a> {
    fn invalidate(&mut self) {
        self.comparison = None;
        self.read = None;
    }

    fn observe(&mut self, t: Target<'_>, m: &'a Message) -> Result<()> {
        let kind = m.body["kind"].as_str();
        match kind {
            Some("pull-request-closed" | "pull-request-merged") => anyhow::bail!("PR closed"),
            Some("pull-request-edited") => self.invalidate(),
            Some("pull-request-opened" | "pull-request-synchronized" | "pull-request-read") => {
                // A new or returning head needs both observations again, in
                // either order. Never combine two different visits to one SHA.
                let Some(head) = m.env.about.as_ref().and_then(|a| a.head.as_deref()) else {
                    self.invalidate();
                    return Ok(());
                };
                if kind == Some("pull-request-synchronized") {
                    let push = m.body["push"]
                        .as_u64()
                        .filter(|n| *n > 0)
                        .context("missing push number")?;
                    // A redelivery with a new event id still cannot make an
                    // old push the comparison for a returning head.
                    if self
                        .push
                        .is_some_and(|(prev, sha)| push < prev || (push == prev && sha != head))
                    {
                        self.invalidate();
                        return Ok(());
                    }
                    self.push = Some((push, head));
                }
                if head != t.head {
                    self.invalidate();
                } else if kind == Some("pull-request-read") {
                    self.read = Some(m);
                } else {
                    self.comparison = Some(m);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn eligible(self, t: Target<'_>) -> Result<()> {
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

/// Rebuild both independent floors on every replay, including after restart.
/// Git supplies the actual paths for tier and signoff.
pub(super) fn labels(t: Target<'_>, events: &[Message]) -> Result<Labels> {
    let mut issue = None;
    let mut pr = None;
    let mut label_head = None;
    let mut pull = Pull::default();
    for m in complete_originals(events).map_err(anyhow::Error::msg)? {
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
        if m.env.kind != "evt.forge.pr" || a.pr != Some(t.pr) {
            continue;
        }
        if m.body["kind"] == "pull-request-labelled" {
            pr.get_or_insert_with(LabelHistory::default)
                .replace(names(m, "evt.forge.pr.v1")?);
            label_head = a.head.as_deref();
        }
        pull.observe(t, m)?;
    }
    pull.eligible(t)?;
    ensure!(
        label_head.is_none_or(|head| head == t.head),
        "stale PR labels"
    );
    Ok(Labels {
        issue: issue.context("missing task labels")?,
        pr: pr.context("missing PR labels")?,
    })
}
