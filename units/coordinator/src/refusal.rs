//! The lander's typed refusals. Only a failed gate or a merge conflict at
//! this head is the author's to correct. Never read authority from the line.
use crate::{
    evt::{At, Origin, in_order},
    lander::{ANSWERS, Answer, What},
    redact::single_line,
    review::Visit,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message, hub};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Member {
    pub pr: u64,
    pub head: String,
    pub request: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Refusal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_member: Option<Box<Member>>,
    pub repo: String,
    pub pr: u64,
    pub issue: Option<u64>,
    pub head: String,
    pub seq: u64,
    /// The EVT that `seq` is of, once dispatch has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// The `req.lander.land` this answers.
    pub request: String,
    pub failure: String,
    pub kind: String,
    pub retry: bool,
    pub main: Option<String>,
    /// Shown only, and as the sender wrote it until `bound`.
    pub line: String,
    /// The builds and test runs of the ask's own gate that were not run. None
    /// where the builder refused the gate's request.
    #[serde(default)]
    pub ids: BTreeSet<String>,
}

/// A head that has a merge conflict, as the lander or the forge says, and the
/// `main` to merge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Conflicted {
    pub pr: u64,
    pub head: String,
    pub base: String,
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
            origin: None,
            request: text("request"),
            blocking_member: b
                .get("blocking_member")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?,
            failure: text("failure"),
            kind: text("kind"),
            retry: b["retry"] == true,
            main: main.as_str().map(str::to_owned),
            line: text("line"),
            ids: serde_json::from_value(b.get("ids").cloned().unwrap_or_else(|| json!([])))?,
        })
    }

    /// The conflict that the forge states at this EVT place, before any lander
    /// was asked. It answers no request.
    pub fn by_forge(task: &crate::Task, now: &Visit, at: At, main: &str) -> Self {
        Self {
            repo: task.repo.clone(),
            pr: now.pr,
            issue: Some(task.issue),
            head: now.head.clone(),
            seq: at.seq,
            origin: at.origin,
            request: String::new(),
            blocking_member: None,
            failure: "blocked".into(),
            kind: "CONFLICT".into(),
            retry: false,
            main: Some(main.into()),
            line: "The forge says that this head no longer merges with main.".into(),
            ids: BTreeSet::new(),
        }
    }

    pub fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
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
    pub fn outdated(&self, main: Option<(At, &str)>) -> bool {
        main.is_some_and(|(at, main)| at.newer(&self.at()) && self.main.as_deref() != Some(main))
    }

    /// Whether the other one, as EVT holds it, says the same. The line is kept as
    /// the settings of that time cut it.
    pub fn says(&self, other: Self) -> bool {
        let known = Self {
            seq: self.seq,
            origin: self.origin,
            line: self.line.clone(),
            ..other
        };
        *self == known
    }
}

/// Between a request's first id and the number of a later try.
const TRY: &str = "-try-";

/// The id of a request's first try, and the number of this one.
fn tries(request: &str) -> (&str, u64) {
    let later = request.rsplit_once(TRY);
    let later = later.and_then(|(first, n)| Some((first, n.parse().ok()?)));
    later.unwrap_or((request, 1))
}

/// The id of the next try of a request that the lander could not take.
pub(crate) fn next_try(request: &str) -> String {
    let (first, n) = tries(request);
    format!("{first}{TRY}{}", n + 1)
}

/// What the lander answered for one PR.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Refusals {
    // The answers that ended an ask, by event ID, whoever asked.
    #[serde(alias = "faults")]
    ended: BTreeMap<String, Refusal>,
    // The first place that names each request. A late answer to an earlier
    // visit's request says nothing of this visit. All tries of a request share
    // the entry of its first id, since an answer to any of them can still come.
    asked: BTreeMap<String, u64>,
    // The EVT of each of these places. Beside them, so that an earlier version
    // still reads the row.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    asked_in: BTreeMap<String, Origin>,
    // The entries that an operator dropped, by request.
    #[serde(default)]
    drops: BTreeMap<String, Dropped>,
    // The newest status of each ask, by its request.
    #[serde(default)]
    heard: BTreeMap<String, Answer>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Dropped {
    pr: u64,
    head: String,
    // As in `What::Dropped`.
    task: Option<u64>,
    seq: u64,
    // The EVT that `seq` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    // As `What::SetAside`: no drop if a refusal ended this ask.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    aside: bool,
}

impl Dropped {
    fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }
}

impl Refusals {
    /// Keep the first place at which this request is known. True if it is new.
    pub fn asked(&mut self, request: &str, at: At) -> bool {
        let known = self.asked_at(request);
        if known.is_some_and(|first| !first.newer(&at)) {
            return false;
        }
        let (request, _) = tries(request);
        self.asked.insert(request.into(), at.seq);
        match at.origin {
            Some(origin) => self.asked_in.insert(request.into(), origin),
            None => self.asked_in.remove(request),
        };
        true
    }

    fn asked_at(&self, request: &str) -> Option<At> {
        let (request, _) = tries(request);
        Some(At {
            seq: *self.asked.get(request)?,
            origin: self.asked_in.get(request).copied(),
        })
    }

    pub fn record(&mut self, id: &str, refusal: Refusal, now: Option<&Visit>) {
        self.asked(&refusal.request, refusal.at());
        if let Some(now) = now {
            self.ended
                .retain(|_, r| r.pr != now.pr || r.head == now.head || r.at().newer(&now.after));
        }
        if !refusal.retry {
            self.ended.entry(id.into()).or_insert(refusal);
        }
    }

    /// Find the EVT of each place that an earlier version saved without it. `own`
    /// is the request of the land step, with the Ready that it rests on. `born` gives
    /// the EVT of the oldest event of the PR that an ask is for, if that is known.
    pub async fn date(
        &mut self,
        hub: &dyn Hub,
        own: Option<(String, At)>,
        born: impl Fn(Option<u64>) -> Option<Origin>,
    ) -> Result<()> {
        for a in self.heard.values_mut().filter(|a| a.origin.is_none()) {
            let same = |m: &Message| {
                let there = crate::lander::read(m).ok().flatten();
                there.is_some_and(|there| there == *a)
            };
            let found = Origin::of_place(hub, &ANSWERS, a.seq, same).await?;
            a.origin = Some(found);
        }
        for (id, r) in self.ended.iter_mut().filter(|(_, r)| r.origin.is_none()) {
            let same = |m: &Message| Refusal::read(m).is_ok_and(|there| r.says(there));
            let found = Origin::of_event(hub, r.seq, id, same).await?;
            r.origin = Some(found);
        }
        for (request, d) in self.drops.iter_mut().filter(|(_, d)| d.origin.is_none()) {
            let same = |m: &Message| {
                let there = crate::lander::read(m).ok().flatten();
                there.is_some_and(|a| {
                    matches!(a.what, What::Dropped(_) | What::SetAside(_))
                        && (a.pr, &a.head) == (d.pr, &Some(d.head.clone()))
                        && a.request.as_ref() == Some(request)
                })
            };
            let found = Origin::of_place(hub, &["evt.lander.override"], d.seq, same).await?;
            d.origin = Some(found);
        }
        // An answer tells of what EVT its request's place is. Our own ask was
        // saved at the place of what made it, which tells nothing: it is taken to
        // be of its Ready's EVT. If all of its PR is of today's EVT, so is an ask.
        // Any other proves no current ask: an answer in today's EVT that names it
        // at that very place can be to an ask of an earlier one.
        let undated = |request: &&String| !self.asked_in.contains_key(*request);
        let undated: Vec<_> = self.asked.keys().filter(undated).cloned().collect();
        if undated.is_empty() {
            return Ok(());
        }
        let today = Origin::today(hub).await?;
        for request in undated {
            let seq = self.asked[&request];
            let own = own.as_ref().filter(|(id, _)| tries(id).0 == request);
            let known = self.said_at(&request, seq).or(own.map(|(_, at)| *at));
            let origin = known.and_then(|at| at.origin).or_else(|| {
                let born = born(self.pr_of(&request));
                born.filter(|born| born.same_evt(&today))
            });
            self.asked_in
                .insert(request, origin.unwrap_or(Origin::GONE));
        }
        Ok(())
    }

    /// The PR that this request is for, if an answer to it is known.
    fn pr_of(&self, request: &str) -> Option<u64> {
        let heard = self.heard.iter().map(|(id, a)| (id, a.pr));
        let ended = self.ended.values().map(|r| (&r.request, r.pr));
        let drops = self.drops.iter().map(|(id, d)| (id, d.pr));
        let mut all = heard.chain(ended).chain(drops);
        all.find(|(id, _)| tries(id).0 == request).map(|(_, pr)| pr)
    }

    /// The place of an answer to this request, or to a later try of it.
    fn said_at(&self, request: &str, seq: u64) -> Option<At> {
        let heard = self.heard.iter().map(|(id, a)| (id, a.at()));
        let ended = self.ended.values().map(|r| (&r.request, r.at()));
        let mut said = heard.chain(ended);
        let known = said.find(|(id, at)| tries(id).0 == request && at.seq == seq);
        known.map(|(_, at)| at)
    }

    /// Take over what came before the PR's task was proved.
    pub fn absorb(&mut self, staged: Self, issue: u64) {
        for request in staged.asked.keys() {
            if let Some(at) = staged.asked_at(request) {
                self.asked(request, at);
            }
        }
        let old = staged.drops;
        let own = |r: &Refusal| r.issue.is_none_or(|n| n == issue);
        let ended = staged.ended.into_iter().filter(|(_, r)| own(r));
        self.ended.extend(ended);
        self.drops.extend(old);
        for a in staged.heard.into_values() {
            self.hear(&a, None);
        }
    }

    /// Keep the newest status of an ask, for a step that comes later or
    /// adopts its entry later. True if it is new.
    pub fn hear(&mut self, a: &Answer, now: Option<&Visit>) -> bool {
        let (What::Status(..), Some(request)) = (&a.what, &a.request) else {
            return false;
        };
        // An entry can outlast a visit, and a status can come before the
        // push of its head. The rest is of heads that have gone.
        if let Some(now) = now {
            self.heard
                .retain(|_, h| h.head.as_ref() == Some(&now.head) || h.at().newer(&now.after));
        }
        let known = self.heard.get(request);
        let newer = known.is_none_or(|h| a.at().newer(&h.at()));
        if newer {
            self.heard.insert(request.clone(), a.clone());
        }
        newer
    }

    pub fn heard(&self, request: &str) -> Option<&Answer> {
        self.heard.get(request)
    }

    pub fn later_status(&self, pr: u64, at: At) -> bool {
        self.heard.values().any(|a| a.pr == pr && a.at().newer(&at))
    }

    /// Keep an operator's drop, whether or not its entry was seen here.
    /// True if it is new.
    pub fn dropped(&mut self, a: &Answer, now: Option<&Visit>) -> bool {
        let (What::Dropped(task) | What::SetAside(task), Some(request), Some(head)) =
            (&a.what, &a.request, &a.head)
        else {
            return false;
        };
        if let Some(now) = now {
            self.drops
                .retain(|_, d| d.pr != now.pr || d.head == now.head || d.at().newer(&now.after));
        }
        let aside = matches!(a.what, What::SetAside(_));
        // The ask left by that plain drop, at its own place.
        if aside && self.drops.get(request).is_some_and(|d| !d.aside) {
            return false;
        }
        let drop = Dropped {
            pr: a.pr,
            head: head.clone(),
            task: *task,
            seq: a.seq,
            origin: a.origin,
            aside,
        };
        self.drops.insert(request.clone(), drop).is_none()
    }

    /// The entries for this task that were dropped at this visit.
    pub fn drops(&self, now: &Visit, issue: u64) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for (request, d) in &self.drops {
            let own = d.task.is_none_or(|n| n == issue);
            let here = d.pr == now.pr && d.head == now.head && now.holds(d.at());
            if own && here && !(d.aside && self.gone_before(now, request)) {
                found.insert(request.clone());
            }
        }
        found
    }

    /// Whether the ask of an attempt that was set aside had left the queue by
    /// itself. The lander sets the last attempt aside all the same.
    fn gone_before(&self, now: &Visit, request: &str) -> bool {
        // The refusal can come before the set-aside or after it.
        if self.ended.values().any(|r| r.request == request) {
            return true;
        }
        // An ask for another head replaces one of an earlier visit, and no
        // answer says so. A status since then shows that it was still there.
        let asked = self.asked_at(request);
        let heard = self.heard.get(request);
        asked.is_some_and(|at| !at.newer(&now.after))
            && heard.is_none_or(|a| !a.at().newer(&now.after))
    }

    /// The answer at this place that ended an ask.
    pub fn ended_at(&self, seq: u64) -> Option<&Refusal> {
        self.ended.values().find(|r| r.seq == seq)
    }

    /// Whether this ask left the queue by a set-aside of its missed attempt,
    /// and by no plain drop.
    pub fn only_set_aside(&self, request: &str) -> bool {
        self.drops.get(request).is_some_and(|d| d.aside)
    }

    /// The answer at this visit that ended this request's own entry.
    pub fn ended(&self, now: &Visit, request: &str) -> Option<&Refusal> {
        self.at(now).into_iter().find(|r| r.request == request)
    }

    /// The newest answer that ended an ask at this visit, whoever asked.
    pub fn last(&self, now: &Visit, issue: u64) -> Option<&Refusal> {
        self.at(now)
            .into_iter()
            .filter(|r| r.issue.is_none_or(|n| n == issue))
            .reduce(|a, b| if a.at().newer(&b.at()) { a } else { b })
    }

    /// The merge conflict of this head, if that is the newest fault found at
    /// this visit. It stands though `main` has moved on since: the head still
    /// conflicts with the commit named here. A gate that failed later ran on a
    /// clean merge.
    pub fn conflicted(&self, now: &Visit, issue: u64) -> Option<Conflicted> {
        let (newest, fault) = self
            .faults(now, None)
            .into_iter()
            .rfind(|(r, _)| r.issue.is_none_or(|n| n == issue))?;
        if fault != Fault::Conflict || newest.blocking_member.is_some() {
            return None;
        }
        let base = newest.main.clone()?;
        Some(Conflicted {
            pr: now.pr,
            head: now.head.clone(),
            base,
        })
    }

    fn at(&self, now: &Visit) -> Vec<&Refusal> {
        // A request named before the last known change of head asked for an
        // earlier visit, even if this one looks like the head's first.
        let place = |r: &Refusal| self.asked_at(&r.request);
        let asked = |r: &Refusal| place(r).is_none_or(|at| at.newer(&now.after));
        self.ended
            .values()
            .filter(|r| r.pr == now.pr && r.head == now.head && r.at().newer(&now.after))
            .filter(|r| asked(r))
            .collect()
    }

    /// Whether any refusal ended a land ask at this visit.
    pub fn has_ended(&self, now: &Visit) -> bool {
        !self.at(now).is_empty()
    }

    /// The faults at this visit that no newer `main` overtook, oldest first.
    pub fn faults(&self, now: &Visit, main: Option<(At, &str)>) -> Vec<(&Refusal, Fault)> {
        let found = self
            .at(now)
            .into_iter()
            .filter(|r| !r.outdated(main))
            .filter_map(|r| r.fault().map(|f| (r, f)));
        in_order(found, |(r, _)| r.at())
    }
}
