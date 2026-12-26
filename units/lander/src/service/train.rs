//! Form a train and optionally exercise a one-unit gate without landing (#6010).
//! Only the integration tier selects this path.
use super::*;
use crate::journal::{Admission, TrainGate};
use crate::landing::lander_identity;
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(super) struct Train {
    members: Vec<Staged>,
    paths: Vec<BTreeSet<String>>,
    gate: bool,
    active: usize,
    passed: bool,
}

impl Train {
    fn admit(&mut self, ask: &LandAsk, visit: String, judged: &mut Judged) -> Result<Admission> {
        let staged = judged.staged.take().context("missing train merge")?;
        let paths = judged.change.take().context("missing member paths")?.paths;
        let overlaps = self
            .members
            .iter()
            .zip(&self.paths)
            .filter(|(_, other)| !other.is_disjoint(&paths))
            .map(|(m, _)| m.pr)
            .collect();
        self.paths.push(paths);
        self.members.push(staged.clone());
        Ok(Admission {
            request: ask.request.clone(),
            visit,
            after: judged.after,
            staged,
            overlaps,
        })
    }

    /// Judge against the previous merge. Every fetch and ref check must
    /// still see the same published main.
    pub(super) async fn stage(
        &self,
        ws: &GitWorkspace,
        main: &str,
        ask: &LandAsk,
    ) -> Result<Staged> {
        if let Some(first) = self.members.first() {
            ensure!(first.main == main, "main moved during train formation");
        }
        let pr = ask.pr;
        let head = &ask.head;
        let parent = self.members.last().map_or(main, |m| &m.merge);
        if ws.is_ancestor(head, parent).await? {
            return Err(on(6, "head already included in the train or main"));
        }
        let Some(tree) = ws.batch_tree(parent, head).await? else {
            // Only a conflict needs to replay the prefixes. A conflict on
            // main itself must never be charged to the first member.
            if !self.members.is_empty() && ws.batch_tree(main, head).await?.is_some() {
                for member in &self.members {
                    if ws.batch_tree(&member.merge, head).await?.is_none() {
                        return Err(on(6, format!("conflicts with #{} in the train", member.pr)));
                    }
                }
            }
            return Err(on(6, "the head conflicts with main"));
        };
        // Rebuilding the same prefix after a restart gives the same commit.
        let message = format!("Batch: merge #{pr} at {head}\n");
        let merge = ws
            .commit_tree(
                &tree,
                &[parent, head],
                &message,
                &lander_identity(),
                Time::UNIX_EPOCH,
            )
            .await?;
        Ok(Staged {
            pr,
            main: parent.to_owned(),
            head: head.clone(),
            tree,
            merge,
        })
    }

    fn describe(&self, pr: u64, judged: &mut Judged) {
        let standing = &mut judged.standing;
        let Some(index) = self.members.iter().position(|m| m.pr == pr) else {
            let reason = match &judged.staged {
                Some(m) => format!("waiting to join the train on {}", m.main),
                None => "waiting to join the train".to_owned(),
            };
            standing.take::<()>(9, Err(on(9, reason)));
            return;
        };
        let member = &self.members[index];
        let (name, start, end) = if self.active == 0 {
            ("train", 0, self.members.len())
        } else if index < self.active {
            ("train", 0, self.active)
        } else {
            ("next train", self.active, self.members.len())
        };
        let tip = &self.members[end - 1].merge;
        if self.active > 0 {
            let why = if index >= self.active {
                "waiting for the preceding train to land"
            } else if self.passed {
                "train gate passed, landing disabled in preview"
            } else {
                "waiting for the train gate"
            };
            standing.replace(5, on(5, why));
        }
        let line = format!(
            "{name} member {} of {} on {}, tip {tip}",
            index + 1 - start,
            end - start,
            member.main
        );
        standing.take(9, Ok(()));
        standing.says(9, &line);
    }
}

impl Lander {
    /// Run one look in an isolated workspace. No configuration, command
    /// or ordinary service loop enables the preview.
    #[cfg(feature = "integration")]
    pub async fn preview_train(&self, repo: &str) -> Result<Vec<Staged>> {
        Ok(self.preview(repo, false).await?.members)
    }

    /// Exercise the real gate against scripted peers. No main update.
    #[cfg(feature = "integration")]
    pub async fn preview_train_gate(&self, repo: &str) -> Result<(Vec<Staged>, bool)> {
        let train = self.preview(repo, true).await?;
        Ok((train.members, train.passed))
    }

    #[cfg(feature = "integration")]
    async fn preview(&self, repo: &str, gate: bool) -> Result<Train> {
        let mut lane = Lane::new(repo.to_owned());
        lane.train = Some(Train {
            gate,
            ..Train::default()
        });
        let (again, trouble) = self.round(&mut lane).await?;
        ensure!(
            !again && trouble.is_none(),
            "train needs another look: {trouble:?}"
        );
        Ok(lane.train.expect("preview"))
    }

    pub(super) async fn form_train(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        mut asks: Vec<(LandAsk, (usize, usize))>,
    ) -> Result<()> {
        let (lease, order, active) = {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            (
                journal.lease_token().to_owned(),
                journal.train().to_vec(),
                journal.train_gate().cloned(),
            )
        };
        let mut plan = None;
        let limit = active.as_ref().map_or(usize::MAX, |a| a.members.len());
        // Preserve first admission through restarts. Queue order breaks
        // ties between changes first found ready in this look.
        let places: BTreeMap<_, _> = order.iter().map(|m| &m.request).zip(0..).collect();
        asks.sort_by_key(|(ask, _)| places.get(&ask.request).copied().unwrap_or(usize::MAX));
        let mut ready = Vec::new();
        let mut statuses = Vec::new();
        for (ask, place) in &asks {
            self.keep_lease(&lane.repo, r, s).await?;
            self.same_evt().await?;
            let (asked, view, mut judged) = self.look(lane, s, ask).await?;
            ensure!(!lane.unread, "train waits for the remaining merge events");
            if judged.stands && judged.standing.only_gate_open() && judged.standing.end().is_none()
            {
                let train = lane.train.as_mut().expect("preview");
                let visit = asked.map_err(anyhow::Error::msg)?.visit;
                if train.gate && ready.len() < limit {
                    let remote = lane.remotes.as_ref().context("no Git remotes")?;
                    match train.plan(&remote.ws, &judged, ask, view).await {
                        Ok(next) => {
                            plan = Some(next);
                            ready.push(train.admit(ask, visit, &mut judged)?);
                        }
                        Err(e) if e.is::<Unmet>() => judged.standing.replace(5, e),
                        Err(e) => return Err(e),
                    }
                } else {
                    ready.push(train.admit(ask, visit, &mut judged)?);
                }
            } else if let Some(member) = &judged.staged
                && Some(&member.main) != judged.main.as_ref()
                && let Some(reason) = judged.standing.review_wait()
            {
                // Only a real gap on published main should solicit a review.
                // Line 9 explains why it could not join this prefix.
                let wait = format!("waiting to join the train on {}: {reason}", member.main);
                let prefix = lane.train.replace(Train::default());
                let standalone = self.look(lane, s, ask).await;
                lane.train = prefix;
                let (_, _, mut alone) = standalone?;
                ensure!(
                    !lane.unread && alone.main == judged.main,
                    "train base changed"
                );
                alone.standing.replace(9, on(9, wait));
                judged = alone;
            }
            judged.standing.word = lane.words.get(&ask.request).cloned();
            statuses.push((ask, *place, judged));
        }

        let train = lane.train.as_mut().expect("preview");
        let gate = plan.as_ref().map(|plan| TrainGate {
            members: ready.iter().take(limit).cloned().collect(),
            platforms: plan.platforms.clone(),
        });
        ensure!(
            active.is_none() || active == gate,
            "the running train needs settlement"
        );
        if let Some(gate) = &gate {
            train.active = gate.members.len();
        }
        if let Some(first) = train.members.first() {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            ensure!(
                remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(&first.main),
                "main moved during train formation"
            );
        }
        // A drop, replacement or lease change while judging invalidates
        // the whole snapshot. Never publish a partial order.
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
        journal.refresh().await?;
        let queue = journal.queue().asks();
        ensure!(
            journal.lease_token() == lease
                && queue.len() == asks.len()
                && asks.iter().all(|(a, (i, _))| queue.get(i - 1) == Some(a))
                && journal.train() == order
                && journal.train_gate() == active.as_ref(),
            "train queue changed"
        );
        journal.save_train(ready, gate.clone()).await?;
        drop(slot);
        if let (Some(plan), Some(gate)) = (plan, gate) {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            train.passed = self
                .train_gate(s, r, remote, &gate, plan, &lane.asked)
                .await?;
        }
        for (ask, place, mut judged) in statuses {
            train.describe(ask.pr, &mut judged);
            let body = judged.status(ask, place)?;
            if lane.told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
        }
        Ok(())
    }
}

/// A single repository target. The PR routes the job but the head of the
/// gate is the proposed tip and every comparison starts on published main.
struct Tip {
    ask: LandAsk,
    staged: Staged,
    view: View,
    change: Change,
    recipe: u64,
    platforms: Vec<String>,
}

impl Train {
    async fn plan(
        &self,
        ws: &GitWorkspace,
        judged: &Judged,
        ask: &LandAsk,
        view: View,
    ) -> Result<Tip> {
        let [target] = judged.targets.as_slice() else {
            return Err(on(5, "train gates need multi-unit support"));
        };
        if !plan::whole(&judged.rows) || target.unit != plan::REPOSITORY {
            return Err(on(5, "train gates need multi-unit support"));
        }
        let paths = &judged
            .change
            .as_ref()
            .context("missing member paths")?
            .paths;
        let union = self
            .paths
            .iter()
            .chain([paths])
            .flatten()
            .cloned()
            .collect();
        let mut staged = judged.staged.clone().context("missing train merge")?;
        staged.main = judged.main.clone().context("missing published main")?;
        staged.head = staged.merge.clone();
        let compared =
            crate::evidence::carry::files(ws, &staged.main, &staged.merge, false).await?;
        let file = plan::tests_file(&ask.repo, &target.unit, &staged);
        let tests = ws
            .texts(&[file])
            .await?
            .pop()
            .flatten()
            .context("missing tests.toml at train tip")?;
        let change = Change::union(&tests, &union, &compared)?;
        Ok(Tip {
            ask: ask.clone(),
            staged,
            view,
            change,
            recipe: plan::recipe_rev(tests.as_bytes()),
            platforms: target.platforms.clone(),
        })
    }
}

impl Lander {
    async fn train_gate(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        active: &TrainGate,
        mut tip: Tip,
        asked: &plan::Asked,
    ) -> Result<bool> {
        let originals =
            complete_originals(&tip.view.events, &tip.view.passed).map_err(anyhow::Error::msg)?;
        let after = active
            .members
            .iter()
            .map(|m| m.after)
            .max()
            .context("empty train")?;
        // The stable request includes *all* visits, merges and platforms.
        tip.ask.request = format!("train-{:x}", Sha256::digest(serde_json::to_vec(active)?));
        tip.ask.head = tip.staged.merge.clone();
        let change = tip.change.for_train(plan::ask_tag(&tip.ask, after));
        let gate = plan::Gate {
            ask: &tip.ask,
            staged: &tip.staged,
            unit: plan::REPOSITORY,
            test_recipe: tip.recipe,
            change: Some(&change),
            originals: &originals,
            after,
            asked,
            past: None,
            recorded: None,
        };
        let mut requests = Vec::new();
        let mut passed = true;
        ensure!(!active.platforms.is_empty(), "no train platforms");
        for platform in &active.platforms {
            match gate.state(self.hub.as_ref(), platform).await? {
                State::Pass(_) => continue,
                State::Open(draft) | State::Unheard(draft) => requests.push(*draft),
                State::Held(_) | State::Building(_) | State::Testing(_) => {}
            }
            passed = false;
        }
        if requests.is_empty() {
            return Ok(passed);
        }
        let head = &tip.ask.head;
        let name = crate::landing::ahead_ref(head);
        match remote.ws.remote_ref(&remote.forge, &name).await? {
            Some(at) => ensure!(at == *head, "unexpected train ref"),
            None => remote.keep_ahead(head).await?,
        }
        ensure!(
            remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(&tip.staged.main),
            "main moved before train gate"
        );
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &tip.ask.repo, &s.figures).await?;
        journal.refresh().await?;
        ensure!(
            journal.train_gate() == Some(active) && journal.train().starts_with(&active.members),
            "train changed before its gate"
        );
        drop(slot);
        let until = hgl_ai_kit::clock::whole_second_up(self.now() + seconds(s.figures.ask_seconds));
        for answer in join_all(
            requests
                .into_iter()
                .map(|request| self.send(s, request, until)),
        )
        .await
        {
            let (_, told) = answer?;
            ensure!(
                matches!(told, Told::Accepted),
                "train gate was not accepted: {told:?}"
            );
        }
        Ok(false)
    }
}
