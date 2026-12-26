//! Form a train without asking for work or authorizing a landing (#6010).
//! Only the integration tier selects this path.
use super::*;
use crate::journal::Admission;
use crate::landing::lander_identity;

#[derive(Default)]
pub(super) struct Train {
    members: Vec<Staged>,
    paths: Vec<BTreeSet<String>>,
}

impl Train {
    fn admit(&mut self, ask: &LandAsk, judged: &mut Judged) -> Result<Admission> {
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
        let tip = &self.members.last().expect("member").merge;
        let line = format!(
            "train member {} of {} on {}, tip {tip}",
            index + 1,
            self.members.len(),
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
        let mut lane = Lane::new(repo.to_owned());
        lane.train = Some(Train::default());
        let (again, trouble) = self.round(&mut lane).await?;
        ensure!(
            !again && trouble.is_none(),
            "train needs another look: {trouble:?}"
        );
        Ok(lane.train.expect("preview").members)
    }

    pub(super) async fn form_train(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        mut asks: Vec<(LandAsk, (usize, usize))>,
    ) -> Result<()> {
        let (lease, order) = {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            (journal.lease_token().to_owned(), journal.train().to_vec())
        };
        // Preserve first admission through restarts. Queue order breaks
        // ties between changes first found ready in this look.
        let places: BTreeMap<_, _> = order.iter().map(|m| &m.request).zip(0..).collect();
        asks.sort_by_key(|(ask, _)| places.get(&ask.request).copied().unwrap_or(usize::MAX));
        let mut ready = Vec::new();
        let mut statuses = Vec::new();
        for (ask, place) in &asks {
            self.keep_lease(&lane.repo, r, s).await?;
            self.same_evt().await?;
            let (_, _, mut judged) = self.look(lane, s, ask).await?;
            ensure!(!lane.unread, "train waits for the remaining merge events");
            judged.standing.word = lane.words.get(&ask.request).cloned();
            if judged.stands && judged.standing.only_gate_open() && judged.standing.end().is_none()
            {
                let train = lane.train.as_mut().expect("preview");
                ready.push(train.admit(ask, &mut judged)?);
            }
            statuses.push((ask, *place, judged));
        }

        let train = lane.train.as_ref().expect("preview");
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
                && journal.train() == order,
            "train queue changed"
        );
        journal.save_train(ready).await?;
        drop(slot);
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
