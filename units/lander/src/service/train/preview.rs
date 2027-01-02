use super::*;

impl Lander {
    /// Run exactly one service round with live admission and scripted peers.
    #[cfg(feature = "integration")]
    pub async fn exercise_round(&self, repo: &str) -> Result<()> {
        let mut lane = Lane::new(repo.to_owned());
        let (_, trouble) = Box::pin(self.round(&mut lane)).await?;
        ensure!(trouble.is_none(), "train round failed: {trouble:?}");
        Ok(())
    }

    /// Run one look in an isolated workspace without dispatch.
    #[cfg(feature = "integration")]
    pub async fn preview_train(&self, repo: &str) -> Result<Vec<Staged>> {
        Ok(self
            .preview(repo, Train::default())
            .await?
            .members
            .into_iter()
            .map(|m| m.staged)
            .collect())
    }

    /// Exercise the real gate against scripted peers. No main update.
    #[cfg(feature = "integration")]
    pub async fn preview_train_gate(&self, repo: &str) -> Result<(Vec<Staged>, bool)> {
        let train = self
            .preview(
                repo,
                Train {
                    gate: true,
                    ..Train::default()
                },
            )
            .await?;
        Ok((
            train.members.into_iter().map(|m| m.staged).collect(),
            train.passed,
        ))
    }

    /// The test revision and initial request of every pair. Sends no gate and lands no
    /// train. It is a whole look all the same: it can move the mark and the ahead fence,
    /// save the journal and publish statuses, so give it isolated peers.
    #[cfg(feature = "integration")]
    pub async fn preview_unit_plan(&self, repo: &str) -> Result<Vec<(u64, Draft)>> {
        Ok(self
            .preview(
                repo,
                Train {
                    gate: true,
                    plan_only: true,
                    ..Train::default()
                },
            )
            .await?
            .planned
            .into_iter()
            .map(|pair| (pair.revision, pair.draft))
            .collect())
    }

    /// The EVT places of the build and the verdict of each pair, once the whole unit gate
    /// passed. It writes what [Self::preview_unit_plan] does.
    #[cfg(feature = "integration")]
    pub async fn preview_unit_proof(&self, repo: &str) -> Result<Option<Vec<(u64, u64)>>> {
        let train = Train {
            gate: true,
            plan_only: true,
            ..Train::default()
        };
        let train = self.preview(repo, train).await?;
        let places = train.proofs.iter().map(|p| (p.build, p.verdict)).collect();
        Ok(train.passed.then_some(places))
    }

    #[cfg(feature = "integration")]
    pub async fn exercise_train(&self, repo: &str) -> Result<bool> {
        Ok(self
            .preview(
                repo,
                Train {
                    gate: true,
                    dispatch: true,
                    ..Train::default()
                },
            )
            .await?
            .passed)
    }

    #[cfg(feature = "integration")]
    pub(super) async fn preview(&self, repo: &str, train: Train) -> Result<Train> {
        let mut lane = Lane::new(repo.to_owned());
        lane.train = Some(train);
        let (again, trouble) = Box::pin(self.round(&mut lane)).await?;
        ensure!(
            !again && trouble.is_none(),
            "train needs another look: {trouble:?}"
        );
        Ok(lane.train.expect("preview"))
    }
}
