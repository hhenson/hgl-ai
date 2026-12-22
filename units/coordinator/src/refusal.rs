//! The lander's typed refusals. Only a failed gate or a merge conflict at
//! this head is the author's to correct. Never read authority from the line.
use crate::{
    lander::{Answer, What},
    redact::single_line,
    review::Visit,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Message, hub};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
        // A conflict is no matter of a gate, a review or an earlier PR.
        ensure!(
            b["kind"] != "CONFLICT" || b["failure"] == "blocked",
            "contradictory lander refusal"
        );
        let main = &b["main"];
        ensure!(
            main.is_null() || main.as_str().is_some_and(crate::events::commit),
            "invalid main"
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
            main: main.as_str().map(str::to_owned),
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
            ("CONFLICT", "blocked") => Some(Fault::Conflict),
            ("BLOCKED", "checks_failed" | "build_failed") => Some(Fault::Gate),
            _ => None,
        }
    }

    /// Whether `main` is known to have moved on since this answer. The head
    /// then needs a fresh gate, whatever this one found.
    fn outdated(&self, main: Option<(u64, &str)>) -> bool {
        main.is_some_and(|(at, main)| at > self.seq && self.main.as_deref() != Some(main))
    }
}

/// What the lander answered for one PR.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Refusals {
    // The author's faults, by event ID.
    faults: BTreeMap<String, Refusal>,
    // The first place that names each request. A late answer to an earlier
    // visit's request says nothing of this visit.
    asked: BTreeMap<String, u64>,
    // The entries that an operator dropped, by request.
    #[serde(default)]
    drops: BTreeMap<String, Dropped>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Dropped {
    pr: u64,
    head: String,
    // As in `What::Dropped`.
    task: Option<u64>,
    seq: u64,
}

impl Refusals {
    /// Keep the first place at which this request is known. True if it is new.
    pub fn asked(&mut self, request: &str, at: u64) -> bool {
        let known = self.asked.get(request).copied();
        if known.is_some_and(|first| first <= at) {
            return false;
        }
        self.asked.insert(request.into(), at);
        true
    }

    pub fn record(&mut self, id: &str, refusal: Refusal, now: Option<&Visit>) {
        self.asked(&refusal.request, refusal.seq);
        if let Some(now) = now {
            self.faults
                .retain(|_, r| r.pr != now.pr || r.head == now.head || r.seq > now.after);
        }
        if refusal.fault().is_some() {
            self.faults.entry(id.into()).or_insert(refusal);
        }
    }

    /// Take over what came before the PR's task was proved.
    pub fn absorb(&mut self, staged: Self, issue: u64) {
        for (request, at) in &staged.asked {
            self.asked(request, *at);
        }
        let old = staged.drops;
        let own = |r: &Refusal| r.issue.is_none_or(|n| n == issue);
        let staged = staged.faults.into_iter().filter(|(_, r)| own(r));
        self.faults.extend(staged);
        self.drops.extend(old);
    }

    /// Keep an operator's drop, whether or not its entry was seen here.
    /// True if it is new.
    pub fn dropped(&mut self, a: &Answer, now: Option<&Visit>) -> bool {
        let (What::Dropped(task), Some(request), Some(head)) = (&a.what, &a.request, &a.head)
        else {
            return false;
        };
        if let Some(now) = now {
            self.drops
                .retain(|_, d| d.pr != now.pr || d.head == now.head || d.seq > now.after);
        }
        let drop = Dropped {
            pr: a.pr,
            head: head.clone(),
            task: *task,
            seq: a.seq,
        };
        self.drops.insert(request.clone(), drop).is_none()
    }

    /// The entries for this task that were dropped at this visit.
    pub fn drops(&self, now: &Visit, issue: u64) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for (request, d) in &self.drops {
            let own = d.task.is_none_or(|n| n == issue);
            if own && d.pr == now.pr && d.head == now.head && now.holds(d.seq) {
                found.insert(request.clone());
            }
        }
        found
    }

    /// The faults at this visit that no newer `main` overtook, oldest first.
    pub fn faults(&self, now: &Visit, main: Option<(u64, &str)>) -> Vec<(&Refusal, Fault)> {
        // A request named before the last known change of head asked for an
        // earlier visit, even if this one looks like the head's first.
        let asked = |r: &Refusal| self.asked.get(&r.request).is_none_or(|&at| at > now.after);
        let mut found: Vec<_> = self
            .faults
            .values()
            .filter(|r| r.pr == now.pr && r.head == now.head && r.seq > now.after)
            .filter(|r| asked(r) && !r.outdated(main))
            .filter_map(|r| r.fault().map(|f| (r, f)))
            .collect();
        found.sort_by_key(|(r, _)| r.seq);
        found
    }
}
