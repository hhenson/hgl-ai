//! A unit train owns one ordered set of targets. Preserve each member's
//! contribution separately so a kit proof cannot become a deployment.
use super::*;
use crate::plan;

impl TrainJob {
    pub(crate) fn target(&self) -> (&str, &str) {
        (
            self.unit.as_deref().unwrap_or(plan::REPOSITORY),
            &self.platform,
        )
    }
}

impl TrainGate {
    /// Sends accumulate until the whole gate drains. Reconstruct each
    /// pair's request chain, including every retry's predecessor, from
    /// the union of surviving jobs. A gate tag alone covers all pairs.
    pub(super) fn check_unit_jobs(
        &self,
        jobs: &TrainJobs,
        targets: &[GateUnit],
        request: &str,
        prefix: &str,
    ) -> Result<()> {
        let base = &self.members[0].staged.main;
        let head = &self.tip().merge;
        let after = self.after();
        let mut seen = BTreeSet::new();
        for target in targets {
            for platform in &target.platforms {
                let mut previous = "";
                loop {
                    let digest = plan::request_digest(
                        (request, head),
                        base,
                        &target.unit,
                        platform,
                        previous,
                        after,
                        None,
                    );
                    let id = format!("{prefix}{}", &digest[..24]);
                    let Some(job) = jobs.get(&id) else { break };
                    ensure!(
                        seen.insert(id)
                            && job.unit.as_ref() == Some(&target.unit)
                            && job.platform == *platform
                            && crate::builds::valid_id(&job.build)
                            && job.build[16..] == digest[..6],
                        "train job differs from its request"
                    );
                    previous = &job.build;
                }
            }
        }
        ensure!(
            seen.len() == jobs.len(),
            "unowned train job or missing predecessor"
        );
        Ok(())
    }

    pub(crate) fn unit_train(&self) -> bool {
        self.platforms.is_empty()
    }

    /// What the gate of now asks for. A probe asks for the unit and platform that failed.
    /// Where no member of its tip touches that unit the builder refuses it, so there it is
    /// the whole gate of that tip.
    pub(crate) fn targets(&self) -> Result<Vec<GateUnit>> {
        let whole = self.whole()?;
        let Some(Search { failure, .. }) = &self.search else {
            return Ok(whole);
        };
        let unit = failure.unit();
        let known = |t: &GateUnit| t.unit == unit && t.platforms.contains(&failure.platform);
        ensure!(whole.iter().any(known), "a probe of no target");
        if self.touching(unit, 0, self.width()).is_empty() {
            return self.union(self.width());
        }
        Ok(vec![GateUnit {
            unit: unit.into(),
            platforms: vec![failure.platform.clone()],
        }])
    }

    /// First occurrence in admission order. The same protected row must
    /// have been read for every occurrence, including the kit inventory.
    pub(crate) fn whole(&self) -> Result<Vec<GateUnit>> {
        if !self.unit_train() {
            ensure!(
                self.members.iter().all(|m| m.targets.is_empty()),
                "mixed train gate versions"
            );
            return Ok(vec![GateUnit {
                unit: plan::REPOSITORY.into(),
                platforms: self.platforms.clone(),
            }]);
        }
        self.union(self.members.len())
    }

    /// The targets of the first `width` members of a unit train.
    fn union(&self, width: usize) -> Result<Vec<GateUnit>> {
        let mut targets = Vec::new();
        let mut by_unit = BTreeMap::new();
        for member in &self.members[..width] {
            let (changed, other) = member
                .targets
                .split_first()
                .context("missing member targets")?;
            ensure!(
                if changed.unit == plan::KIT {
                    !other.is_empty() && other.iter().all(|u| plan::is_unit(&u.unit))
                } else if plan::is_unit(&changed.unit) {
                    other.iter().all(|u| plan::is_unit(&u.unit))
                } else {
                    other.is_empty()
                },
                "invalid wide gate"
            );
            let mut seen = BTreeSet::new();
            for target in &member.targets {
                ensure!(seen.insert(&target.unit), "repeated member target");
                if let Some(prior) = by_unit.insert(&target.unit, &target.platforms) {
                    ensure!(prior == &target.platforms, "inconsistent unit platforms");
                    continue;
                }
                let platforms: BTreeSet<_> = target.platforms.iter().collect();
                ensure!(
                    !platforms.is_empty()
                        && platforms.len() == target.platforms.len()
                        && crate::schema::gate_unit(&json!(target)),
                    "invalid train target"
                );
                targets.push(target.clone());
            }
        }
        ensure!(!targets.is_empty(), "empty train gate");
        Ok(targets)
    }

    pub(super) fn matches_targets(&self, train: &attempt::Train) -> bool {
        let Some(gate) = &train.land.gate else {
            return matches!(train.v, 2 | 5 | 7 | 9) && train.needs_gate() && !self.unit_train();
        };
        matches!(train.v, 4 | 5 | 7)
            && self.unit_train()
            && self.targets().is_ok_and(|targets| {
                targets
                    .iter()
                    .flat_map(|t| t.platforms.iter().map(|p| (&t.unit, p)))
                    .eq(gate.iter().map(|p| (&p.unit, &p.platform)))
            })
    }
}

fn pairs(targets: &[GateUnit]) -> impl Iterator<Item = (&str, &str)> {
    let each = targets.iter();
    each.flat_map(|t| t.platforms.iter().map(|p| (&*t.unit, &**p)))
}

/// The rows of the mark, in the order of the gate.
pub(super) fn mark_rows(proofs: &[Proved]) -> Vec<attempt::GatePass> {
    let rows = proofs.iter().map(|p| attempt::GatePass {
        unit: p.unit.clone(),
        platform: p.platform.clone(),
        build: p.build,
        verdict: p.verdict,
    });
    rows.collect()
}

impl TrainWork {
    /// The scoped mark that the receiver can prove this work for. A stack has
    /// individual gates. For a repository gate that was compiled ahead it needs the
    /// events, which only v5 cites. [Gate::takes_train] says whether it is written.
    pub(super) fn scope(&self) -> Option<attempt::Mode> {
        if self.stack.is_some() {
            None
        } else if self.gate.unit_train() {
            Some(attempt::Mode::Units)
        } else {
            (!self.passes.iter().any(|p| p.kept)).then_some(attempt::Mode::Repository)
        }
    }

    /// The whole gate for the record: a member's own decision holds only its share.
    pub(super) fn proofs(&self) -> Result<Vec<Proved>> {
        let targets = self.gate.targets()?;
        ensure!(
            pairs(&targets).count() == self.passes.len(),
            "incomplete train proof"
        );
        let rows = pairs(&targets).zip(&self.passes);
        Ok(rows
            .map(|((unit, platform), pass)| Proved::of(unit, platform, pass, None))
            .collect())
    }

    /// What this member has to prove, its changed target first, and the pass of each pair.
    pub(crate) fn of(&self, staged: &Staged) -> Result<(Vec<GateUnit>, Vec<DispatchPass>)> {
        let mut members = self.gate.members.iter();
        let member = members
            .find(|m| m.staged == *staged)
            .context("not a member of the train")?;
        let union = self.gate.targets()?;
        ensure!(
            pairs(&union).count() == self.passes.len(),
            "incomplete train proof"
        );
        let own = match self.gate.unit_train() {
            true => member.targets.clone(),
            false => union.clone(),
        };
        let shared: BTreeMap<_, _> = pairs(&union).zip(&self.passes).collect();
        let passes = pairs(&own)
            .map(|pair| shared.get(&pair).map(|pass| (*pass).clone()))
            .collect::<Option<_>>()
            .context("missing train pass")?;
        Ok((own, passes))
    }
}

impl SavedTrain {
    pub(super) fn validate_units(&self, record: &Record) -> Result<()> {
        let train = &self.attempt;
        if !train.needs_gate() {
            ensure!(
                record.proofs.is_empty() && train.land.gate.is_none(),
                "unexpected saved gate proof"
            );
            return Ok(());
        }
        let stack;
        let gate = if self.stack {
            let same = |m: &Reviewed| m.unit.as_ref() == Some(&record.unit);
            ensure!(
                train.v == 2
                    && self.remaining
                    && plan::is_unit(&record.unit.unit)
                    && self.prefix.iter().all(same)
                    && record.proofs.len() == record.unit.platforms.len()
                    && !record.proofs.is_empty(),
                "invalid saved stack"
            );
            stack = mark_rows(&record.proofs);
            &stack
        } else if let Some(gate) = &train.land.gate {
            ensure!(
                matches!(train.v, 4 | 5 | 7) && self.remaining,
                "invalid unit train version or suffix"
            );
            gate
        } else {
            ensure!(
                matches!(train.v, 2 | 5 | 7 | 9)
                    && self.prefix.iter().all(|m| m.unit.is_none())
                    && record.unit.unit == plan::REPOSITORY
                    && record.proofs.len() == record.unit.platforms.len(),
                "invalid repository train"
            );
            return Ok(());
        };
        for unit in record.member_units() {
            let target = unit.context("missing saved member unit")?;
            let platforms = gate
                .iter()
                .filter(|p| p.unit == target.unit)
                .map(|p| &p.platform);
            ensure!(
                !target.platforms.is_empty() && platforms.eq(&target.platforms),
                "member differs from gate"
            );
        }
        ensure!(gate.len() == record.proofs.len(), "incomplete train proofs");
        let mut work = BTreeMap::new();
        for (pass, proof) in gate.iter().zip(&record.proofs) {
            ensure!(
                pass.unit == proof.unit
                    && pass.platform == proof.platform
                    && pass.build == proof.build
                    && pass.verdict == proof.verdict,
                "different train proof"
            );
            let (mut build, mut run) = (false, false);
            for (key, rev) in &proof.records {
                let (bucket, id) = if let Some(id) = key.strip_prefix("doc.builder.build.") {
                    build = true;
                    ("builder", id)
                } else {
                    run = true;
                    (
                        "tester",
                        key.strip_prefix("doc.tester.run.")
                            .context("unknown work record")?,
                    )
                };
                ensure!(
                    *rev > 0 && crate::builds::valid_id(id),
                    "invalid train work revision"
                );
                let subject = format!("$KV.{}", key.replacen('.', "_", 1));
                ensure!(
                    work.insert((format!("KV_doc_{bucket}"), subject), *rev)
                        .is_none(),
                    "repeated train work"
                );
            }
            ensure!(build && run, "missing train work");
        }
        for b in &train.land.evidence.hub {
            if matches!(b.stream.as_str(), "KV_doc_builder" | "KV_doc_tester") {
                ensure!(
                    work.remove(&(b.stream.clone(), b.subject.clone())) == Some(b.after),
                    "different bound train work"
                );
            }
        }
        ensure!(work.is_empty(), "unbound train work");
        Ok(())
    }
}

impl Record {
    fn member_units(&self) -> impl Iterator<Item = Option<&GateUnit>> {
        self.prefix()
            .map(|p| p.unit.as_ref())
            .chain([Some(&self.unit)])
    }

    fn member_units_with_kind(&self) -> impl Iterator<Item = (Option<&GateUnit>, bool)> {
        self.prefix()
            .map(|p| (p.unit.as_ref(), p.library))
            .chain([(Some(&self.unit), self.library)])
    }

    pub(super) fn matches_units(&self, gate: &TrainGate) -> bool {
        if !gate.unit_train() {
            return gate.platforms == self.unit.platforms;
        }
        self.member_units()
            .eq(gate.members.iter().map(|m| m.targets.first()))
    }

    /// A damaged journal could swap the two units without changing the
    /// union. Check the deployed units against the verified chain as well.
    pub(super) async fn verify_units(&self, remote: &Remotes, saved: &SavedTrain) -> Result<()> {
        let train = &saved.attempt;
        if train.land.gate.is_some() || saved.stack || !train.needs_gate() {
            for ((base, m), (unit, library)) in train.steps().zip(self.member_units_with_kind()) {
                let files =
                    crate::evidence::carry::files(&remote.ws, base, &m.merge, false).await?;
                if saved.stack {
                    let names = plan::units(&files);
                    ensure!(
                        !library && names.len() == 1 && names.contains(&self.unit.unit),
                        "wrong stack unit for #{}",
                        m.pr
                    );
                    continue;
                }
                if !train.needs_gate() {
                    let names = landed::deployable(&remote.ws, &m.merge, &files).await?;
                    landed::check_deployment(
                        m.pr,
                        &names,
                        unit.filter(|u| !library && plan::is_unit(&u.unit)),
                    )?;
                    continue;
                }
                let actual = landed::changed(train, &files)?.context("missing gate")?;
                ensure!(
                    actual
                        .iter()
                        .eq(unit.filter(|u| !library && plan::is_unit(&u.unit))),
                    "wrong saved deployment for #{}",
                    m.pr
                );
            }
        }
        Ok(())
    }
}
