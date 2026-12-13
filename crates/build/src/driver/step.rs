//! Preparation, execution and parsing of an individual recipe step.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::{Options, read_log};
use crate::exec::{Cancel, Executor, HostError, StepSpec, Workspace, expand_vars};
use crate::parse::{self, Parsed, Reports};
use crate::recipe::{Need, Recipe, Step, sdk_var};
use crate::selection::{CHANGED_ALL_ENV, CHANGED_ENV, Offer};
use hgl_ai_proto::build::{FailedAttempt, StepStatus, StepSummary};

pub(super) struct StepContext<'a> {
    pub exec: &'a dyn Executor,
    pub ws: &'a Workspace,
    /// Captured before the first step, even if a command later moves HEAD.
    pub tree: Option<String>,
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
                        return Err(HostError::Failed(crate::request::missing_sdk_reason(n)));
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
        if let Some(admission) = &self.opts.admission {
            admission.bound_jobs(&mut env);
        }
        Ok(StepSpec {
            limit_slice: self
                .opts
                .admission
                .as_ref()
                .is_some_and(|a| a.host.allows_slices),
            scratch: Some(scratch),
            cargo: self.opts.cargo.clone(),
            name: step.name.clone(),
            script: step
                .run_for(exec.platform())
                .expect("planned steps run here")
                .to_string(),
            cwd: step.cwd.clone(),
            env,
            mem_bytes: step.memcap_bytes(),
            time: step.time_limit(),
            address_limit: step.address_limit.unwrap_or(true),
            macos_debug: step.macos_debug.unwrap_or(false),
        })
    }

    fn retry_inputs_match(&self) -> bool {
        let Some(tree) = self.tree.as_deref() else {
            // Local iterations can start with uncommitted edits. A gate must
            // always have a verified tree.
            return !self.opts.gate;
        };
        // Check both the worktree and index against the original object, not
        // the current HEAD. Never reset the caller's checkout to make it pass.
        [false, true].into_iter().all(|cached| {
            let mut args = vec![
                "--no-replace-objects",
                "diff",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=untracked",
            ];
            if cached {
                args.push("--cached");
            }
            args.extend([tree, "--"]);
            self.exec.git(&self.ws.src, &args).is_ok_and(|out| out.ok)
        })
    }

    pub fn execute(
        &self,
        step: &Step,
        spec: StepSpec,
        st: StepSummary,
        cancel: &Cancel,
    ) -> Completion {
        // Both attempts own the same permit, checkout and environment. Only the
        // final result reaches the scheduler's dependency and fail-fast decisions.
        let mut versions = BTreeSet::new();
        let mut first = self.attempt(step, &spec, st.clone(), cancel, &mut versions);
        if first.summary.status != StepStatus::Fail
            || first.summary.limit.is_some()
            || cancel.is_cancelled()
        {
            return first;
        }
        if !self.retry_inputs_match() {
            first.summary.reason =
                Some("retry refused: tracked inputs changed or could not be verified".into());
            return first;
        }
        if cancel.is_cancelled() {
            return first;
        }
        // Keep STEP.log as the source of final diagnostic ranges for old clients.
        // '@' is outside the recipe step alphabet. A start error can leave no log.
        let earlier = self.opts.log_dir.join(format!("{}@first.log", step.name));
        if let Err(e) = std::fs::rename(self.log(step), earlier)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            first.summary.reason = Some(format!("could not save the first log for retry: {e}"));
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
        let mut done = self.attempt(step, &spec, retry, cancel, &mut versions);
        let result = &mut done.summary;
        if result.status == StepStatus::Pass && !self.retry_inputs_match() {
            result.status = StepStatus::Fail;
            result.reason = Some("retry changed tracked inputs or could not verify them".into());
        }
        result.flaky = result.status == StepStatus::Pass;
        result.wall_ms = result.wall_ms.saturating_add(failed.wall_ms);
        result.cpu_ms = result
            .cpu_ms
            .zip(failed.cpu_ms)
            .map(|(a, b)| a.saturating_add(b));
        result.peak_bytes = result.peak_bytes.max(failed.peak_bytes);
        done
    }

    fn attempt(
        &self,
        step: &Step,
        spec: &StepSpec,
        mut st: StepSummary,
        cancel: &Cancel,
        versions: &mut BTreeSet<(PathBuf, String)>,
    ) -> Completion {
        let exec = self.exec;
        let ws = self.ws;
        let log_dir = &self.opts.log_dir;
        let log = self.log(step);
        let r = exec.run_step(ws, spec, &log, cancel);
        if r.unreachable {
            st.status = StepStatus::Stopped;
            st.reason = Some("the remote dropped".into());
            return Completion {
                summary: st,
                parsed: Parsed::default(),
                unreachable: true,
            };
        }
        st.exit = r.exit;
        st.wall_ms = r.wall.as_millis() as u64;
        st.cpu_ms = r.cpu.map(|d| d.as_millis() as u64);
        st.peak_bytes = r.peak;
        st.cap_bytes = r.cap;
        st.limit = r.limit.map(String::from);
        st.log_bytes = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        st.status = if r.stopped {
            StepStatus::Stopped
        } else if r.error.as_deref() == Some(crate::store::CARGO_CACHE_MISS) {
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
        Completion {
            summary: st,
            parsed,
            unreachable: false,
        }
    }
}
