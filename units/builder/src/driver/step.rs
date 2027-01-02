//! Preparation, execution and parsing of an individual recipe step.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::{Options, known::Compared, read_log};
use crate::build::{FailedAttempt, StepStatus, StepSummary};
use crate::exec::local::ccache;
use crate::exec::{Cancel, Executor, HostError, StepRun, StepSpec, Workspace, expand_vars};
use crate::parse::{self, Parsed, Reports};
use crate::recipe::{Need, Recipe, Step, sdk_var};
use crate::selection::{CHANGED_ALL_ENV, CHANGED_ENV, Offer};

pub(super) struct StepContext<'a> {
    pub seed: Option<&'a ccache::Seed>,
    pub cxx_tools: BTreeMap<String, crate::exec::CxxTools>,
    pub started: std::time::Instant,
    pub selected_sdk: Option<(String, String)>,
    pub builder_job: bool,
    pub checks_proof_base: Option<&'a str>,
    pub exec: &'a dyn Executor,
    pub ws: &'a Workspace,
    /// Captured before the first step, even if a command later moves HEAD.
    pub tree: Option<String>,
    pub build_stop: &'a Cancel,
    pub recipe: &'a Recipe,
    pub opts: &'a Options,
    pub build_env: Vec<(String, String)>,
    pub mirrors: BTreeMap<String, String>,
    /// Changed paths, and how many, for the steps of an iteration build that ask for
    /// them (hgl-ai#1698), by plan index.
    pub changed: BTreeMap<usize, Offer>,
    pub cargo_root: String,
    pub scratch_root: String,
}

pub(super) struct Completion {
    pub summary: StepSummary,
    pub parsed: Parsed,
    pub unreachable: bool,
    /// The command passed, and an artifact of it was left out. Another run changes nothing.
    pub left_out: bool,
    /// The `limit` is that of the retry, which left no result: the rest is of the first
    /// attempt (hgl-ai#8488).
    pub limit_of_retry: bool,
}

impl Completion {
    /// Take what the comparison with main says of this failure. `false`: it stays one.
    fn settled(&mut self, compared: Compared) -> bool {
        match compared {
            Compared::Excused(why) => {
                self.summary.status = StepStatus::Pass;
                self.summary.reason = Some(why);
                self.parsed = Parsed::default();
                true
            }
            Compared::Lost => {
                self.unreachable = true;
                self.summary.status = StepStatus::Stopped;
                self.summary.reason = Some("the remote dropped".into());
                true
            }
            Compared::Fails | Compared::Unknown => false,
        }
    }

    fn verification_failed(&mut self, check: StepRun) {
        self.unreachable = check.unreachable;
        self.retry_limited(check.limit);
        self.summary.status = if check.stopped || check.unreachable {
            StepStatus::Stopped
        } else {
            StepStatus::Fail
        };
        let why = match check.limit {
            Some(limit) => format!("retry refused: verification reached its {limit} limit"),
            None => "retry refused: tracked inputs changed or could not be verified".into(),
        };
        self.summary.reason = Some(why);
    }

    /// Keep the `limit` that left the retry without a result beside that of the first attempt.
    fn retry_limited(&mut self, limit: Option<&str>) {
        self.summary.limit = limit.map(String::from);
        self.limit_of_retry = limit.is_some();
    }

    /// Add `why` there is no result of a retry to this result of the first attempt.
    fn no_retry(&mut self, why: &str) {
        let reason = &mut self.summary.reason;
        let failed = reason.take().map(|r| format!("{r}; ")).unwrap_or_default();
        *reason = Some(format!("{failed}{why}"));
    }

    /// The lane went away before the retry was launched: the first attempt's failure stands,
    /// and nothing more is to start on the lane.
    fn retry_lost(&mut self, error: Option<&str>) {
        self.unreachable = true;
        let why = error.unwrap_or("the remote dropped");
        self.no_retry(&format!("the retry could not start: {why}"));
    }

    /// The first attempt's failure stands when a stop cuts off its retry. Only a stop of
    /// the whole build leaves the step without a verdict.
    fn retry_stopped(&mut self, build: bool) {
        if build {
            self.summary.status = StepStatus::Stopped;
        }
        self.no_retry("the retry was stopped");
    }
}

/// Charge what an earlier run of the same row used to its `result`.
fn add_use(result: &mut StepSummary, earlier: &StepSummary) {
    result.wall_ms = result.wall_ms.saturating_add(earlier.wall_ms);
    result.cpu_ms = result
        .cpu_ms
        .zip(earlier.cpu_ms)
        .map(|(a, b)| a.saturating_add(b));
    // An attempt that was not sampled held no more than its peak.
    if result.held_bytes.is_some() || earlier.held_bytes.is_some() {
        let first = earlier.held_bytes.or(earlier.peak_bytes);
        result.held_bytes = result.held_bytes.or(result.peak_bytes).max(first);
    }
    result.peak_bytes = result.peak_bytes.max(earlier.peak_bytes);
    result.peak_at_us = result.peak_at_us.max(earlier.peak_at_us);
    // The step's place on the build timeline is its first launch.
    result.start_offset_ms = earlier.start_offset_ms.or(result.start_offset_ms);
    // The first run warms the target for the next: report the cache the
    // step started from, so a cold build stays a miss.
    result.cache = earlier.cache.clone().or(result.cache.take());
}

/// Put the log at `log` after the one at `kept`, and leave both at `log`. Returns where
/// its text starts now, and the length of the whole.
fn join_logs(kept: &Path, log: &Path) -> std::io::Result<(u64, u64)> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut all = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(kept)?;
    let mut before = all.metadata()?.len();
    if before > 0 {
        let mut last = [0];
        all.seek(SeekFrom::End(-1))?;
        all.read_exact(&mut last)?;
        if last != *b"\n" {
            all.write_all(b"\n")?;
            before += 1;
        }
    }
    // A command that did not start can leave no log.
    let added = match std::fs::File::open(log) {
        Ok(mut f) => std::io::copy(&mut f, &mut all)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    drop(all);
    std::fs::rename(kept, log)?;
    Ok((before, before + added))
}

impl StepContext<'_> {
    pub fn log(&self, step: &Step) -> PathBuf {
        self.opts.log_dir.join(format!("{}.log", step.name))
    }

    /// The first `tool:` need the executor cannot use here, as the step's reason.
    pub fn blocked(&self, step: &Step, cancel: &Cancel) -> Option<String> {
        step.needs().iter().find_map(|need| match need {
            Need::Tool(t) => self
                .exec
                .tool_blocked(t, &self.log(step), cancel)
                .map(|why| format!("needs {need}: {why}")),
            _ => None,
        })
    }

    pub fn prepare(&self, index: usize, step: &Step) -> Result<StepSpec, HostError> {
        let exec = self.exec;
        if step
            .needs
            .iter()
            .any(|n| matches!(n.as_str(), "sdk:hgraph-sdks" | "sdk:hgraph-deps"))
            && let Some((tag, commit)) = &self.selected_sdk
            && exec.hgraph_inventory().as_ref().and_then(|m| m.get(tag)) != Some(commit)
        {
            return Err(HostError::Failed(format!(
                "SDK {tag} is no longer marked at {commit}"
            )));
        }
        if step
            .cargo_group
            .as_deref()
            .is_some_and(|g| !crate::recipe::cargo_group_ok(g))
        {
            return Err(HostError::Failed("invalid Cargo output group".into()));
        }
        let outputs = super::cargo_outputs(&self.cargo_root, step.cargo_group.as_deref());
        let scratch = crate::exec::step_tmp(&self.scratch_root, index);
        let mut paths = Vec::from(outputs);
        paths.push(("TMPDIR".into(), scratch.clone()));
        // Use the prepared base even for explicit steps. Only a local PR build
        // takes its base from the trigger. Reserve the variable so a missing
        // base cannot inherit one from the builder, the caller or the recipe.
        if step.requires_base() {
            // A nonempty sentinel survives Windows PowerShell's environment handling.
            let sha = super::comparison_base(self.ws, self.opts, self.builder_job);
            paths.push(("HGL_AI_BASE_SHA".into(), sha.unwrap_or("none").into()));
        }
        // Overlay even the empty value so packing and other steps cannot inherit a proof base.
        let proof_base = if step.name == "compile" {
            self.checks_proof_base.unwrap_or_default()
        } else {
            ""
        };
        paths.push(("HGL_AI_CHECKS_PROOF_BASE".into(), proof_base.into()));
        if self.opts.incremental {
            paths.push(("CARGO_INCREMENTAL".into(), "1".into()));
        }
        if exec.platform() == crate::build::Platform::Windows {
            paths.extend([
                ("TEMP".into(), scratch.clone()),
                ("TMP".into(), scratch.clone()),
            ]);
        }
        let reserved = |key: &str| paths.iter().any(|(k, _)| key.eq_ignore_ascii_case(k));
        let mut env = self.build_env.clone();
        env.retain(|(key, _)| !reserved(key));
        env.extend_from_slice(&paths);
        for n in exec.sdk_names() {
            if let Some(p) = exec.sdk(&n) {
                env.push((sdk_var(&n), p));
            }
        }
        for need in step.needs() {
            match &need {
                Need::Step(_) => {} // The coordinator checks planned prerequisites.
                Need::Sdk(n) => match exec.sdk(n) {
                    Some(p) => env.push((sdk_var(n), p)),
                    None => {
                        let why = if self.builder_job {
                            crate::request::missing_sdk_reason(n)
                        } else {
                            crate::request::missing_sdk_local_reason(n)
                        };
                        return Err(HostError::Failed(why));
                    }
                },
                Need::Source(n) => {
                    let var = crate::recipe::source_var(n);
                    if !env.iter().any(|(k, _)| *k == var) {
                        return Err(HostError::Failed(format!(
                            "needs {need}: this builder does not stage sources"
                        )));
                    }
                }
                Need::Resource(name, mode) => {
                    if let Some(path) = self.opts.resources.get(&(name.clone(), mode.clone())) {
                        env.push((
                            format!("HGL_AI_RESOURCE_{}", name.to_ascii_uppercase()),
                            path.clone(),
                        ));
                    }
                }
                Need::Git(n) => {
                    let var = crate::recipe::git_var(n);
                    if let Some(path) = self.mirrors.get(&var) {
                        env.push((var, path.clone()));
                    }
                }
                Need::Tool(t) => match exec.has_tool(t) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(HostError::Failed(format!("needs {need}: not on PATH")));
                    }
                    Err(e @ HostError::Unreachable(_)) => return Err(e),
                    Err(HostError::Failed(e)) => {
                        return Err(HostError::Failed(format!("needs {need}: {e}")));
                    }
                },
            }
        }
        let cold = env
            .iter()
            .any(|(k, v)| k == "HGL_AI_BUILD_COLD" && v == "1");
        for (k, v) in self.recipe.env.iter().chain(&step.env) {
            if matches!(k.as_str(), "HGL_AI_BUILD_COLD" | "HGL_AI_RECORD") {
                continue;
            }
            let own = [super::STAMP_ENV, super::known::CHECKS_ENV];
            if k.starts_with("HGL_AI_RESOURCE_")
                || reserved(k)
                || own.iter().any(|own| k.eq_ignore_ascii_case(own))
            {
                continue;
            }
            let v = expand_vars(v, &env);
            env.push((k.clone(), v));
        }
        // Only the driver says which paths changed; a recipe or caller value is dropped.
        // Without an offer both are set empty, never left out: every executor overlays the
        // step's environment on what it inherits, so an empty value also hides one the
        // builder process itself holds, and the step runs its whole suite (r23).
        env.retain(|(k, _)| {
            !k.eq_ignore_ascii_case(CHANGED_ENV) && !k.eq_ignore_ascii_case(CHANGED_ALL_ENV)
        });
        let (under, all) = self
            .changed
            .get(&index)
            .map_or((String::new(), String::new()), |o| {
                (o.under.clone(), o.all.clone())
            });
        if cold {
            env.retain(|(k, _)| !crate::cache::sets_rust_wrapper(k));
        }
        env.push((CHANGED_ENV.into(), under));
        env.push((CHANGED_ALL_ENV.into(), all));
        // Keep the recipe on the selected release even if an earlier step
        // edits the checkout or a cached compiler's copy of HGRAPH_TAG.
        if let Some((tag, _)) = &self.selected_sdk {
            env.retain(|(key, _)| key != "HGL_AI_HGRAPH_TAG");
            env.push(("HGL_AI_HGRAPH_TAG".into(), tag.clone()));
        }
        let mut script = step
            .run_for(exec.platform())
            .expect("planned steps run here")
            .to_owned();
        let mut cxx_seed = None;
        if let Some(config) = &step.cxx_cache {
            let tools = self.cxx_tools.get(&config.source);
            if tools.is_some() {
                cxx_seed = self.seed.map(|seed| seed.path.clone());
                if exec.platform() == crate::build::Platform::Macos {
                    script.insert_str(0, ccache::APPLE_COMPILER);
                }
                script.insert_str(0, ccache::CHECK_TOOL);
            }
            ccache::configure(
                config,
                tools,
                self.seed,
                self.ws,
                &self.recipe.repo,
                &scratch,
                &mut env,
            );
            if exec.platform() == crate::build::Platform::Linux
                && let Some((tag, commit)) = &self.selected_sdk
            {
                ccache::key_sdk(&mut env, tag, commit);
            }
        }
        Ok(StepSpec {
            cxx_seed,
            slice: Default::default(),
            limit_slice: self
                .opts
                .admission
                .as_ref()
                .is_some_and(|a| a.host.allows_slices),
            track_profile: false,
            scratch: Some(scratch),
            cargo: self.opts.cargo.clone(),
            name: step.name.clone(),
            script,
            cwd: step.cwd.clone(),
            env,
            mem_bytes: step.memcap_bytes(),
            time: step.time_limit(),
            address_limit: step.address_limit.unwrap_or(true),
            pooled: self.opts.admission.is_some(),
            macos_debug: step.macos_debug.unwrap_or(false),
        })
    }

    /// Verification is an ordinary capped, cancellable execution in the same
    /// checkout. Charge the check and retry to one attempt's deadline.
    fn verify_retry(
        &self,
        spec: &StepSpec,
        cancel: &Cancel,
        started: Instant,
    ) -> Result<(), Box<StepRun>> {
        let Some(tree) = self.tree.as_deref() else {
            // An iteration can start with local edits and no verified tree.
            return if self.opts.gate {
                Err(Box::default())
            } else {
                Ok(())
            };
        };
        let mut check = spec.clone();
        check.cxx_seed = None;
        check.name.push_str("@verify");
        check.cwd = ".".into();
        check.script = self.exec.step_dialect().verify_tree(tree);
        check
            .env
            .retain(|(k, _)| matches!(k.as_str(), "TMPDIR" | "TMP" | "TEMP"));
        let log = self.opts.log_dir.join(format!("{}.log", check.name));
        check.time = spec.time.saturating_sub(started.elapsed());
        if check.time.is_zero() {
            return Err(Box::new(StepRun {
                limit: Some("time"),
                ..Default::default()
            }));
        }
        let run = self.exec.run_step(self.ws, &check, &log, cancel);
        let _ = std::fs::remove_file(log);
        if run.exit == Some(0)
            && run.error.is_none()
            && run.limit.is_none()
            && !run.stopped
            && !run.unreachable
        {
            Ok(())
        } else {
            Err(Box::new(run))
        }
    }

    /// Run one command of the step and, where it fails, its retry. What an outdated checks
    /// program finds ends the step as not run (hgl-ai#8350).
    fn attempt(
        &self,
        step: &Step,
        spec: &StepSpec,
        st: StepSummary,
        cancel: &Cancel,
        retrying: &mut Option<impl FnOnce()>,
    ) -> Completion {
        let mut done = self.attempts(step, spec, st, cancel, retrying);
        if let Some(why) = self.outdated(step, spec, &done) {
            done.summary.status = StepStatus::NotRun;
            let own = done.summary.reason.take();
            let all: Vec<_> = [Some(why), own].into_iter().flatten().collect();
            done.summary.reason = Some(all.join("; "));
        }
        done
    }

    /// Run the command once. The log of a built-in check then names the program.
    fn run_named(&self, step: &Step, spec: &StepSpec, cancel: &Cancel) -> StepRun {
        let log = self.log(step);
        let run = self.exec.run_step(self.ws, spec, &log, cancel);
        self.name_judge(step, &log);
        run
    }

    /// Run the step: its command, after the lint that shares its row where there is one.
    pub fn execute(
        &self,
        step: &Step,
        spec: StepSpec,
        st: StepSummary,
        cancel: &Cancel,
        retrying: impl FnOnce(),
    ) -> Completion {
        let cancel = &cancel.for_worker(self.build_stop);
        // The lint and the recipe's command are one row, so they share its one retry.
        let mut retrying = Some(retrying);
        let Some(lint) = self
            .opts
            .integration_lint
            .as_ref()
            .filter(|s| s.name == step.name)
        else {
            return self.attempt(step, &spec, st, cancel, &mut retrying);
        };
        let mut check = spec.clone();
        check.cwd.clone_from(&lint.cwd);
        check.script = lint
            .run_for(self.exec.platform())
            .expect("planned lint")
            .to_owned();
        check.time = lint.time_limit();
        let mut row = st.clone();
        row.time_limit_secs = Some(check.time.as_secs());
        let mut linted = self.attempt(lint, &check, row, cancel, &mut retrying);
        let of_lint = |reason: &mut Option<String>| {
            let why = reason.take().unwrap_or_else(|| "failed".into());
            *reason = Some(format!("integration lint: {why}"));
        };
        if let Some(first) = &mut linted.summary.first_attempt {
            of_lint(&mut first.reason);
        }
        if linted.summary.status != StepStatus::Pass {
            of_lint(&mut linted.summary.reason);
            return linted;
        }
        // Each command starts STEP.log anew.
        let log = self.log(step);
        let kept = self.opts.log_dir.join(format!("{}@lint.log", step.name));
        let saved = match std::fs::rename(&log, &kept) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                linted.summary.status = StepStatus::NotRun;
                linted.summary.reason = Some(format!("could not save the lint's log: {e}"));
                return linted;
            }
        };
        let mut done = self.attempt(step, &spec, st, cancel, &mut retrying);
        if saved {
            match join_logs(&kept, &log) {
                Ok((before, bytes)) => {
                    done.parsed.follow(linted.parsed, before);
                    done.summary.log_bytes = bytes;
                }
                Err(e) => {
                    done.summary.status = StepStatus::NotRun;
                    done.no_retry(&format!("could not keep the lint's log: {e}"));
                }
            }
        }
        add_use(&mut done.summary, &linted.summary);
        if let Some(first) = linted.summary.first_attempt {
            done.summary.first_attempt = Some(first);
            done.summary.flaky = done.summary.status == StepStatus::Pass;
        }
        done
    }

    /// The attempts of one command. A failure takes the step's retry, where `retrying`
    /// still holds it.
    fn attempts(
        &self,
        step: &Step,
        spec: &StepSpec,
        st: StepSummary,
        cancel: &Cancel,
        retrying: &mut Option<impl FnOnce()>,
    ) -> Completion {
        let build_stopped = || self.build_stop.is_cancelled();
        let mut versions = BTreeSet::new();
        let run = self.run_named(step, spec, cancel);
        let mut first = self.finish(step, spec, st.clone(), cancel, &mut versions, run);
        if first.summary.status != StepStatus::Fail
            || first.summary.limit.is_some()
            || first.left_out
            || cancel.is_cancelled()
        {
            return first;
        }
        // The comparison with main, the verification and the second execution share a fresh
        // attempt budget.
        let started = Instant::now();
        let compared = self.of_main(step, spec, first.summary.exit, cancel);
        let known = matches!(compared, Compared::Fails);
        if first.settled(compared) {
            return first;
        }
        let Some(retrying) = retrying.take() else {
            return first;
        };
        retrying();
        if cancel.is_cancelled() {
            first.no_retry("the retry was stopped");
            return first;
        }
        if let Err(check) = self.verify_retry(spec, cancel, started) {
            if check.stopped && !check.unreachable {
                first.retry_stopped(build_stopped());
            } else if check.unreachable && check.launched.is_none() {
                first.retry_lost(check.error.as_deref());
            } else {
                first.verification_failed(*check);
            }
            return first;
        }
        if cancel.is_cancelled() {
            first.no_retry("the retry was stopped");
            return first;
        }
        // Keep STEP.log as the source of final diagnostic ranges for old clients.
        // '@' is outside the recipe step alphabet. A start error can leave no log.
        let earlier = self.opts.log_dir.join(format!("{}@first.log", step.name));
        let saved = match std::fs::rename(self.log(step), &earlier) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                first.summary.reason = Some(format!("could not save the first log for retry: {e}"));
                return first;
            }
        };
        let mut retry_spec = spec.clone();
        retry_spec.time = spec.time.saturating_sub(started.elapsed());
        let run = if retry_spec.time.is_zero() {
            StepRun {
                limit: Some("time"),
                ..Default::default()
            }
        } else {
            self.run_named(step, &retry_spec, cancel)
        };
        let lost = run.unreachable && run.launched.is_none();
        let refused = run
            .error
            .as_ref()
            .filter(|_| run.launched.is_none() && !run.unreachable);
        // A stopped retry has no result either, even where cap reports its exit.
        let stopped = run.stopped && !run.unreachable;
        if lost || stopped || run.exit.is_none() && (run.limit.is_some() || refused.is_some()) {
            // Also where the log cannot be restored.
            first.unreachable = lost;
            // The first attempt is the step's result, so STEP.log is its log again.
            if saved && let Err(e) = std::fs::rename(&earlier, self.log(step)) {
                first.summary.reason = Some(format!("could not restore the first log: {e}"));
                return first;
            }
            if !saved {
                let _ = std::fs::remove_file(self.log(step));
            }
            first.retry_limited(run.limit);
            if lost {
                first.retry_lost(run.error.as_deref());
            } else if stopped {
                let result = &mut first.summary;
                result.wall_ms = result.wall_ms.saturating_add(run.wall.as_millis() as u64);
                first.retry_stopped(build_stopped());
            } else if let Some(error) = refused {
                first.no_retry(&format!("the retry could not start: {error}"));
            } else if let Some(limit) = run.limit {
                first.no_retry(&format!("the retry reached its {limit} limit"));
            }
            return first;
        }
        let mut failed = first.summary;
        if !failed.artifacts.is_empty() {
            let root = self.opts.log_dir.join("artifacts");
            let saved = format!("{}@first", step.name);
            if let Err(e) = std::fs::rename(root.join(&step.name), root.join(&saved)) {
                return Completion {
                    summary: StepSummary {
                        status: StepStatus::NotRun,
                        reason: Some(format!("saving first attempt: {e}")),
                        ..failed
                    },
                    parsed: first.parsed,
                    unreachable: run.unreachable,
                    left_out: false,
                    limit_of_retry: false,
                };
            }
            for path in &mut failed.artifacts {
                *path = path.replacen(
                    &format!("artifacts/{}/", step.name),
                    &format!("artifacts/{saved}/"),
                    1,
                );
            }
        }
        let mut retry = st;
        retry.first_attempt = Some(Box::new(FailedAttempt {
            exit: failed.exit,
            reason: failed.reason.take(),
            wall_ms: failed.wall_ms,
            log_bytes: failed.log_bytes,
            errors: first.parsed.errors.len() as u64,
            warnings: first.parsed.warnings.len() as u64,
            artifacts: std::mem::take(&mut failed.artifacts),
            artifacts_total: None,
        }));
        let mut done = self.finish(step, &retry_spec, retry, cancel, &mut versions, run);
        done.summary.flaky = done.summary.status == StepStatus::Pass;
        // The first run or its comparison may have judged nothing. This one's findings can
        // be of main all the same.
        if !known && done.summary.status == StepStatus::Fail && done.summary.limit.is_none() {
            let mut rest = spec.clone();
            rest.time = spec.time.saturating_sub(started.elapsed());
            let compared = self.of_main(step, &rest, done.summary.exit, cancel);
            done.settled(compared);
        }
        add_use(&mut done.summary, &failed);
        done
    }

    fn finish(
        &self,
        step: &Step,
        spec: &StepSpec,
        mut st: StepSummary,
        cancel: &Cancel,
        versions: &mut BTreeSet<(PathBuf, String)>,
        r: StepRun,
    ) -> Completion {
        let exec = self.exec;
        let ws = self.ws;
        let log = self.log(step);
        st.start_offset_ms = r
            .launched
            .map(|t| t.saturating_duration_since(self.started).as_millis() as u64);
        if r.unreachable {
            st.status = StepStatus::Stopped;
            st.reason = if spec.track_profile {
                r.error
            } else {
                Some("the remote dropped".into())
            };
            return Completion {
                summary: st,
                parsed: Parsed::default(),
                unreachable: true,
                left_out: false,
                limit_of_retry: false,
            };
        }
        st.exit = r.exit;
        st.wall_ms = r.wall.as_millis() as u64;
        st.cpu_ms = r.cpu.map(|d| d.as_millis() as u64);
        st.peak_bytes = r.peak;
        // At its limit the kernel had taken all the cache back, and the last growth can
        // have come between two samples.
        st.held_bytes = r.held.filter(|_| r.limit != Some("memory"));
        if self.opts.admission.is_some() {
            st.peak_at_us = r.peak.and(r.ended).map(|at| at.timestamp_micros());
        }
        st.cap_bytes = r.cap;
        st.limit = r.limit.map(String::from);
        st.log_bytes = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        st.status = if r.stopped {
            StepStatus::Stopped
        } else if (r.launched.is_none() && r.error.is_some())
            || matches!(
                r.error.as_deref(),
                Some(crate::store::CARGO_CACHE_MISS | crate::build::HOST_OOM)
            )
        {
            StepStatus::NotRun
        } else if r.error.is_none() && r.exit == Some(0) && r.limit.is_none() {
            StepStatus::Pass
        } else {
            StepStatus::Fail
        };
        st.reason = match (&r.error, r.limit) {
            (Some(e), _) => Some(e.clone()),
            (None, Some("memory")) => Some(format!(
                "reached its {} memory cap",
                crate::cap::format_size(spec.mem_bytes)
            )),
            (None, Some(_)) => Some(format!(
                "reached its {} time limit",
                crate::cap::format_duration(spec.time)
            )),
            _ => None,
        };
        // Artifacts, then the parse (which may read XML reports among them).
        let (reports, left_out) = collect_artifacts(
            exec,
            ws,
            (step, &spec.env),
            self.opts,
            cancel,
            versions,
            &mut st,
        );
        let bytes = read_log(&log);
        if step.parser == crate::ParserKind::Cargo && st.status == StepStatus::Pass {
            st.cargo_pack_empty = std::fs::metadata(&log)
                .is_ok_and(|m| m.len() == bytes.len() as u64)
                && !bytes.split(|&b| b == b'\n').any(|line| {
                    serde_json::from_slice::<serde_json::Value>(line)
                        .is_ok_and(|v| crate::pack::cargo_executable(&v).is_some())
                });
        }
        let parsed = parse::parse(
            step.parser,
            &bytes,
            step.patterns.as_ref(),
            &Reports {
                files: reports
                    .iter()
                    .map(|(n, b)| (n.clone(), b.as_slice()))
                    .collect(),
            },
        );
        #[cfg(target_os = "linux")]
        let parsed = {
            let mut parsed = parsed;
            // An unlaunched step has no guest diagnostics. Finishing a
            // failed mount trial must not run a second trial.
            if r.launched.is_some()
                && ws.job.is_some()
                && exec.kind() == "local"
                && exec.platform() == crate::build::Platform::Linux
                && let Ok(mounts) = crate::exec::mounts::Mounts::for_job(ws, exec)
            {
                if let Some(reason) = &mut st.reason {
                    mounts.restore(reason);
                }
                for item in parsed.errors.iter_mut().chain(&mut parsed.warnings) {
                    if item.source.is_some() {
                        mounts.restore(&mut item.message);
                        if let Some(file) = &mut item.file {
                            mounts.restore(file);
                        }
                    }
                }
                for test in &mut parsed.tests {
                    if test.source.is_some() {
                        mounts.restore(&mut test.message);
                    }
                }
            }
            parsed
        };
        st.cache = parsed.cache.map(String::from);
        if let Some(config) = &step.cxx_cache
            && self.cxx_tools.contains_key(&config.source)
            && let Some(scratch) = &spec.scratch
        {
            st.cxx_cache = ccache::stats(ws, scratch);
            if let Some(counts) = &mut st.cxx_cache {
                counts.seed = self.seed.map(|seed| seed.commit.clone());
            }
        }
        Completion {
            summary: st,
            parsed,
            unreachable: false,
            left_out,
            limit_of_retry: false,
        }
    }
}

pub(crate) fn collect_artifacts(
    exec: &dyn Executor,
    ws: &Workspace,
    (step, env): (&Step, &[(String, String)]),
    opts: &Options,
    cancel: &Cancel,
    versions: &mut BTreeSet<(PathBuf, String)>,
    st: &mut StepSummary,
) -> (Vec<(String, Vec<u8>)>, bool) {
    let mut reports: Vec<(String, Vec<u8>)> = Vec::new();
    let mut left_out = false;
    if step.artifacts.is_empty() {
        return (reports, left_out);
    }
    let log_dir = &opts.log_dir;
    let dest = log_dir.join("artifacts").join(&step.name);
    let below = match opts.artifact_paths {
        true => vec![
            format!("{}/{}", ws.src, step.cwd),
            ws.build.clone(),
            ws.src.clone(),
        ],
        false => Vec::new(),
    };
    let mut spent = crate::exec::Spent::default();
    let mut all = crate::exec::Collected::default();
    let limit = opts.artifact_limit.get();
    let mut tries = crate::exec::Tries::new(opts.waits.clone());
    let mut collect = |seen: &mut BTreeSet<(PathBuf, String)>, kept: &[PathBuf]| {
        let target = crate::exec::ArtifactTarget {
            dir: &dest,
            below: &below,
            kept,
            spent: &mut spent,
            seen,
            limit,
            again: &mut tries,
        };
        let got = exec.collect(ws, &step.cwd, &step.artifacts, env, target, cancel);
        all.also(got.left_out, got.lost);
        let named = got.files.into_iter().map(|p| {
            let rel = p.strip_prefix(log_dir).unwrap_or(&p).display().to_string();
            (rel, p)
        });
        named.collect::<Vec<_>>()
    };
    // What this attempt wrote. Only that can hold its test results.
    let earlier = versions.clone();
    let mut kept = Vec::new();
    for (rel, p) in collect(versions, &[]) {
        if rel.ends_with(".xml") {
            reports.push((rel.clone(), read_log(&p)));
        }
        st.artifacts.push(rel);
        kept.push(p);
    }
    // What the first attempt wrote and a retry left as it was is still
    // the step's artifact, for the pack. A new file of its name goes first.
    if !earlier.is_empty() {
        let mut written = versions.difference(&earlier).cloned().collect();
        let left = collect(&mut written, &kept).into_iter().map(|(rel, _)| rel);
        st.artifacts.extend(left);
    }
    // The next unit to need the file could not tell why it is not there. A step
    // that has failed says so too, beside its own reason.
    let (why, fault) = (all.why(), all.fault());
    if (why.is_some() || fault.is_some())
        && matches!(st.status, StepStatus::Pass | StepStatus::Fail)
    {
        if st.status == StepStatus::Pass {
            left_out = why.is_some();
            // A fault of the host alone is no verdict on the change.
            st.status = if left_out {
                StepStatus::Fail
            } else {
                StepStatus::NotRun
            };
        }
        let own = st.reason.take();
        let all = [own, why, fault.map(|fault| fault.0)];
        st.reason = Some(all.into_iter().flatten().collect::<Vec<_>>().join("; "));
    }
    (reports, left_out)
}
