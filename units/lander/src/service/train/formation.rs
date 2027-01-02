//! Select the longest prefix compatible with published plans and root
//! triggers. Bind the gate once the prefix is known.
use super::*;

#[cfg(test)]
pub(super) mod tests;

#[derive(Clone)]
pub(super) struct UnitPair {
    pub(super) unit: String,
    pub(super) platform: String,
    pub(super) revision: u64,
    #[cfg(any(test, feature = "integration"))]
    pub(super) draft: Draft,
}

pub(super) struct Tip {
    pub(super) ask: LandAsk,
    pub(super) staged: Staged,
    pub(super) root: Option<(Change, u64)>,
    // Empty for unit trains. Their platforms belong to the admissions.
    pub(super) platforms: Vec<String>,
    /// No tests can be planned on this prefix, so it lands before tested work.
    pub(super) untestable: bool,
}

pub(super) trait Plans {
    async fn read(&self, files: &[String]) -> Result<Vec<Option<String>>>;
}

impl Plans for &GitWorkspace {
    async fn read(&self, files: &[String]) -> Result<Vec<Option<String>>> {
        self.texts(files).await
    }
}

#[cfg(test)]
impl<F: AsyncFn(&[String]) -> Result<Vec<Option<String>>>> Plans for F {
    async fn read(&self, files: &[String]) -> Result<Vec<Option<String>>> {
        self(files).await
    }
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
        ensure!(!self.plan_only || units, "expected a repository with units");
        Ok(self.gate && admitted == planned && eligible)
    }

    /// Builder and Forge read reviewed plans on published main. A later
    /// member cannot use a plan changed in this prefix, or treat a unit
    /// created here as established. Leave file validation to Builder.
    async fn compatible_tip(
        &self,
        judged: &Judged,
        ask: &LandAsk,
        inventory: impl AsyncFnOnce(&str) -> Result<BTreeSet<String>>,
    ) -> Result<Tip> {
        let tip = Tip::new(judged, ask)?;
        if self.member_paths.is_empty() {
            return Ok(tip);
        }
        let changed = |dir: String| {
            self.member_paths.iter().any(|member| {
                member
                    .merged
                    .range::<String, _>(&dir..)
                    .next()
                    .is_some_and(|path| path.starts_with(&dir))
            })
        };
        let mut candidates = Vec::new();
        for target in &judged.targets {
            let unit = target.unit.as_str();
            let plan_changed = || changed(format!("units/builder/plans/{}/{unit}/", ask.repo));
            if plan::is_area(unit) && plan_changed() {
                return Err(on(5, format!("waiting for the reviewed plan of {unit}")));
            }
            // Even without a reviewed plan, the build recipe comes from
            // published main. This also applies to units in a kit gate.
            if plan::is_unit(unit)
                && (changed(format!("units/{unit}/"))
                    || changed(format!("libs/{unit}/"))
                    || plan_changed())
            {
                candidates.push(unit);
            }
        }
        if !candidates.is_empty() {
            let published = inventory(&tip.staged.main).await?;
            if let Some(unit) = candidates.into_iter().find(|u| !published.contains(*u)) {
                return Err(on(5, format!("waiting for {unit} or its plan on main")));
            }
        }
        Ok(tip)
    }

    pub(super) async fn plan(
        &self,
        ws: &GitWorkspace,
        judged: &Judged,
        ask: &LandAsk,
        previous_root: bool,
    ) -> Result<Tip> {
        let mut tip = self
            .compatible_tip(judged, ask, async |main| {
                let mut published: BTreeSet<String> = ws
                    .unit_manifests(main, "units/ in published main", &[])
                    .await?
                    .into_keys()
                    .collect();
                published.extend(
                    ws.lib_manifests(main, "libs/ in published main", &[])
                        .await?
                        .into_keys(),
                );
                Ok(published)
            })
            .await?;
        let staged = &tip.staged;
        let root = judged.targets[0].unit == plan::REPOSITORY || previous_root;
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
            let next = judged
                .member_paths
                .as_ref()
                .context("missing train paths")?;
            let change = if plan::whole(&judged.rows) {
                Change::union(&tests, &self.member_paths, next, &compared)?
            } else {
                Change::unit_train(&tests, &self.member_paths, next, &compared)?
            };
            tip.root = Some((change, plan::recipe_rev(tests.as_bytes())));
        }
        Ok(tip)
    }

    /// `plan`, its future made out of the deep stack of the forming.
    #[inline(never)]
    pub(super) fn next_plan<'f>(
        &'f self,
        ws: &'f GitWorkspace,
        judged: &'f Judged,
        ask: &'f LandAsk,
        previous_root: bool,
    ) -> futures::future::BoxFuture<'f, Result<Tip>> {
        Box::pin(crate::git::preview(self.plan(
            ws,
            judged,
            ask,
            previous_root,
        )))
    }

    /// The plan with this ask behind `candidates`, whose plans are `plans`. `None`: it waits
    /// until they have landed.
    ///
    /// Isolation can probe any prefix, even one whose own members omitted testing. If a
    /// prefix has no usable plan, land it separately before admitting tested work.
    /// The future is made here, out of the deep stack of the forming.
    #[inline(never)]
    pub(super) fn next_tip<'f>(
        &'f self,
        ws: &'f GitWorkspace,
        judged: &'f Judged,
        ask: &'f LandAsk,
        candidates: &'f [Candidate<'_>],
        plans: &'f [Tip],
    ) -> futures::future::BoxFuture<'f, Result<Option<Tip>>> {
        let work = self.planned_tip(ws, judged, ask, candidates, plans);
        Box::pin(crate::git::preview(work))
    }

    async fn planned_tip(
        &self,
        ws: &GitWorkspace,
        judged: &Judged,
        ask: &LandAsk,
        candidates: &[Candidate<'_>],
        plans: &[Tip],
    ) -> Result<Option<Tip>> {
        let skip = judged.omits_gate(candidates);
        let untestable =
            plans.iter().any(|tip| tip.untestable) || judged.targets[0].platforms.is_empty();
        let without = || {
            let mut tip = Tip::new(judged, ask)?;
            tip.untestable = true;
            Ok(Some(tip))
        };
        if untestable {
            return if skip { without() } else { Ok(None) };
        }
        let previous_root = candidates.iter().any(|c| c.unit == plan::REPOSITORY);
        match self.plan(ws, judged, ask, previous_root).await {
            Err(_) if skip => without(),
            other => other.map(Some),
        }
    }
}

impl Judged {
    /// Neither this ask nor one of those before it needs tests.
    pub(super) fn omits_gate(&self, candidates: &[Candidate<'_>]) -> bool {
        let own = self.standing.flow.as_ref().filter(|f| f.mark.is_some());
        let flows = candidates.iter().filter_map(|c| c.flow.as_ref());
        !self.standing.needs(5) && !crate::flow::Flow::gate(flows.chain(own))
    }
}

impl Tip {
    pub(super) fn new(judged: &Judged, ask: &LandAsk) -> Result<Self> {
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
            untestable: false,
        })
    }

    /// `read` gets a bounded group of files at a time. Together the plans of a train can
    /// exceed what one batch may hold, though each member's own read fits.
    pub(super) async fn unit_plan(
        &self,
        gate: &TrainGate,
        read: impl Plans,
    ) -> Result<(Vec<GateUnit>, Vec<UnitPair>)> {
        let targets = gate.targets()?;
        let files: Vec<_> = targets
            .iter()
            .map(|t| plan::tests_file(&self.ask.repo, &t.unit, &self.staged))
            .collect();
        let mut revisions = Vec::new();
        for group in files.chunks(crate::git::SURE_BATCH) {
            let texts = read.read(group).await?;
            ensure!(texts.len() == group.len(), "incomplete train tests");
            for text in texts {
                revisions.push(text.map(|text| plan::recipe_rev(text.as_bytes())));
            }
        }
        // Libraries keep `tests.toml` under `libs/<name>/tests.toml`.
        let mut missing_libs = Vec::new();
        for (i, (target, rev)) in targets.iter().zip(&revisions).enumerate() {
            if rev.is_none() && plan::is_unit(&target.unit) {
                let file = plan::tests_file_in(
                    &self.ask.repo,
                    &target.unit,
                    true,
                    &self.staged.main,
                    &self.staged.merge,
                );
                missing_libs.push((i, file));
            }
        }
        if !missing_libs.is_empty() {
            let lib_files: Vec<String> = missing_libs.iter().map(|(_, f)| f.clone()).collect();
            let mut lib_texts = Vec::with_capacity(lib_files.len());
            for group in lib_files.chunks(crate::git::SURE_BATCH) {
                let texts = read.read(group).await?;
                ensure!(texts.len() == group.len(), "incomplete train tests");
                lib_texts.extend(texts);
            }
            for ((i, _), text) in missing_libs.into_iter().zip(lib_texts) {
                if let Some(text) = text {
                    revisions[i] = Some(plan::recipe_rev(text.as_bytes()));
                }
            }
        }
        let tip = gate.tip();
        ensure!(
            gate.unit_train()
                && self.staged.main == gate.members[0].staged.main
                && self.ask.pr == tip.pr
                && self.ask.head == tip.merge
                && self.staged.merge == tip.merge
                && self.staged.tree == tip.tree
                && targets.len() == revisions.len(),
            "unit gate differs from staged plan"
        );
        #[cfg(any(test, feature = "integration"))]
        let ask = LandAsk {
            request: gate.request()?,
            ..self.ask.clone()
        };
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
                #[cfg(any(test, feature = "integration"))]
                let draft = plan::builder_request(
                    &ask,
                    // The members can be of tasks in several lives.
                    (gate.after(), None),
                    &self.staged.main,
                    &target.unit,
                    platform,
                    "",
                    true,
                )?;
                planned.push(UnitPair {
                    unit: target.unit.clone(),
                    platform: platform.clone(),
                    revision,
                    #[cfg(any(test, feature = "integration"))]
                    draft,
                });
            }
        }
        Ok((targets, planned))
    }
}
