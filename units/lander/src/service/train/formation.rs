//! Select the longest compatible prefix. Only a root plan can depend on
//! the other members' triggers. Bind the rest once the prefix is known.
use super::*;

#[cfg(test)]
mod tests;

pub(super) struct Tip {
    pub(super) ask: LandAsk,
    pub(super) staged: Staged,
    pub(super) root: Option<(Change, u64)>,
    // Empty for unit trains. Their platforms belong to the admissions.
    pub(super) platforms: Vec<String>,
}

impl Train {
    /// Once the first member of the suffix is admitted, later members
    /// cannot join the active prefix, even if they would fit its plan.
    pub(super) fn include(
        &self,
        units: bool,
        admitted: usize,
        planned: usize,
        eligible: bool,
    ) -> Result<bool> {
        ensure!(
            !units || (!self.live && !self.dispatch),
            "unit train dispatch disabled"
        );
        ensure!(!self.plan_only || units, "expected a repository with units");
        Ok(self.gate && admitted == planned && eligible)
    }

    pub(super) async fn plan(
        &self,
        ws: &GitWorkspace,
        judged: &Judged,
        ask: &LandAsk,
        previous: Option<&Tip>,
    ) -> Result<Tip> {
        let mut tip = Tip::new(judged, ask)?;
        let staged = &tip.staged;
        let root = judged.targets[0].unit == plan::REPOSITORY
            || previous.is_some_and(|p| p.root.is_some());
        if root {
            let compared =
                crate::evidence::carry::files(ws, &staged.main, &staged.merge, false).await?;
            let file = plan::tests_file(&ask.repo, plan::REPOSITORY, staged);
            let tests = ws
                .texts(&[file])
                .await?
                .pop()
                .flatten()
                .context("missing tests.toml at train tip")?;
            let change = if plan::whole(&judged.rows) {
                let paths = &judged
                    .change
                    .as_ref()
                    .context("missing member paths")?
                    .paths;
                Change::union(&tests, &self.paths, paths, &compared)?
            } else {
                let next = judged
                    .member_paths
                    .as_ref()
                    .context("missing train paths")?;
                Change::unit_train(&tests, &self.member_paths, next, &compared)?
            };
            tip.root = Some((change, plan::recipe_rev(tests.as_bytes())));
        }
        Ok(tip)
    }
}

impl Tip {
    fn new(judged: &Judged, ask: &LandAsk) -> Result<Self> {
        let primary = judged.targets.first().context("missing train target")?;
        let whole = plan::whole(&judged.rows);
        ensure!(
            !whole || (primary.unit == plan::REPOSITORY && judged.targets.len() == 1),
            "unexpected repository targets"
        );
        let mut staged = judged.staged.clone().context("missing train merge")?;
        staged.main = judged.main.clone().context("missing published main")?;
        staged.head = staged.merge.clone();
        let mut ask = ask.clone();
        ask.head = staged.merge.clone();
        Ok(Tip {
            ask,
            staged,
            root: None,
            platforms: if whole {
                primary.platforms.clone()
            } else {
                Vec::new()
            },
        })
    }

    /// `read` gets a bounded group of files at a time. Together the plans of a train can
    /// exceed what one batch may hold, though each member's own read fits.
    pub(super) async fn unit_plan(
        &self,
        gate: &TrainGate,
        read: impl AsyncFn(&[String]) -> Result<Vec<Option<String>>>,
    ) -> Result<(Vec<GateUnit>, Vec<(u64, Draft)>)> {
        let targets = gate.targets()?;
        let files: Vec<_> = targets
            .iter()
            .map(|t| plan::tests_file(&self.ask.repo, &t.unit, &self.staged))
            .collect();
        let mut revisions = Vec::new();
        for group in files.chunks(crate::git::SURE_BATCH) {
            let texts = read(group).await?;
            ensure!(texts.len() == group.len(), "incomplete train tests");
            for text in texts {
                revisions.push(text.map(|text| plan::recipe_rev(text.as_bytes())));
            }
        }
        let mut ask = self.ask.clone();
        let tip = gate.tip();
        ensure!(
            gate.unit_train()
                && self.staged.main == gate.members[0].staged.main
                && ask.pr == tip.pr
                && ask.head == tip.merge
                && self.staged.merge == tip.merge
                && self.staged.tree == tip.tree
                && targets.len() == revisions.len(),
            "unit gate differs from staged plan"
        );
        ask.request = gate.request()?;
        let after = gate.after();
        let mut planned = Vec::new();
        for (target, revision) in targets.iter().zip(revisions) {
            let revision =
                revision.with_context(|| format!("missing train tests for {}", target.unit))?;
            if target.unit == plan::REPOSITORY {
                ensure!(
                    self.root.as_ref().is_some_and(|(_, r)| *r == revision),
                    "root plan changed"
                );
            }
            for platform in &target.platforms {
                let draft = plan::builder_request(
                    &ask,
                    // The members can be of tasks in several lives.
                    (after, None),
                    &self.staged.main,
                    &target.unit,
                    platform,
                    "",
                    true,
                )?;
                planned.push((revision, draft));
            }
        }
        Ok((targets, planned))
    }
}
