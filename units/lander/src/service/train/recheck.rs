//! A look over the queue can take minutes. Right before a group is saved, read the head, the
//! hold and the open state of each member once more (#7897). One that changed is left out, and
//! only those behind it are judged again.
//!
//! The read is short: one question to the forge for all heads, what EVT has past the look,
//! once for all, and the risk document of each. A member without news whose document has the
//! revision of the look is as it was judged, unless the settings list other labels by now
//! (hgl-ai#8630).
use super::*;
use crate::{
    journal::{ReviewWait, require_no_wait, require_unheld},
    standing::fails,
    tier,
};

/// The labels that hold a change and those that delay its gate, as the settings list them.
#[derive(Clone, PartialEq)]
pub(super) struct Listed {
    hold: Vec<String>,
    wait: Vec<String>,
}

impl Listed {
    pub(super) fn of(s: &Settings) -> Self {
        Self {
            hold: s.hold_labels.clone(),
            wait: s.wait_labels.clone(),
        }
    }

    fn apply(&self, s: &Settings) -> Settings {
        let mut s = s.clone();
        s.hold_labels.clone_from(&self.hold);
        s.wait_labels.clone_from(&self.wait);
        s
    }

    fn held(&self, labels: &[String], untested: bool) -> Option<Why> {
        let held = require_unheld(labels, &self.hold);
        // The group is not saved, so its gate has not started either.
        let held = held.and_then(|()| match untested {
            true => Ok(()),
            false => require_no_wait(labels, &self.wait),
        });
        held.err().map(|why| (7, why))
    }
}

/// The group that the look chose. `ready` goes on with the admissions behind it.
pub(super) struct Group<'g, 'a> {
    pub(super) ready: &'g mut Vec<Admission>,
    pub(super) plans: &'g mut Vec<Tip>,
    pub(super) candidates: &'g mut Vec<Candidate<'a>>,
    pub(super) statuses: &'g mut Vec<(&'a LandAsk, (usize, usize), Judged)>,
    /// Who waits for the proofs of whom, as in the look.
    pub(super) reviews: &'g mut ReviewWait,
    pub(super) order: &'g [Admission],
    pub(super) queued: &'g [&'a LandAsk],
    /// Those of the look. Each read sets those that it judged by.
    pub(super) listed: &'g mut Listed,
}

/// What EVT has past the look, each place read once.
#[derive(Default)]
struct Tail {
    through: Option<u64>,
    events: Vec<Arc<Message>>,
}

/// One member as the short read found it.
#[derive(Default)]
struct Reread {
    /// The view with its news, where there is any.
    view: Option<View>,
    left: bool,
    /// Its head or its labels are not known now.
    unknown: bool,
}

/// Why a member leaves, and the line that says so.
type Why = (usize, anyhow::Error);

impl Group<'_, '_> {
    fn judged(&mut self, ask: &LandAsk) -> Result<&mut Judged> {
        let mut all = self.statuses.iter_mut();
        let own = all.find(|(of, _, _)| of.request == ask.request);
        Ok(&mut own.context("missing member status")?.2)
    }
}

impl Lander {
    /// `None`: nothing changed. Else the group is another one now, and can be empty. The place
    /// is that of the last news of a member that left, 0 without any. It is read again after
    /// each change, as judging takes its time too. Each turn takes a member away, so this ends.
    /// The future is made here, as a debug build would keep room for it in the deep stack
    /// of the forming.
    #[inline(never)]
    pub(super) fn recheck_group<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        group: Group<'f, 'a>,
    ) -> futures::future::BoxFuture<'f, Result<Option<u64>>> {
        Box::pin(self.recheck_all(lane, r, s, group))
    }

    async fn recheck_all(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        mut group: Group<'_, '_>,
    ) -> Result<Option<u64>> {
        let mut changed = None;
        let mut tail = Tail::default();
        let mut roots = BTreeSet::new();
        loop {
            self.keep_lease(&lane.repo, r, s).await?;
            let mut found = self.reread(lane, r, s, &mut group, &mut tail).await?;
            if !found.iter().any(|member| member.left) && roots.is_empty() {
                return Ok(changed);
            }
            let news = found.iter().filter(|member| member.left);
            let news = news.filter_map(|m| m.view.as_ref()?.events.last());
            let news = news.map(|m| m.place.seq).max();
            changed = changed.max(Some(news.unwrap_or(0)));
            let mut failures = self
                .exclude_dependants(lane, r, s, &mut group, &mut found, &mut roots)
                .await?;
            let Some(first) = found.iter().position(|member| member.left) else {
                let reviews = &*group.reviews;
                group
                    .ready
                    .retain(|m| !reviews.excluded.contains_key(&m.request));
                return Ok(changed);
            };
            let read = lane.mains.read(self.hub.as_ref(), &lane.repo, &self.mended);
            Box::pin(read).await?;
            lane.unread |= !lane.mains.whole();
            ensure!(!lane.unread, "train waits for the remaining merge events");

            let mut behind = group.ready.split_off(group.candidates.len());
            behind.retain(|m| !group.reviews.excluded.contains_key(&m.request));
            let members = group.candidates.split_off(first);
            group.ready.truncate(first);
            group.plans.truncate(first);
            lane.train.as_mut().expect("preview").cut(first);
            let current = group.listed.apply(s);
            let mut out = Vec::new();
            for (mut member, found) in members.into_iter().zip(found.into_iter().skip(first)) {
                let ask = member.ask;
                self.keep_lease(&lane.repo, r, s).await?;
                if let Some(view) = found.view {
                    member.view = view;
                }
                let failure = failures.remove(&ask.request);
                let stays = !found.left
                    && !self.carries(lane, &mut group, ask, &out).await?
                    && self
                        .readmit(lane, &current, &mut group, member, failure)
                        .await?;
                if !stays {
                    out.push(ask);
                    // A conflict with the prefix says nothing about it on published main.
                    let judged = group.judged(ask)?;
                    if !found.left
                        && !judged.prefix_conflict
                        && judged.standing.end().is_none()
                        && judged.standing.blocks_dependants(lane.flow_destination)
                    {
                        roots.insert(ask.request.clone());
                    }
                }
            }
            group.ready.extend(behind);
        }
    }

    /// Read on to the end of EVT, without the index that the intake keeps: that can be behind.
    async fn read_tail(
        &self,
        lane: &Lane,
        r: &Repo,
        s: &Settings,
        group: &Group<'_, '_>,
        tail: &mut Tail,
    ) -> Result<()> {
        let place = self.newest().await?;
        let looked = group.candidates.iter().map(|c| c.view.through).min();
        let from = tail.through.or(looked).unwrap_or(place);
        ensure!(place >= from, "train event history moved back");
        for seq in from + 1..=place {
            self.keep_lease(&lane.repo, r, s).await?;
            tail.events.push(Arc::new(self.attempt_event(seq).await?));
        }
        tail.through = Some(place);
        Ok(())
    }

    async fn reread(
        &self,
        lane: &Lane,
        r: &Repo,
        s: &Settings,
        group: &mut Group<'_, '_>,
        tail: &mut Tail,
    ) -> Result<Vec<Reread>> {
        let heads: BTreeMap<_, _> = {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let names: Vec<_> = group
                .candidates
                .iter()
                .map(|c| pull_ref(c.ask.pr))
                .collect();
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            let found = remote.ws.remote_refs_of(&remote.forge, &names).await?;
            found.into_iter().collect()
        };
        self.read_tail(lane, r, s, group, tail).await?;
        // Without a gate no label keeps one from starting.
        let untested = gate_free(group.candidates);
        // One list for all members. The caller compares it once more before it saves the group.
        let listed = Listed::of(&self.settings.for_repo(&lane.repo));
        let relisted = listed != *group.listed;
        group.listed.clone_from(&listed);
        let mut all = Vec::new();
        for i in 0..group.candidates.len() {
            let ask = group.candidates[i].ask;
            let standing = &group.judged(ask)?.standing;
            let (risk_at, heeds) = (standing.risk_at, standing.heeds(7));
            let waits = standing.waits.clone().filter(|_| !untested && !relisted);
            let looked = &group.candidates[i].view;
            let mut found = Reread {
                view: looked.with_news(&tail.events),
                ..Default::default()
            };
            // As the look does: a change that is over can have lost its pull ref too.
            let mut why = found.view.as_ref().and_then(|view| {
                let pull =
                    crate::history::task_through(&view.events, &ask.repo, ask.pr, view.through);
                over(ask, view, pull.visit_task()).map(|e| (1, e))
            });
            if why.is_none() {
                let head = heads.get(&pull_ref(ask.pr)).map(String::as_str);
                why = at_head(ask, head).err().map(|e| (1, e));
                found.unknown = why.is_some() && head.is_none();
            }
            // It needs no tests, and now the group has one behind it that does.
            if why.is_none() {
                why = waits.map(|why| (7, fails(7, why)));
            }
            if why.is_none() {
                // No answer of the hub is no evidence: the look fails then.
                let doc = risk::document(self.hub.as_ref(), &ask.repo, ask.pr).await?;
                let same = doc.as_ref().is_some_and(|d| Some(d.revision) == risk_at);
                if found.view.is_some() || !same || relisted {
                    let view = found.view.as_ref().unwrap_or(looked);
                    match current_labels(ask, &s.full(&ask.repo), view, doc.as_ref()) {
                        Ok(labels) => {
                            why = listed.held(&labels, untested).filter(|_| heeds);
                            if why.is_none() {
                                let waits = require_no_wait(&labels, &listed.wait)
                                    .err()
                                    .filter(|_| heeds)
                                    .map(|e| e.to_string());
                                group.judged(ask)?.standing.waits = waits;
                            }
                        }
                        // Nothing shows that it is not held, as in the look.
                        Err(e) => {
                            let told = told_labels(&view.events, &ask.repo, ask.pr);
                            let held = told.and_then(|labels| listed.held(&labels, untested));
                            why = held.filter(|_| heeds).or(Some((1, e)));
                            found.unknown = true;
                        }
                    }
                }
            }
            if let Some((item, why)) = why {
                tracing::info!(repo = %ask.repo, pr = ask.pr, %why, "left out of the train");
                let line = format!("left out of the train that formed just now: {why}");
                let judged = group.judged(ask)?;
                if let Some(view) = &found.view {
                    judged.through = judged.through.max(view.newest());
                }
                judged.standing.replace(item, why);
                judged.standing.replace(9, on(9, line));
                // It was of the change before, and a moved head leaves no event here.
                judged.standing.minimum = None;
                found.left = true;
            }
            all.push(found);
        }
        Ok(all)
    }

    /// Under landing rules a change that lacks a proof and has no gate of its own keeps out all
    /// that depend on it: by the head, by a path or by an earlier gate. So does one of which
    /// not all is known. The same rule as in the look, so that the next one finds the same
    /// group. `roots`: those found so while the last shorter group was judged.
    async fn exclude_dependants(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        group: &mut Group<'_, '_>,
        found: &mut [Reread],
        roots: &mut BTreeSet<String>,
    ) -> Result<review::PathFailures> {
        if !lane.flow_destination {
            roots.clear();
            return Ok(BTreeMap::new());
        }
        for (i, member) in found.iter().enumerate().filter(|(_, m)| m.left) {
            let ask = group.candidates[i].ask;
            let standing = &group.judged(ask)?.standing;
            // One that ends leaves the queue, and only its head can hold up another.
            if member.unknown || (standing.end().is_none() && standing.blocks_dependants(true)) {
                roots.insert(ask.request.clone());
            }
        }
        if roots.is_empty() {
            return Ok(BTreeMap::new());
        }
        for root in std::mem::take(roots) {
            group.reviews.hold_before_gate(&root);
        }
        let wait = &mut *group.reviews;
        let failures = self
            .extend_reviews(lane, r, s, group.order, wait, group.queued)
            .await?;
        // These have their reason already.
        let mut told = BTreeSet::new();
        for (c, member) in group.candidates.iter().zip(found) {
            if member.left {
                told.insert(c.ask.request.as_str());
            }
            member.left |= group.reviews.excluded.contains_key(&c.ask.request);
        }
        for (ask, _, judged) in &mut *group.statuses {
            if group.ready.iter().any(|m| m.request == ask.request)
                && group.reviews.excluded.contains_key(&ask.request)
                && !told.contains(ask.request.as_str())
            {
                judged.standing.replace(9, on(9, review::PREDECESSOR));
            }
        }
        Ok(failures)
    }

    /// Whether its head brings along one that is out. Under landing rules that one's own
    /// proofs come first, and the next look settles which of them it lacks.
    async fn carries(
        &self,
        lane: &Lane,
        group: &mut Group<'_, '_>,
        ask: &LandAsk,
        out: &[&LandAsk],
    ) -> Result<bool> {
        if !lane.flow_destination {
            return Ok(false);
        }
        let ws = &lane.remotes.as_ref().context("no Git remotes")?.ws;
        for other in out {
            if ws.is_ancestor(&other.head, &ask.head).await? {
                let why = format!("waiting for #{}, which left the train", other.pr);
                group.judged(ask)?.standing.replace(9, on(9, why));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Without the survey of the look, so that all is read now.
    #[inline(never)]
    fn judge_again<'f>(
        &'f self,
        lane: &'f mut Lane,
        s: &'f Settings,
        ask: &'f LandAsk,
        answered: &'f Asked,
        view: &'f View,
        path_failure: Option<(String, anyhow::Error)>,
    ) -> futures::future::BoxFuture<'f, Result<Judged>> {
        let pull = crate::history::task_through(&view.events, &ask.repo, ask.pr, view.through);
        let seen = (view, pull.visit_task());
        let work = self.judge(lane, s, ask, Ok(answered), seen, path_failure, None);
        Box::pin(crate::git::preview(work))
    }

    /// Judge it on the shorter prefix. The receiver is not asked again: its answer is of this
    /// look, and it refuses a later change at the push.
    async fn readmit<'a>(
        &self,
        lane: &mut Lane,
        s: &Settings,
        group: &mut Group<'_, 'a>,
        member: Candidate<'a>,
        path_failure: Option<(String, anyhow::Error)>,
    ) -> Result<bool> {
        let Candidate {
            ask,
            answered,
            view,
            ..
        } = member;
        let mut judged = self
            .judge_again(lane, s, ask, &answered, &view, path_failure)
            .await?;
        judged.batch = Some(lane.batch);
        judged.onward = judged.standing.minimum.is_some().then(|| view.onward());
        judged.standing.word = lane.words.get(&ask.request).cloned();
        let flow = judged.standing.flow.clone().filter(|f| f.mark.is_some());
        let eligible = judged.stands
            && judged.standing.join_gate()
            && (!lane.flow_destination || flow.is_some());
        let mut stays = false;
        if eligible {
            if let Some(first) = group.candidates.first() {
                ensure!(first.rows == judged.rows, "train gate settings changed");
            }
            let ws = &lane.remotes.as_ref().context("no Git remotes")?.ws;
            let train = lane.train.as_mut().expect("preview");
            match train
                .next_tip(ws, &judged, ask, group.candidates, group.plans)
                .await
            {
                Ok(Some(tip)) => {
                    let visit = answered.visit.clone();
                    let member = Candidate::new(ask, answered, view, &judged, false, flow.as_ref());
                    group.ready.push(train.admit(ask, visit, &mut judged)?);
                    group.candidates.push(member);
                    group.plans.push(tip);
                    stays = true;
                }
                Ok(None) => judged
                    .standing
                    .replace(9, on(9, "waiting for a separate landing before testing")),
                Err(e) if e.is::<Unmet>() => {
                    lane.passed_over.insert(ask.request.clone(), e.to_string());
                    judged.standing.replace(5, e);
                }
                Err(e) => return Err(e),
            }
        }
        *group.judged(ask)? = judged;
        Ok(stays)
    }
}

impl Train {
    /// Take the members from this one on out of the prefix.
    fn cut(&mut self, first: usize) {
        self.members.truncate(first);
        self.paths.truncate(first);
        self.member_paths.truncate(first);
    }
}

/// The labels of the pull request by this read of its risk document, if that is current.
fn current_labels(
    ask: &LandAsk,
    full: &str,
    view: &View,
    doc: Option<&hgl_ai_kit::Doc>,
) -> Result<Vec<String>> {
    let target = Target {
        repo: &ask.repo,
        issue: ask.task(),
        pr: ask.pr,
        head: &ask.head,
        main: "",
    };
    let originals = complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
    let (seen, _) = tier::bound(target, &originals)?;
    let read = risk::Read {
        events: &view.events,
        issues: &view.issues,
        seen: &seen,
    };
    let (_, labels) = risk::from_doc(doc, target, full, &read, None)?;
    Ok(labels.pr.current)
}

/// The labels in the last event of the forge that gives all of this pull request.
fn told_labels<M: std::borrow::Borrow<Message>>(
    events: &[M],
    repo: &str,
    pr: u64,
) -> Option<Vec<String>> {
    let of = |m: &&Message| {
        let about = m.env.about.as_ref();
        m.env.sender == "forge"
            && m.env.kind == "evt.forge.pr"
            && m.body["kind"] == "pull-request-labelled"
            && about.is_some_and(|a| a.repo.as_deref() == Some(repo) && a.pr == Some(pr))
    };
    let last = events
        .iter()
        .map(std::borrow::Borrow::borrow)
        .filter(of)
        .max_by_key(|m| m.place.seq)?;
    serde_json::from_value(last.body["names"].clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labelled(seq: u64, pr: u64, names: &[&str]) -> Result<Message> {
        let env = json!({"v":1,"id":format!("label-{seq}"),"kind":"evt.forge.pr",
            "sender":"forge","time":"20270101T025746Z","about":{"repo":"demo","pr":pr}});
        let event = json!({"env":env,
            "body":{"kind":"pull-request-labelled","names":names}});
        let place = Place::new(hub::EVENTS, seq);
        Message::decode(event.to_string().as_bytes(), place).map_err(anyhow::Error::msg)
    }

    #[test]
    fn the_last_event_of_the_pull_request_gives_its_labels() -> Result<()> {
        let mut events = vec![labelled(3, 1, &["hold"])?, labelled(2, 1, &["bug"])?];
        assert_eq!(told_labels(&events, "demo", 1).unwrap(), ["hold"]);
        assert_eq!(told_labels(&events, "demo", 2), None);
        assert_eq!(told_labels(&events, "other", 1), None);
        events.push(labelled(4, 1, &[])?);
        events.push(labelled(5, 2, &["hold"])?);
        assert_eq!(told_labels(&events, "demo", 1).unwrap(), [""; 0]);
        Ok(())
    }

    #[test]
    fn a_shorter_prefix_plans_the_next_member_on_what_is_left() -> Result<()> {
        let (mut train, _, gate) = formation::tests::gated(&["alpha", "bravo", "bravo"])?;
        train.cut(1);
        assert_eq!(train.members, gate.members[..1]);
        assert_eq!((train.paths.len(), train.member_paths.len()), (1, 1));
        let (ask, mut judged) = formation::tests::member(3, "bravo");
        let member = train.admit(&ask, "visit-3".into(), &mut judged)?;
        // The one that it shared its paths with is gone.
        assert_eq!(gate.members[2].overlaps, [2]);
        assert!(member.overlaps.is_empty());
        Ok(())
    }

    #[test]
    fn a_head_that_moved_or_is_gone_leaves() {
        let (ask, _) = formation::tests::member(1, "bravo");
        assert!(at_head(&ask, Some(&ask.head)).is_ok());
        let moved = at_head(&ask, Some(&"f".repeat(40))).unwrap_err();
        assert!(moved.downcast_ref::<Unmet>().is_some_and(Unmet::is_end));
        assert!(at_head(&ask, None).is_err());
    }
}
