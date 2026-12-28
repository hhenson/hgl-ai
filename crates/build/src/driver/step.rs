//! Preparation, execution and parsing of an individual recipe step.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

use super::{Options, read_log, test_retry};
use crate::exec::local::ccache;
use crate::exec::{Cancel, Executor, HostError, StepRun, StepSpec, Workspace, expand_vars};
use crate::parse::{self, Parsed, Reports};
use crate::recipe::{Need, Recipe, Step, sdk_var};
use crate::selection::{CHANGED_ALL_ENV, CHANGED_ENV, Offer};
use hgl_ai_proto::build::{FailedAttempt, StepStatus, StepSummary};

pub(super) struct StepContext<'a> {
    pub seed: Option<&'a ccache::Seed>,
    pub cxx_tools: BTreeMap<String, crate::exec::CxxTools>,
    pub started: std::time::Instant,
    pub selected_sdk: Option<(String, String)>,
    pub builder_job: bool,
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
}

impl Completion {
    fn verification_failed(&mut self, check: StepRun) {
        self.unreachable = check.unreachable;
        self.summary.limit = check.limit.map(String::from);
        self.summary.status = if check.stopped || check.unreachable {
            StepStatus::Stopped
        } else {
            StepStatus::Fail
        };
        self.summary.reason =
            Some("retry refused: tracked inputs changed or could not be verified".into());
    }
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
        // Use the prepared commit even for manual steps. Only a local PR build
        // gets its base from the trigger (--pr-base). Reserve the variable so a
        // missing base cannot inherit one from the builder or the recipe.
        if step.requires_base() {
            let base = match (&self.ws.base_sha, &self.opts.trigger) {
                (Some(sha), _) => Some(sha),
                (None, super::Trigger::PullRequest { base, .. }) if !self.builder_job => {
                    base.as_ref()
                }
                _ => None,
            };
            // A nonempty sentinel survives Windows PowerShell's environment handling.
            let sha = base.filter(|s| hgl_ai_proto::check_head(s).is_ok());
            paths.push((
                "HGL_AI_BASE_SHA".into(),
                sha.cloned().unwrap_or_else(|| "none".into()),
            ));
        }
        if exec.platform() == hgl_ai_proto::build::Platform::Windows {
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
        for (k, v) in self.recipe.env.iter().chain(&step.env) {
            if reserved(k) {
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
        env.push((CHANGED_ENV.into(), under));
        env.push((CHANGED_ALL_ENV.into(), all));
        // Keep the recipe on the selected release even if an earlier step
        // edits the checkout or a cached compiler's copy of HGRAPH_TAG.
        if let Some((tag, _)) = &self.selected_sdk {
            env.retain(|(key, _)| key != "HGL_AI_HGRAPH_TAG");
            env.push(("HGL_AI_HGRAPH_TAG".into(), tag.clone()));
        }
        env.retain(|(k, _)| k != super::POOLED_ENV);
        if self.opts.admission.is_some() {
            env.push((super::POOLED_ENV.into(), "1".into()));
        } else {
            super::capacity::unpooled(step, exec.kind() == "local", &mut env);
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
                if exec.platform() == hgl_ai_proto::build::Platform::Macos {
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

    pub fn execute(
        &self,
        step: &Step,
        spec: StepSpec,
        st: StepSummary,
        cancel: &Cancel,
        retrying: impl FnOnce(),
    ) -> Completion {
        let cancel = &cancel.for_worker(self.build_stop);
        let mut spec = spec;
        let selective = step
            .env
            .get(test_retry::MODE)
            .is_some_and(|value| value == "1");
        spec.env
            .retain(|(k, _)| !k.eq_ignore_ascii_case(test_retry::TARGETS));
        let mut versions = BTreeSet::new();
        let run = self.exec.run_step(self.ws, &spec, &self.log(step), cancel);
        let mut first = self.finish(step, &spec, st.clone(), cancel, &mut versions, run);
        if first.summary.status != StepStatus::Fail
            || first.summary.limit.is_some()
            || cancel.is_cancelled()
        {
            return first;
        }
        let mut retry_spec = spec.clone();
        if selective {
            let log = read_log(&self.log(step));
            let targets = (matches!(first.summary.exit, Some(1 | 101))
                && first.parsed.errors.is_empty()
                && log.len() as u64 == first.summary.log_bytes)
                .then(|| test_retry::targets(&log))
                .flatten();
            let Some(targets) = targets else {
                let reason = first.summary.reason.get_or_insert_with(String::new);
                if !reason.is_empty() {
                    reason.push_str("; ");
                }
                reason.push_str("no retry: incomplete failed test target evidence");
                return first;
            };
            retry_spec.env.push((test_retry::TARGETS.into(), targets));
        }
        // Verification and the second execution share a fresh attempt budget.
        retrying();
        if cancel.is_cancelled() {
            return first;
        }
        let started = Instant::now();
        if let Err(check) = self.verify_retry(&spec, cancel, started) {
            first.verification_failed(*check);
            return first;
        }
        if cancel.is_cancelled() {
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
        retry_spec.time = spec.time.saturating_sub(started.elapsed());
        let run = if retry_spec.time.is_zero() {
            StepRun {
                limit: Some("time"),
                ..Default::default()
            }
        } else {
            self.exec
                .run_step(self.ws, &retry_spec, &self.log(step), cancel)
        };
        let refused = selective && run.exit.is_none() && !run.unreachable;
        if run.exit.is_none() && (run.stopped || run.limit.is_some())
            || selective && run.stopped && !run.unreachable
            || refused
        {
            // A launch refused after rotation is not a second execution.
            if saved && let Err(e) = std::fs::rename(&earlier, self.log(step)) {
                first.summary.reason = Some(format!("could not restore the first log: {e}"));
                return first;
            }
            first.summary.limit = run.limit.map(String::from);
            if run.stopped {
                if !selective || self.build_stop.is_cancelled() {
                    first.summary.status = StepStatus::Stopped;
                }
                first.summary.reason = Some("the retry was stopped".into());
            } else if refused && run.limit.is_none() {
                first.summary.reason = Some("the retry could not run".into());
            }
            return first;
        }
        let failed = first.summary;
        let mut retry = st;
        retry.first_attempt = Some(Box::new(FailedAttempt {
            exit: failed.exit,
            reason: failed.reason,
            wall_ms: failed.wall_ms,
            log_bytes: failed.log_bytes,
            errors: first.parsed.errors.len() as u64,
            warnings: first.parsed.warnings.len() as u64,
            artifacts: failed.artifacts,
        }));
        let mut done = self.finish(step, &retry_spec, retry, cancel, &mut versions, run);
        let result = &mut done.summary;
        result.flaky = result.status == StepStatus::Pass;
        result.wall_ms = result.wall_ms.saturating_add(failed.wall_ms);
        result.cpu_ms = result
            .cpu_ms
            .zip(failed.cpu_ms)
            .map(|(a, b)| a.saturating_add(b));
        result.peak_bytes = result.peak_bytes.max(failed.peak_bytes);
        // The step's place on the build timeline is its first launch.
        result.start_offset_ms = failed.start_offset_ms.or(result.start_offset_ms);
        // The first attempt warms the target for the retry: report the cache the
        // step started from, so a cold build stays a miss.
        result.cache = failed.cache.or(result.cache.take());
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
        let log_dir = &self.opts.log_dir;
        let log = self.log(step);
        st.start_offset_ms = r
            .launched
            .map(|t| t.saturating_duration_since(self.started).as_millis() as u64);
        // Even a lost execution can have produced a partial log.
        st.wall_ms = r.wall.as_millis() as u64;
        st.log_bytes = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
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
            };
        }
        st.exit = r.exit;
        st.cpu_ms = r.cpu.map(|d| d.as_millis() as u64);
        st.peak_bytes = r.peak;
        st.cap_bytes = r.cap;
        st.limit = r.limit.map(String::from);
        st.status = if r.stopped {
            StepStatus::Stopped
        } else if matches!(
            r.error.as_deref(),
            Some(crate::store::CARGO_CACHE_MISS | hgl_ai_proto::build::HOST_OOM)
        ) {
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
                hgl_ai_cap::format_size(spec.mem_bytes)
            )),
            (None, Some(_)) => Some(format!(
                "reached its {} time limit",
                hgl_ai_cap::format_duration(spec.time)
            )),
            _ => None,
        };
        // Artifacts, then the parse (which may read XML reports among them).
        let mut reports: Vec<(String, Vec<u8>)> = Vec::new();
        if !step.artifacts.is_empty() {
            let stem = if st.first_attempt.is_some() {
                format!("{}@retry", step.name)
            } else {
                step.name.clone()
            };
            let dest = log_dir.join("artifacts").join(stem);
            let target = crate::exec::ArtifactTarget {
                dir: &dest,
                seen: versions,
            };
            for p in exec.collect(ws, &step.cwd, &step.artifacts, &spec.env, target, cancel) {
                let rel = p
                    .strip_prefix(log_dir)
                    .map(|r| r.display().to_string())
                    .unwrap_or_else(|_| p.display().to_string());
                if rel.ends_with(".xml") {
                    reports.push((rel.clone(), read_log(&p)));
                }
                st.artifacts.push(rel);
            }
        }
        let bytes = read_log(&log);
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
        }
    }
}
