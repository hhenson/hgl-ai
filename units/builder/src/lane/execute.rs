use super::*;

/// What the steps of a job left. What is done with it is the caller's.
pub(super) struct Ran {
    pub driven: driver::Driven,
    /// What later builds could take, once the caller publishes it.
    pub candidates: driver::Candidates,
    /// The resources that were made before the steps.
    pub staged: Option<crate::exec::resource::Staged>,
}

impl Lane {
    /// Run the steps of a prepared job, with the resources that they need.
    pub(super) fn run_steps(
        &self,
        job: &Prepared,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&Summary),
    ) -> Ran {
        let mut resources = crate::exec::resource::Build {
            lane: self,
            job,
            staged: None,
        };
        let (driven, candidates) = driver::drive_for_pack(
            self.exec.as_ref(),
            &job.ws,
            &job.recipe,
            &job.meta,
            &job.opts,
            Some(&mut resources),
            cancel,
            progress,
        );
        Ran {
            driven,
            candidates,
            staged: resources.staged,
        }
    }

    /// Begin the trial of a Rust seed. It changes the times of the sources, so it comes before
    /// [`Lane::share_gate`] lets another build read them.
    pub(crate) fn seed_rust(&self, job: &mut Prepared, cancel: &Cancel) -> Result<()> {
        let Some(gib) = job.opts.rust_seed_gib else {
            return Ok(());
        };
        if cancel.is_cancelled() || job.opts.cxx_bypass().is_some() {
            return Ok(());
        }
        let url = job.opts.cxx_origin.as_ref().and_then(|o| o.url.as_deref());
        let seed = self
            .exec
            .rust_seed(&job.ws, &job.recipe.repo, url, gib, cancel)
            .map_err(|e| anyhow::anyhow!(e.into_reason()))?;
        job.opts.rust_seed = seed.map(Arc::new);
        Ok(())
    }

    pub fn execute_job(
        &self,
        job: &Prepared,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&Summary),
    ) -> Result<Summary> {
        self.execute_with_progress(job, cancel, &mut |s, _, _| progress(s))
    }

    /// The builder packs even when a recipe step already used the name `pack`.
    pub(crate) fn execute_with_progress(
        &self,
        job: &Prepared,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&Summary, bool, bool),
    ) -> Result<Summary> {
        let synthetic = !job.recipe.steps.iter().any(|s| s.name == "pack");
        let total = (job.recipe.steps.len() + usize::from(synthetic)) as u32;
        // The packing below is a step that runs, also where the plan left out the
        // recipe's own `pack`.
        let without = job.opts.without.as_deref() == Some("pack");
        let left_out = job.whole.is_some()
            && !job.opts.left_out.contains("pack")
            && (job.opts.plan.as_ref())
                .and_then(|plan| plan.get("pack"))
                .is_some_and(|p| p.is_skipped());
        let separate_archive = job
            .main_plan
            .as_ref()
            .is_some_and(|plan| plan["archive"].is_string());
        let packs = u32::from(!without && (synthetic || left_out || separate_archive));
        let counted = |s: &Summary| Summary {
            total_steps: s.total_steps.map(|n| n + packs),
            ..s.clone()
        };
        let Ran {
            driven,
            candidates,
            staged,
        } = self.run_steps(job, cancel, &mut |s| progress(&counted(s), false, false));
        let mut summary = driven.summary;
        let runs = counted(&summary).total_steps;
        if driven.unreachable {
            let last = counted(&summary);
            // For the readers of its logs. The record can miss this one: the error has it too.
            progress(&last, false, true);
            return Err(Unsupervised(Box::new(last)).into());
        }
        summary.total_steps = Some(total);
        let running = |s: &Summary| Summary {
            total_steps: runs,
            ..s.clone()
        };
        // The tester reads the packed tests.toml, from a step that passed. Where the plan
        // left out the recipe's own `pack`, the packing below is that row.
        if summary.status == BuildStatus::Pass && separate_archive {
            // Only a planned skip has a separate archive. Keep dependency skips
            // so the archive cannot stand in for an applicable recipe command.
            summary
                .steps
                .retain(|s| s.name != "pack" || s.status != crate::build::StepStatus::Skipped);
        }
        if job.main_plan.is_none() && job.whole.is_some() && summary.status == BuildStatus::Pass {
            summary.steps.retain(|s| {
                s.name != "pack"
                    || s.status != crate::build::StepStatus::Skipped
                    || s.reason.is_some()
            });
        }
        if synthetic && (summary.status != BuildStatus::Pass || without) {
            let mut row = crate::build::StepSummary::new("pack", crate::build::StepStatus::Skipped);
            row.reason = Some(
                if without {
                    "left out by the override (without)"
                } else {
                    "build did not pass"
                }
                .into(),
            );
            summary.steps.push(row);
            progress(&running(&summary), false, true);
        } else if summary.status == BuildStatus::Pass
            && !without
            && !summary
                .steps
                .iter()
                .any(|s| s.name == "pack" && s.status == crate::build::StepStatus::Skipped)
        {
            let adds = !summary.steps.iter().any(|s| s.name == "pack");
            let mut start = running(&summary);
            if adds {
                start.steps.push(crate::build::StepSummary::new(
                    "pack",
                    crate::build::StepStatus::Running,
                ));
            }
            progress(&start, true, false);
            if let Err(error) = crate::pack::pack(self, job, &mut summary, cancel, staged) {
                // Its own files and copies are the builder's, not the change's.
                let host = error.is::<crate::exec::HostFault>() || error.is::<std::io::Error>();
                let (step, build) = if host {
                    (crate::build::StepStatus::NotRun, BuildStatus::NotRun)
                } else {
                    (crate::build::StepStatus::Fail, BuildStatus::Fail)
                };
                let mut row = crate::build::StepSummary::new("pack", step);
                row.reason = Some(crate::redact::single_line(&error.to_string(), 240));
                if let Some(pack) = summary.steps.iter_mut().find(|s| s.name == "pack") {
                    pack.status = row.status;
                    pack.reason = row.reason;
                } else {
                    summary.steps.push(row);
                }
                summary.status = build;
                summary.total_steps = Some(summary.steps.len() as u32);
            }
            if adds {
                progress(&running(&summary), false, true);
            }
        }
        if let Some(candidate) = candidates.cxx {
            summary.cxx_cache_unsaved = candidate.finish(&job.ws, summary.status, cancel);
        } else if summary.status != BuildStatus::Pass {
            summary.cxx_cache_unsaved = None;
        }
        if let Some(candidate) = candidates.rust {
            candidate.finish(&job.ws, &mut summary, cancel);
        }
        self.save_met(job)?;
        crate::store::write_builder_final(&job.opts.log_dir, &summary, 0)?;
        Ok(summary)
    }
}

#[derive(serde::Serialize, Deserialize)]
pub(crate) struct LogLocation {
    pub dir: PathBuf,
    pub checkout: Option<String>,
}

impl Lane {
    pub fn remember_log(&self, id: &str, path: &Path) -> Result<()> {
        self.remember_log_at(id, path, None)
    }

    pub(crate) fn remember_log_at(
        &self,
        id: &str,
        path: &Path,
        checkout: Option<&str>,
    ) -> Result<()> {
        crate::build::check_build_id(id)?;
        let location = LogLocation {
            dir: path.to_owned(),
            checkout: checkout.map(str::to_owned),
        };
        self.install(
            &self.cfg.root.join("log-index"),
            id,
            &serde_json::to_vec(&location)?,
        )
    }

    pub fn log_dir(&self, id: &str) -> Result<PathBuf> {
        Ok(self.log_location(id)?.dir)
    }

    pub(crate) fn log_location(&self, id: &str) -> Result<LogLocation> {
        crate::build::check_build_id(id)?;
        let saved = fs::read_to_string(self.cfg.root.join("log-index").join(id))
            .context("log unavailable")?;
        if saved.starts_with('{') {
            return Ok(serde_json::from_str(&saved)?);
        }
        // Older entries contain only the directory.
        Ok(LogLocation {
            dir: saved.into(),
            checkout: None,
        })
    }
}
