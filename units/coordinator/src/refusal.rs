//! The lander's typed refusals. Only a failed gate or a merge conflict at
//! this head is the author's to correct. Never read authority from the line.
use crate::redact::single_line;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Message, hub};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Refusal {
    pub repo: String,
    pub pr: u64,
    pub issue: Option<u64>,
    pub head: String,
    pub seq: u64,
    /// The `req.lander.land` this answers.
    pub request: String,
    pub failure: String,
    pub kind: String,
    pub retry: bool,
    pub main: Option<String>,
    /// Shown only, and as the sender wrote it until `bound`.
    pub line: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    Gate,
    Conflict,
}

impl Refusal {
    pub fn read(m: &Message) -> Result<Self> {
        let b = &m.body;
        let a = m.env.about.as_ref().context("missing about")?;
        ensure!(
            m.env.sender == "lander"
                && m.place.stream == hub::EVENTS
                && m.place.seq > 0
                && crate::schema::accepts("evt.lander.refused.v1", b),
            "invalid lander refusal"
        );
        let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
        Ok(Self {
            repo: a
                .repo
                .clone()
                .filter(|r| hub::is_repo(r))
                .context("missing repository")?,
            pr: a.pr.filter(|&n| n > 0).context("missing PR")?,
            issue: a.issue,
            head: a
                .head
                .clone()
                .filter(|h| crate::events::commit(h))
                .context("bad head")?,
            seq: m.place.seq,
            request: text("request"),
            failure: text("failure"),
            kind: text("kind"),
            retry: b["retry"] == true,
            main: b["main"].as_str().map(str::to_owned),
            line: text("line"),
        })
    }

    /// Keep the line safe to show, within `lander_text_bytes`.
    pub fn bound(mut self, max_bytes: usize) -> Self {
        self.line = single_line(&self.line, max_bytes);
        self
    }

    /// A wait, a hold, a moved main, a missing review and a gate that did
    /// not run ask nothing of the author. A retry is still the lander's.
    pub fn fault(&self) -> Option<Fault> {
        match (self.kind.as_str(), self.failure.as_str()) {
            _ if self.retry => None,
            ("CONFLICT", _) => Some(Fault::Conflict),
            ("BLOCKED", "checks_failed" | "build_failed") => Some(Fault::Gate),
            _ => None,
        }
    }
}

/// Refusals by event ID. Those before the current visit can never apply.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Refusals(BTreeMap<String, Refusal>);

impl Refusals {
    pub fn record(&mut self, id: &str, refusal: Refusal, after: u64) {
        self.0.retain(|_, r| r.seq > after);
        self.0.entry(id.into()).or_insert(refusal);
    }

    /// This visit's refusals that the author must correct, oldest first.
    pub fn faults(&self, pr: u64, head: &str, after: u64) -> Vec<(&Refusal, Fault)> {
        let mut found: Vec<_> = self
            .0
            .values()
            .filter(|r| r.pr == pr && r.head == head && r.seq > after)
            .filter_map(|r| r.fault().map(|f| (r, f)))
            .collect();
        found.sort_by_key(|(r, _)| r.seq);
        found
    }
}
