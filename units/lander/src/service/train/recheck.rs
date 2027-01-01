//! A look over the queue can take minutes. Right before a group is saved, read the head, the
//! hold and the open state of each member once more (#7897). One that changed is left out, and
//! only those behind it are judged again, on the evidence of this read.
use super::*;
use crate::{journal::require_unheld, tier};

/// The group that the look chose. `ready` goes on with the admissions behind it.
pub(super) struct Group<'g, 'a> {
    pub(super) ready: &'g mut Vec<Admission>,
    pub(super) plans: &'g mut Vec<Tip>,
    pub(super) candidates: &'g mut Vec<Candidate<'a>>,
    pub(super) statuses: &'g mut Vec<(&'a LandAsk, (usize, usize), Judged)>,
}

/// One member as the short read found it.
struct Reread {
    view: View,
    task: Option<u64>,
    left: bool,
}

impl Group<'_, '_> {
    fn judged(&mut self, ask: &LandAsk) -> Result<&mut Judged> {
        let mut all = self.statuses.iter_mut();
        let own = all.find(|(of, _, _)| of.request == ask.request);
        Ok(&mut own.context("missing member status")?.2)
    }
}

impl Lander {
    /// `true`: the group is another one now, and can be empty. It is read again after each
    /// change, as judging takes its time too. Each turn takes a member away, so this ends.
    /// The future is made here, as a debug build would keep room for it in the deep stack
    /// of the forming.
    #[inline(never)]
    pub(super) fn recheck_group<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        group: Group<'f, 'a>,
    ) -> futures::future::LocalBoxFuture<'f, Result<bool>> {
        Box::pin(self.recheck_all(lane, r, s, group))
    }

    async fn recheck_all(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        mut group: Group<'_, '_>,
    ) -> Result<bool> {
        let mut changed = false;
        loop {
            self.keep_lease(&lane.repo, r, s).await?;
            let found = self.reread(lane, s, &mut group).await?;
            ensure!(!lane.unread, "train waits for the remaining merge events");
            let Some(first) = found.iter().position(|member| member.left) else {
                return Ok(changed);
            };
            changed = true;
            let behind = group.ready.split_off(group.candidates.len());
            let tail = group.candidates.split_off(first);
            group.ready.truncate(first);
            group.plans.truncate(first);
            lane.train.as_mut().expect("preview").cut(first);
            let mut out = Vec::new();
            for (member, found) in tail.into_iter().zip(found.into_iter().skip(first)) {
                let ask = member.ask;
                self.keep_lease(&lane.repo, r, s).await?;
                let stays = !found.left
                    && !self.carries(lane, &mut group, ask, &out).await?
                    && self.readmit(lane, s, &mut group, member, found).await?;
                if !stays {
                    out.push(ask);
                }
            }
            group.ready.extend(behind);
        }
    }

    /// One question to the forge for all heads. The rest is on the hub.
    async fn reread(
        &self,
        lane: &mut Lane,
        s: &Settings,
        group: &mut Group<'_, '_>,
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
        let members: Vec<_> = group
            .candidates
            .iter()
            .map(|c| (c.ask, c.answered.moved.is_some()))
            .collect();
        let mut all = Vec::new();
        for (ask, timed) in members {
            let full = s.full(&ask.repo);
            let (issues, _) = risk::issues(self.hub.as_ref(), &ask.repo, &full, ask.pr).await?;
            let (view, task) = self.read_change(lane, s, ask, issues, timed).await?;
            let judged = group.judged(ask)?;
            let head = heads.get(&pull_ref(ask.pr)).map(String::as_str);
            let why = match at_head(ask, head).err().or_else(|| over(ask, &view, task)) {
                Some(why) => Some((1, why)),
                None if judged.standing.heeds(7) => {
                    self.held(ask, &full, &view).await.map(|why| (7, why))
                }
                None => None,
            };
            let left = why.is_some();
            if let Some((item, why)) = why {
                tracing::info!(repo = %ask.repo, pr = ask.pr, %why, "left out of the train");
                let line = format!("left out of the train that formed just now: {why}");
                judged.standing.replace(item, why);
                judged.standing.replace(9, on(9, line));
            }
            all.push(Reread { view, task, left });
        }
        Ok(all)
    }

    /// Why a label holds it now. While the forge reads the risk again its document gives no
    /// labels. Then the last event that names them counts, and without one nothing is new.
    async fn held(&self, ask: &LandAsk, full: &str, view: &View) -> Option<anyhow::Error> {
        let holds = self.settings.for_repo(&ask.repo).hold_labels;
        if holds.is_empty() {
            return None;
        }
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: "",
        };
        let document = async {
            let originals =
                complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
            let (seen, _) = tier::bound(target, &originals)?;
            let read = risk::Read {
                events: &view.events,
                issues: &view.issues,
                seen: &seen,
            };
            let (_, labels) = risk::labels(self.hub.as_ref(), target, full, &read, None).await?;
            anyhow::Ok(labels.pr.current)
        };
        let labels = match document.await {
            Ok(labels) => labels,
            Err(_) => told_labels(&view.events, &ask.repo, ask.pr)?,
        };
        require_unheld(&labels, &holds).err()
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

    /// Judge it on the shorter prefix. The receiver is not asked again: its answer is of this
    /// look, and it refuses a later change at the push.
    async fn readmit<'a>(
        &self,
        lane: &mut Lane,
        s: &Settings,
        group: &mut Group<'_, 'a>,
        member: Candidate<'a>,
        Reread { view, task, .. }: Reread,
    ) -> Result<bool> {
        let Candidate { ask, answered, .. } = member;
        let mut judged =
            Box::pin(self.judge(lane, s, ask, Ok(&answered), (&view, task), None)).await?;
        judged.batch = Some(lane.batch);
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

/// The labels in the last event of the forge that gives all of this pull request.
fn told_labels(events: &[Message], repo: &str, pr: u64) -> Option<Vec<String>> {
    let of = |m: &&Message| {
        let about = m.env.about.as_ref();
        m.env.sender == "forge"
            && m.env.kind == "evt.forge.pr"
            && m.body["kind"] == "pull-request-labelled"
            && about.is_some_and(|a| a.repo.as_deref() == Some(repo) && a.pr == Some(pr))
    };
    let last = events.iter().filter(of).max_by_key(|m| m.place.seq)?;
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
