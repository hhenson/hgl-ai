//! An outstanding train is one decision. The last queue entry owns the
//! push. The prefix is pinned alongside it, including each saved review.
use super::*;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct SavedTrain {
    pub attempt: attempt::Train,
    pub prefix: Vec<Reviewed>,
    /// Earlier and later PR of each pair that touched the same path.
    pub overlaps: Vec<[u64; 2]>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct Reviewed {
    pub ask: LandAsk,
    pub staged: Staged,
    pub review: Judgement,
}

impl SavedTrain {
    pub(super) fn validate(&self, record: &Record) -> Result<()> {
        let train = &self.attempt;
        attempt::Train::read(json!(train))?;
        ensure!(
            train.nonce == record.nonce
                && (train.receiver == record.primary || record.state != State::Dispatched)
                && record.over.is_none()
                && record.read.is_none()
                && record.unit.unit == crate::plan::REPOSITORY
                && record.proofs.len() == record.unit.platforms.len()
                && record.proofs.iter().all(|p| p.main.is_none())
                && record.staged.tree == train.land.tree
                && record.staged.merge == train.land.tip
                && self.prefix.len() + 1 == train.land.members.len(),
            "invalid saved train"
        );
        for m in &self.prefix {
            let a = &m.ask;
            ensure!(
                a.repo == record.ask.repo
                    && !a.under_way
                    && a.revision > 0
                    && hub::is_id(&a.request)
                    && a.issue.is_none_or(|i| i > 0 && i != a.pr)
                    && crate::git::full_head(&m.staged.tree)
                    && Record::valid_success(&m.review)
                    && m.review.revision == record.review.revision,
                "invalid saved train review"
            );
        }
        let mut requests = BTreeSet::new();
        let mut places = BTreeMap::new();
        let steps = self
            .prefix
            .iter()
            .map(|m| (&m.ask, &m.staged))
            .chain([(&record.ask, &record.staged)]);
        for (i, ((ask, staged), (base, member))) in steps.zip(train.steps()).enumerate() {
            ensure!(
                requests.insert(&ask.request)
                    && ask.pr == member.pr
                    && ask.head == member.head
                    && staged.main == base
                    && staged.pr == member.pr
                    && staged.head == member.head
                    && staged.merge == member.merge,
                "saved member differs from train mark"
            );
            places.insert(ask.pr, i);
        }
        ensure!(
            self.overlaps.iter().all(|[a, b]| {
                matches!((places.get(a), places.get(b)), (Some(i),Some(j)) if i < j)
            }),
            "unknown or out-of-order train overlap"
        );
        Ok(())
    }
}

impl Record {
    pub(super) fn prefix(&self) -> impl Iterator<Item = &Reviewed> {
        self.train.iter().flat_map(|t| &t.prefix)
    }

    pub(super) fn asks(&self) -> impl Iterator<Item = &LandAsk> {
        self.prefix().map(|m| &m.ask).chain([&self.ask])
    }

    /// Used also for a set-aside on a replacement primary. Never accept a
    /// prefix as evidence of a landing.
    pub(super) async fn on_primary(&self, remote: &Remotes) -> Result<bool> {
        let Some(saved) = &self.train else {
            return remote.on_primary(&self.staged).await;
        };
        let main = remote.required_main().await?;
        if !remote.ws.is_ancestor(&self.staged.merge, &main).await? {
            for member in self.prefix() {
                ensure!(
                    !remote.ws.is_ancestor(&member.staged.merge, &main).await?,
                    "only a prefix of the train is on main"
                );
            }
            return Ok(false);
        }
        remote.verify_train(&saved.attempt, &main).await?;
        for m in self.prefix() {
            ensure!(
                remote.ws.tree_of(&m.staged.merge).await? == m.staged.tree,
                "saved train tree differs from primary"
            );
        }
        Ok(true)
    }

    pub(super) async fn resolve(&self, remote: &Remotes) -> Result<bool> {
        let Some(saved) = &self.train else {
            return Ok(remote
                .resume(&self.staged, &self.mark, &self.primary)
                .await?
                .1);
        };
        // The same tip could have reached main independently. The mark
        // immediately after ours must agree with the entire saved attempt.
        let accepted = remote.fence_train(&self.mark, &saved.attempt).await?;
        ensure!(
            self.on_primary(remote).await? == accepted,
            "train mark and primary main disagree"
        );
        Ok(accepted)
    }
}
