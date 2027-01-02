//! Preparation, execution and parsing of an individual recipe step.
#[cfg(all(unix, test, feature = "integration"))]
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use super::{Options, read_log, test_retry};
use crate::build::{FailedAttempt, StepStatus, StepSummary};
use crate::exec::{
    ArtifactVersions, Cancel, Executor, HostError, StepRun, StepSpec, Workspace, step_value,
};
use crate::parse::{self, Parsed, Reports};
use crate::recipe::{Need, Recipe, Step, sdk_var};

const INCOMPLETE_XML: &str = "incomplete XML reports for verdict";
const INCOMPLETE_OUTPUT: &str = "incomplete test output for verdict";

fn uses_xml(step: &Step) -> bool {
    use crate::ParserKind::{Catch2, Junit};
    matches!(step.parser, Junit | Catch2)
}

pub(super) struct StepContext<'a> {
    pub started: std::time::Instant,
    pub exec: &'a dyn Executor,
    pub ws: &'a Workspace,
    pub build_stop: &'a Cancel,
    pub recipe: &'a Recipe,
    pub opts: &'a Options,
    pub build_env: Vec<(String, String)>,
    pub scratch_root: String,
}

pub(super) struct Completion {
    pub summary: StepSummary,
    pub parsed: Parsed,
    pub unreachable: bool,
    /// The host ran out of memory in some attempt, whatever the row says.
    pub host_oom: bool,
    pub(super) output_incomplete: bool,
    /// This host lacks what the step needs, which stops no other step.
    pub(super) blocked: bool,
    /// One range per invocation with saved child output in `STEP.log`.
    /// Adjacent ranges stay separate so parsing ends at each invocation boundary.
    pub child_ranges: Vec<std::ops::Range<u64>>,
}

/// One execution of a step: its workspace, and its command there.
struct Attempt {
    ws: Workspace,
    spec: StepSpec,
    /// It has a workspace of its own. The shared one holds no evidence of it.
    own: bool,
}

impl Attempt {
    /// Only to report an attempt that got no workspace.
    fn shared(ws: &Workspace, spec: &StepSpec) -> Self {
        Self {
            ws: ws.clone(),
            spec: spec.clone(),
            own: false,
        }
    }
}

impl StepSummary {
    // The supervisor can measure a reaped process even when cap's result
    // was lost. Record these observations before classifying the attempt.
    fn record_measurements(&mut self, run: &StepRun, log: &std::path::Path) {
        self.wall_ms = run.wall.as_millis() as u64;
        self.cpu_ms = run.cpu.map(|cpu| cpu.as_millis() as u64);
        self.peak_bytes = run.peak;
        self.cap_bytes = run.cap;
        self.log_bytes = std::fs::metadata(log).map_or(0, |m| m.len());
    }

    fn include_first_measurements(&mut self, first: &StepSummary) {
        self.wall_ms = self.wall_ms.saturating_add(first.wall_ms);
        self.cpu_ms = match (first.cpu_ms, self.cpu_ms) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
        self.peak_bytes = self.peak_bytes.max(first.peak_bytes);
        self.cap_bytes = first.cap_bytes.or(self.cap_bytes);
        self.start_offset_ms = first.start_offset_ms.or(self.start_offset_ms);
        // The first attempt can warm the target for its retry.
        if first.cache.is_some() {
            self.cache.clone_from(&first.cache);
        }
    }
}

impl Completion {
    /// The XML reports it gave: the files, and what its log held inline.
    fn xml_reports(&self, step: &Step) -> usize {
        if !uses_xml(step) {
            return 0;
        }
        let saved = self.summary.artifacts.iter();
        // Each standalone suite of the log is a report. Cases of a log that ends
        // inside a suite are still one.
        let inline = self.parsed.tests.iter().any(|t| t.source.is_none());
        let inline = (self.parsed.inline_suites as usize).max(usize::from(inline));
        saved.filter(|p| p.ends_with(".xml")).count() + inline
    }

    /// The pass that a selected step gets for an attempt that gave no test: it
    /// shows nothing, so one that is judged not a pass takes it back.
    fn made_up_pass(&self, step: &Step, selected: bool) -> bool {
        selected
            && uses_xml(step)
            && self.summary.status == StepStatus::Pass
            && self.parsed.tests.is_empty()
            && self.parsed.unnamed == (1, 0, 0)
    }

    fn take_first_attempt(&mut self) -> Box<FailedAttempt> {
        Box::new(FailedAttempt {
            exit: self.summary.exit,
            reason: self.summary.reason.take(),
            wall_ms: self.summary.wall_ms,
            log_bytes: self.summary.log_bytes,
            errors: self.parsed.errors.len() as u64,
            warnings: self.parsed.warnings.len() as u64,
            artifacts: std::mem::take(&mut self.summary.artifacts),
        })
    }

    // The log moved but the artifacts did not. Keep both inventories
    // accurate even if the retry never reached the parser.
    fn rotation_failed(
        mut self,
        mut retry: StepSummary,
        log: &std::path::Path,
        run: &StepRun,
        reason: String,
    ) -> Self {
        let saved = format!("{}@first", retry.name);
        retry.first_attempt = Some(self.take_first_attempt());
        retry.status = StepStatus::NotRun;
        retry.reason = Some(reason);
        retry.exit = run.exit;
        retry.record_measurements(run, log);
        retry.limit = run.limit.map(String::from);
        retry.include_first_measurements(&self.summary);
        for test in &mut self.parsed.tests {
            test.source.get_or_insert_with(|| saved.clone());
        }
        for finding in self
            .parsed
            .errors
            .iter_mut()
            .chain(&mut self.parsed.warnings)
        {
            finding.source.get_or_insert_with(|| saved.clone());
        }
        self.summary = retry;
        self.unreachable = run.unreachable;
        self
    }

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

    /// The step's file is not the joined output that the ranges refer to. Name no log,
    /// so that no reader takes other bytes for them.
    fn log_lost(&mut self) {
        self.summary.log = None;
        self.summary.log_bytes = 0;
        self.child_ranges.clear();
        for t in self.parsed.tests.iter_mut().filter(|t| t.source.is_none()) {
            (t.start, t.end) = (0, 0);
        }
        let found = self.parsed.errors.iter_mut();
        for f in found.chain(&mut self.parsed.warnings) {
            if f.source.is_none() {
                (f.start, f.end) = (0, 0);
            }
        }
    }

    /// Add `why` there is no result of a retry to this result of the first attempt.
    fn no_retry(&mut self, why: &str) {
        let reason = &mut self.summary.reason;
        let failed = reason.take().map(|r| format!("{r}; ")).unwrap_or_default();
        *reason = Some(format!("{failed}{why}"));
    }

    /// The first attempt's failure stands when a stop cuts off its retry. Only a stop of
    /// the whole run leaves the step without a verdict.
    fn retry_stopped(&mut self, run: bool) {
        if run {
            self.summary.status = StepStatus::Stopped;
        }
        self.no_retry("the retry was stopped");
    }
}

/// The compilers that `step` itself names in `CC` and `CXX`, as its `env` has them. The
/// recipe's variables for all steps do not say that this one compiles.
fn named_compilers<'a>(
    step: &'a Step,
    env: &'a [(String, String)],
) -> impl Iterator<Item = (&'static str, &'a str)> {
    ["CC", "CXX"].into_iter().filter_map(move |name| {
        step.env.get(name)?;
        let (_, tool) = env.iter().rev().find(|(key, _)| key == name)?;
        Some((name, tool.as_str()))
    })
}

/// hgl-ai#6124: this step has no `tool:` need for its compiler.
#[test]
fn the_compilers_of_the_slow_mac_step_are_known() {
    let recipe = super::compiler_recipe();
    let mut steps = recipe.steps.iter();
    let step = steps.find(|s| s.name == "macos-sdk-plain").unwrap();
    let env: Vec<_> = step.env.clone().into_iter().collect();
    let named: Vec<_> = named_compilers(step, &env).collect();
    assert_eq!(named, [("CC", "clang"), ("CXX", "clang++")]);
}

impl StepContext<'_> {
    pub fn log(&self, step: &Step) -> PathBuf {
        self.opts.log_dir.join(format!("{}.log", step.name))
    }

    /// The first program that the step needs and the executor cannot use here, as the
    /// step's reason.
    pub fn blocked(&self, step: &Step, spec: &StepSpec, cancel: &Cancel) -> Option<String> {
        spec.tools.iter().find_map(|(need, tool)| {
            self.exec
                .tool_blocked(tool, &spec.env, &self.log(step), cancel)
                .map(|why| format!("needs {need}: {why}"))
        })
    }

    /// Set up one attempt. Its paths take the place of the shared ones.
    fn attempt(&self, spec: &StepSpec, cancel: &Cancel) -> Result<Attempt, Box<StepRun>> {
        match self.exec.attempt(self.ws, spec, cancel) {
            Ok(ws) => {
                let mut spec = spec.clone();
                for (_, value) in &mut spec.env {
                    *value = self.ws.rebase(&ws, value);
                }
                Ok(Attempt {
                    ws,
                    spec,
                    own: true,
                })
            }
            Err(e) => {
                let (why, unreachable) = match e {
                    HostError::Unreachable(why) => (why, true),
                    HostError::Failed(why) => (why, false),
                };
                Err(Box::new(StepRun {
                    stopped: cancel.is_cancelled(),
                    unreachable,
                    error: Some(format!("could not prepare a clean workspace: {why}")),
                    ..Default::default()
                }))
            }
        }
    }

    /// The reports that are in a workspace before its attempt runs. They
    /// cannot judge that attempt.
    fn inherited(
        &self,
        step: &Step,
        attempt: &Attempt,
        cancel: &Cancel,
    ) -> std::io::Result<ArtifactVersions> {
        let mut seen = ArtifactVersions::default();
        if !step.artifacts.is_empty() {
            let copies = tempfile::tempdir_in(&self.opts.log_dir)?;
            let target = crate::exec::ArtifactTarget {
                before: true,
                dir: copies.path(),
                seen: &mut seen,
                limit: self.opts.artifact_limit,
            };
            let env = &attempt.spec.env;
            self.exec
                .collect(&attempt.ws, &step.cwd, &step.artifacts, env, target, cancel);
        }
        Ok(seen)
    }

    /// `after` names the steps of this run whose changes the step builds on.
    pub fn prepare(
        &self,
        index: usize,
        step: &Step,
        after: Vec<String>,
    ) -> Result<StepSpec, HostError> {
        let exec = self.exec;
        let scratch = crate::exec::step_tmp(&self.scratch_root, index);
        let paths = [
            ("TMPDIR".to_owned(), scratch.clone()),
            ("TMP".to_owned(), scratch.clone()),
            ("TEMP".to_owned(), scratch.clone()),
            ("HOME".to_owned(), crate::exec::step_home(&scratch)),
        ];
        let reserved = |key: &str| paths.iter().any(|(k, _)| key.eq_ignore_ascii_case(k));
        let mut env = self.build_env.clone();
        let resource = |key: &str| key.starts_with("HGL_AI_RESOURCE_");
        let skipped_env = |key: &str| {
            matches!(
                key,
                "HGL_AI_BUILD_COLD" | "HGL_AI_RECORD" | "HGL_AI_REUSE_DIR"
            ) || reserved(key)
                || resource(key)
        };
        env.retain(|(key, _)| !reserved(key) && !resource(key));
        env.extend_from_slice(&paths);
        #[cfg(unix)]
        {
            use crate::lane::reuse::VAR;
            env.retain(|(k, _)| k != VAR);
            let wants_reuse = self
                .recipe
                .env
                .iter()
                .filter(|(k, _)| !step.env.contains_key(*k))
                .chain(&step.env)
                .filter(|(k, _)| !skipped_env(k))
                .any(|(_, v)| matches!(v.as_str(), "$HGL_AI_REUSE_DIR" | "${HGL_AI_REUSE_DIR}"));
            if self.opts.reuse.is_some() && wants_reuse {
                env.push((VAR.into(), format!("{scratch}/reuse")));
            }
        }
        for n in exec.sdk_names() {
            if let Some(p) = exec.sdk(&n) {
                env.push((sdk_var(&n), p));
            }
        }
        let mut resources = Vec::new();
        let mut sdks = Vec::new();
        let mut tools = Vec::new();
        for need in step.needs() {
            match &need {
                Need::Step(_) => {} // The coordinator checks planned prerequisites.
                Need::Resource(name, _) => {
                    let var = format!("HGL_AI_RESOURCE_{}", name.to_ascii_uppercase());
                    if let Some(item) = self.opts.resources.get(&need.to_string()) {
                        if let Some(dir) = &item.directory {
                            env.push((var, dir.path().display().to_string()));
                        }
                        resources.push(item.clone());
                    }
                }
                Need::Sdk(n) => match exec.sdk(n) {
                    Some(p) => {
                        env.push((sdk_var(n), p));
                        sdks.push(n.clone());
                    }
                    None => {
                        let why = format!("needs {need}: set its prefix in [tester.sdk]");
                        return Err(HostError::Failed(why));
                    }
                },
                Need::Source(_) | Need::Git(_) => {
                    return Err(HostError::Failed("test runs have no source".into()));
                }
                Need::Tool(t) => match exec.has_tool(t) {
                    Ok(true) => tools.push((need.to_string(), t.clone())),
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
            if skipped_env(k) {
                continue;
            }
            if let Some(v) = step_value(v, &env) {
                env.push((k.clone(), v));
            } else {
                env.retain(|(key, _)| key != k);
            }
        }
        let named = named_compilers(step, &env);
        tools.extend(named.map(|(name, tool)| (format!("{name}={tool}"), tool.to_owned())));
        let script = step
            .run_for(exec.platform())
            .expect("planned steps run here")
            .to_owned();
        Ok(StepSpec {
            #[cfg(unix)]
            reuse: None,
            #[cfg(unix)]
            final_output_only: self
                .opts
                .program_ids
                .as_ref()
                .is_some_and(|ids| ids.contains_key(&step.name)),
            log_budget: crate::exec::launch::PIPED_LOG_BYTES,
            slice: Default::default(),
            limit_slice: self
                .opts
                .admission
                .as_ref()
                .is_some_and(|a| a.host.allows_slices),
            track_profile: false,
            scratch: Some(scratch),
            after,
            name: step.name.clone(),
            script,
            cwd: step.cwd.clone(),
            env,
            tools,
            mem_bytes: step.memcap_bytes(),
            time: step.time_limit(),
            address_limit: step.address_limit.unwrap_or(true),
            pooled: self.opts.admission.is_some(),
            sockets: step.sockets,
            terminal: step.terminal,
            sdks,
            resources,
            macos_debug: step.macos_debug.unwrap_or(false),
        })
    }

    fn verify_retry(
        &self,
        spec: &StepSpec,
        cancel: &Cancel,
        started: Instant,
    ) -> Result<(), Box<StepRun>> {
        if cancel.is_cancelled() {
            return Err(Box::new(StepRun {
                stopped: true,
                ..Default::default()
            }));
        }
        let verified = self.exec.verify_retry();
        if cancel.is_cancelled() {
            return Err(Box::new(StepRun {
                stopped: true,
                ..Default::default()
            }));
        }
        if !verified {
            return Err(Box::new(StepRun::default()));
        }
        if started.elapsed() >= spec.time {
            return Err(Box::new(StepRun {
                limit: Some("time"),
                ..Default::default()
            }));
        }
        Ok(())
    }

    pub fn execute(
        &self,
        step: &Step,
        spec: StepSpec,
        st: StepSummary,
        cancel: &Cancel,
        retrying: impl FnOnce(),
    ) -> Completion {
        let mut spec = spec;
        spec.env
            .retain(|(k, _)| !k.eq_ignore_ascii_case(test_retry::IDS));
        if let Some([id]) = self
            .opts
            .program_ids
            .as_ref()
            .and_then(|ids| ids.get(&step.name))
            .map(Vec::as_slice)
            .filter(|_| step.env.get(test_retry::MODE).is_some_and(|v| v == "1"))
        {
            spec.env
                .push((test_retry::IDS.into(), serde_json::json!([id]).to_string()));
        }
        #[cfg(unix)]
        if let Some(store) = &self.opts.reuse
            && let Some(scratch) = &spec.scratch
            && spec.env.iter().any(|(k, _)| k == crate::lane::reuse::VAR)
        {
            spec.reuse = Some(std::sync::Arc::new(store.view(
                PathBuf::from(scratch).join("reuse"),
                std::time::SystemTime::now(),
            )));
        }
        let mut done = self.attempts(step, &spec, st, cancel, retrying);
        if done.summary.status == StepStatus::Fail {
            super::failed::tell(self.opts, &self.log(step), &mut done);
        }
        // Without proof that the attempt ended, its workspace is still in use.
        if !done.unreachable {
            #[cfg(unix)]
            if let Some(view) = &spec.reuse {
                view.finish(done.summary.status == StepStatus::Pass, cancel);
            }
            let needed = Need::Step(step.name.clone());
            let keep = done.summary.status == StepStatus::Pass
                && self
                    .recipe
                    .steps
                    .iter()
                    .any(|s| s.needs().contains(&needed));
            done.summary.unchanged = self.exec.settle(&spec, keep);
        }
        done
    }

    fn attempts(
        &self,
        step: &Step,
        spec: &StepSpec,
        st: StepSummary,
        cancel: &Cancel,
        retrying: impl FnOnce(),
    ) -> Completion {
        let cancel = &cancel.for_worker(self.build_stop);
        let mut versions = ArtifactVersions::default();
        let ready = self.attempt(spec, cancel).and_then(|at| {
            // A report that a prerequisite wrote judges no attempt, not even the first.
            if self.opts.times > 1 || uses_xml(step) {
                versions = self.inherited(step, &at, cancel).map_err(|e| StepRun {
                    error: Some(format!("could not list the reports before a run: {e}")),
                    ..Default::default()
                })?;
                // Other files that a single run was given are still its artifacts.
                if self.opts.times == 1 {
                    versions.hand_on_others();
                }
            }
            Ok(at)
        });
        let (at, run) = match ready {
            Ok(at) => {
                let run = self
                    .exec
                    .run_step(&at.ws, &at.spec, &self.log(step), cancel);
                (at, run)
            }
            Err(run) => (Attempt::shared(self.ws, spec), *run),
        };
        let absent = run.absent;
        let final_missing = run.packed_final_missing;
        let mut first = self.finish(step, &at, st.clone(), cancel, &mut versions, run, 1);
        if let Some(ids) = &self.opts.program_ids {
            if absent || (final_missing && ids.contains_key(&step.name)) {
                first.summary.status = StepStatus::NotRun;
            } else if let Some(names) = ids.get(&step.name)
                && step.env.get(test_retry::MODE).is_some_and(|v| v == "1")
            {
                // A report can only establish the exact ID sent to this runner.
                let [id] = names.as_slice() else {
                    first.summary.status = StepStatus::NotRun;
                    return first;
                };
                let log = read_log(&self.log(step));
                let report = first
                    .child_ranges
                    .first()
                    .filter(|_| !first.output_incomplete)
                    .and_then(|range| log.get(..range.end as usize))
                    .and_then(test_retry::report)
                    .filter(|results| results.len() == 1);
                first.summary.status = match (
                    first.summary.status,
                    report.and_then(|r| r.get(id).copied()),
                ) {
                    (StepStatus::Pass, Some(true)) => StepStatus::Pass,
                    (StepStatus::Fail, Some(false)) => StepStatus::Fail,
                    _ => StepStatus::NotRun,
                };
            }
            return first;
        }
        if absent {
            return first;
        }
        // An explicit count requests exactly that many executions. Keep
        // failures visible even when a later repetition passes.
        if self.opts.times > 1 {
            let logs = self.log(step);
            // The most reports that any repetition wrote. A repetition that passed with
            // fewer is not a pass (hgl-ai#3184), whichever order they came in.
            let mut most = first.xml_reports(step);
            let selected = self.opts.only.is_some();
            // Each passing repetition: its reports, and whether its pass was made up.
            let mut passed = Vec::new();
            if first.summary.status == StepStatus::Pass {
                passed.push((most, first.made_up_pass(step, selected)));
            }
            // The row keeps the first failure. Whether to go on is a matter of
            // the latest repetition: one that is inconclusive ends the loop.
            let mut last = first.summary.status;
            // Whether the step's file can hold a later repetition's output alone.
            let mut rewritten = false;
            let mut repeat = || -> std::io::Result<()> {
                let mut joined = tempfile::NamedTempFile::new_in(&self.opts.log_dir)?;
                for n in 1..=self.opts.times {
                    if n > 1 {
                        if cancel.is_cancelled()
                            || first.unreachable
                            || !matches!(last, StepStatus::Pass | StepStatus::Fail)
                        {
                            break;
                        }
                        let (at, run) = match self.attempt(spec, cancel) {
                            Ok(mut at) => {
                                versions = self.inherited(step, &at, cancel)?;
                                at.spec.log_budget =
                                    spec.log_budget.saturating_sub(first.summary.log_bytes);
                                rewritten = true;
                                let run = self.exec.run_step(&at.ws, &at.spec, &logs, cancel);
                                (at, run)
                            }
                            // Nothing ran, so the log is not this repetition's.
                            Err(run) => {
                                rewritten = true;
                                std::fs::write(&logs, [])?;
                                (Attempt::shared(self.ws, spec), *run)
                            }
                        };
                        // Each repetition owns its reports. Preserve relative
                        // offsets into every earlier file, even on name reuse.
                        let mut attempt = st.clone();
                        attempt.artifacts = vec![];
                        let mut next =
                            self.finish(step, &at, attempt, cancel, &mut versions, run, n);
                        // Less evidence than an earlier repetition gave is not
                        // a pass: this one did not write a report. It adds no pass.
                        let wrote = next.xml_reports(step);
                        let made_up = next.made_up_pass(step, selected);
                        if next.summary.status == StepStatus::Pass {
                            if wrote < most {
                                next.summary.status = StepStatus::NotRun;
                                next.summary.reason = Some(INCOMPLETE_XML.into());
                                next.parsed.unnamed.0 -= u64::from(made_up);
                            } else {
                                passed.push((wrote, made_up));
                            }
                        }
                        most = most.max(wrote);
                        let offset = first.summary.log_bytes;
                        first.child_ranges.extend(
                            next.child_ranges
                                .into_iter()
                                .map(|range| range.start + offset..range.end + offset),
                        );
                        parse::shift_offsets(&mut next.parsed, offset);
                        first.parsed.tests.extend(next.parsed.tests);
                        first.parsed.errors.extend(next.parsed.errors);
                        first.parsed.warnings.extend(next.parsed.warnings);
                        first.parsed.unnamed.0 += next.parsed.unnamed.0;
                        first.parsed.unnamed.1 += next.parsed.unnamed.1;
                        first.parsed.unnamed.2 += next.parsed.unnamed.2;
                        first.unreachable = next.unreachable;
                        first.host_oom |= next.host_oom;
                        let row = &mut first.summary;
                        let more = next.summary;
                        row.artifacts.extend(more.artifacts);
                        row.wall_ms += more.wall_ms;
                        row.log_bytes += more.log_bytes;
                        row.peak_bytes = row.peak_bytes.max(more.peak_bytes);
                        row.cpu_ms = row.cpu_ms.zip(more.cpu_ms).map(|(a, b)| a + b);
                        last = more.status;
                        if more.status != StepStatus::Pass && row.status != StepStatus::Fail {
                            row.status = more.status;
                            row.reason = more.reason;
                            row.exit = more.exit;
                            row.limit = more.limit;
                        }
                    }
                    std::io::copy(&mut std::fs::File::open(&logs)?, &mut joined)?;
                }
                // A repetition that passed before one that wrote more was not a pass either.
                let mut lacking = false;
                for &(wrote, made_up) in &passed {
                    if wrote < most {
                        lacking = true;
                        first.parsed.unnamed.0 =
                            first.parsed.unnamed.0.saturating_sub(made_up.into());
                    }
                }
                if lacking && first.summary.status == StepStatus::Pass {
                    first.summary.status = StepStatus::NotRun;
                    first.summary.reason = Some(INCOMPLETE_XML.into());
                }
                joined.persist(&logs)?;
                Ok(())
            };
            // Only a pass needs the joined log. Any other outcome has its reason.
            if let Err(e) = repeat() {
                tracing::warn!(step = %step.name, %e, "repeated test output not saved");
                if rewritten {
                    first.log_lost();
                }
                if first.summary.status == StepStatus::Pass {
                    first.summary.status = StepStatus::NotRun;
                    first.summary.reason = Some(format!("saving repeated test output: {e}"));
                }
            }
            return first;
        }
        if first.summary.status != StepStatus::Fail
            || first.summary.limit.is_some()
            || cancel.is_cancelled()
        {
            return first;
        }
        let mut retry_spec = spec.clone();
        let mut selected = None;
        if step.env.get(test_retry::MODE).is_some_and(|v| v == "1") {
            let log = read_log(&self.log(step));
            let ids = (!first.output_incomplete && first.summary.exit.is_some_and(|n| n != 0))
                .then(|| first.child_ranges.first())
                .flatten()
                .and_then(|range| log.get(..range.end as usize))
                .and_then(test_retry::failures);
            let Some(ids) = ids else {
                first.no_retry("incomplete failed test program evidence");
                return first;
            };
            let Ok(value) = serde_json::to_string(&ids) else {
                first.no_retry("could not encode failed test programs");
                return first;
            };
            if value.len() > 8192 {
                first.no_retry("too many failed test programs to select");
                return first;
            }
            retry_spec.env.push((test_retry::IDS.into(), value));
            selected = Some(ids);
        }
        // Verification and the second execution share a fresh attempt budget.
        retrying();
        if cancel.is_cancelled() {
            first.no_retry("the retry was stopped");
            let stopped = StepRun {
                stopped: true,
                ..Default::default()
            };
            self.append_retry_stop(step, spec, &stopped, &mut first);
            return first;
        }
        let started = Instant::now();
        if let Err(check) = self.verify_retry(spec, cancel, started) {
            if check.stopped && !check.unreachable {
                first.retry_stopped(self.build_stop.is_cancelled());
                self.append_retry_stop(step, spec, &check, &mut first);
            } else if check.limit.is_some() && !check.unreachable {
                first.summary.limit = check.limit.map(String::from);
                self.append_retry_stop(step, spec, &check, &mut first);
            } else {
                first.verification_failed(*check);
            }
            return first;
        }
        // The first attempt has its result and reports. Its workspace goes.
        let clean = self.attempt(&retry_spec, cancel).and_then(|at| {
            let seen = self.inherited(step, &at, cancel).map_err(|e| StepRun {
                error: Some(format!("could not list the reports before a retry: {e}")),
                ..Default::default()
            })?;
            Ok((at, seen))
        });
        if cancel.is_cancelled() {
            first.no_retry("the retry was stopped");
            let stopped = StepRun {
                stopped: true,
                ..Default::default()
            };
            self.append_retry_stop(step, spec, &stopped, &mut first);
            return first;
        }
        let mut at = match clean {
            Ok((at, seen)) => {
                versions = seen;
                at
            }
            Err(run) => {
                first.unreachable = run.unreachable;
                first.summary.reason = run.error.map(|e| format!("no retry: {e}"));
                return first;
            }
        };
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
        at.spec.log_budget = spec.log_budget.saturating_sub(first.summary.log_bytes);
        at.spec.time = spec.time.saturating_sub(started.elapsed());
        let run = if at.spec.time.is_zero() {
            StepRun {
                limit: Some("time"),
                ..Default::default()
            }
        } else {
            self.exec
                .run_step(&at.ws, &at.spec, &self.log(step), cancel)
        };
        // A stopped retry has no result, even where cap reports its exit. Nor has a launch
        // refused after rotation.
        let stopped = run.stopped && !run.unreachable;
        let unproven_pass = selected.as_ref().is_some_and(|expected| {
            if run.exit != Some(0) || run.unreachable {
                return false;
            }
            let log = self.log(step);
            let bytes = read_log(&log);
            let end = run.parsed_bytes.unwrap_or(bytes.len() as u64);
            run.output_incomplete
                || std::fs::metadata(&log).map_or(true, |m| m.len() != bytes.len() as u64)
                || bytes
                    .get(..end as usize)
                    .is_none_or(|child| !test_retry::covers(child, expected))
        });
        let refused = selected.is_some() && run.exit.is_none() && !run.unreachable;
        let capped = run.limit.is_some() && (selected.is_some() || run.exit.is_none());
        if stopped || capped || unproven_pass || refused {
            // The first attempt is the step's result, so STEP.log is its log again.
            if saved && let Err(e) = std::fs::rename(&earlier, self.log(step)) {
                return first.rotation_failed(
                    st,
                    &self.log(step),
                    &run,
                    format!("could not restore the first log: {e}"),
                );
            }
            if !saved {
                let _ = std::fs::remove_file(self.log(step));
            }
            let result = &mut first.summary;
            result.limit = run.limit.map(String::from);
            if stopped || capped || unproven_pass {
                result.wall_ms = result.wall_ms.saturating_add(run.wall.as_millis() as u64);
            }
            if stopped {
                first.retry_stopped(self.build_stop.is_cancelled());
            }
            if unproven_pass {
                first.no_retry("the repeat did not report all selected programs passing");
            } else if refused && !stopped && run.limit.is_none() {
                first.no_retry("the repeat could not run");
            }
            self.append_retry_stop(step, spec, &run, &mut first);
            return first;
        }
        let saved = format!("{}@first", step.name);
        let saved_path = |path: &str| {
            path.replacen(
                &format!("artifacts/{}/", step.name),
                &format!("artifacts/{saved}/"),
                1,
            )
        };
        if !first.summary.artifacts.is_empty() {
            let root = self.opts.log_dir.join("artifacts");
            if let Err(e) = std::fs::rename(root.join(&step.name), root.join(&saved)) {
                return first.rotation_failed(
                    st,
                    &self.log(step),
                    &run,
                    format!("saving first attempt: {e}"),
                );
            }
            for path in &mut first.summary.artifacts {
                *path = saved_path(path);
            }
        }
        let mut retry = st;
        retry.first_attempt = Some(first.take_first_attempt());
        let failed = first.summary;
        let mut done = self.finish(step, &at, retry, cancel, &mut versions, run, 1);
        let result = &mut done.summary;
        // A successful process exit alone cannot overturn a reported failure.
        // Only fresh artifacts or this invocation's inline XML reach the parser.
        let uses_xml = uses_xml(step);
        if uses_xml
            && result.status == StepStatus::Pass
            && !first.parsed.xml_failures_covered_by(&done.parsed)
        {
            result.status = StepStatus::NotRun;
            result.reason = Some("incomplete or ambiguous XML evidence for retry".into());
        } else if !uses_xml && result.status == StepStatus::Pass && first.output_incomplete {
            result.status = StepStatus::NotRun;
            result.reason = Some(INCOMPLETE_OUTPUT.into());
        }
        if uses_xml && (result.status == StepStatus::NotRun || done.unreachable) {
            // Keep unresolved failures and point their ranges at the
            // original evidence, which moved before the retry was parsed.
            for mut test in first.parsed.tests {
                if test.outcome == parse::Outcome::Fail {
                    test.source = Some(
                        test.source
                            .as_deref()
                            .map_or_else(|| saved.clone(), saved_path),
                    );
                    done.parsed.tests.push(test);
                }
            }
        }
        result.flaky = result.status == StepStatus::Pass;
        result.include_first_measurements(&failed);
        done
    }

    fn append_retry_stop(
        &self,
        step: &Step,
        spec: &StepSpec,
        run: &StepRun,
        first: &mut Completion,
    ) {
        if first.summary.log.is_none() {
            return;
        }
        let log = self.log(step);
        let cap = crate::cap::CapSpec::new(spec.mem_bytes).with_time(spec.time);
        match crate::exec::launch::append_stop_reason(&log, run, &cap) {
            Ok(()) => {
                if let Ok(meta) = std::fs::metadata(&log) {
                    first.summary.log_bytes = meta.len();
                }
            }
            Err(e) => {
                tracing::warn!(step = %step.name, %e, "stop reason not saved to step log");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        step: &Step,
        Attempt { ws, spec, own }: &Attempt,
        mut st: StepSummary,
        cancel: &Cancel,
        versions: &mut ArtifactVersions,
        r: StepRun,
        attempt: u32,
    ) -> Completion {
        let exec = self.exec;
        let log_dir = &self.opts.log_dir;
        let log = self.log(step);
        st.start_offset_ms = r
            .launched
            .map(|t| t.saturating_duration_since(self.started).as_millis() as u64);
        st.record_measurements(&r, &log);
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
                host_oom: false,
                output_incomplete: false,
                blocked: false,
                child_ranges: Vec::new(),
            };
        }
        let host_oom = r.error.as_deref() == Some(crate::build::HOST_OOM);
        st.exit = r.exit;
        st.limit = r.limit.map(String::from);
        st.status = if r.stopped {
            StepStatus::Stopped
        } else if r.absent {
            // A result, so that whoever changes the unit is told (hgl-ai#4213).
            StepStatus::Fail
        } else if (r.launched.is_none() && r.error.is_some()) || host_oom {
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
        let uses_xml = uses_xml(step);
        let mut reports_incomplete = false;
        let mut left_out = None;
        let mut reports: Vec<(String, Vec<u8>)> = Vec::new();
        if *own && !step.artifacts.is_empty() {
            let mut dest = log_dir.join("artifacts").join(&step.name);
            if self.opts.times > 1 {
                dest.push(attempt.to_string());
            }
            let target = crate::exec::ArtifactTarget {
                before: false,
                dir: &dest,
                seen: versions,
                limit: self.opts.artifact_limit,
            };
            let collected = exec.collect(ws, &step.cwd, &step.artifacts, &spec.env, target, cancel);
            reports_incomplete = collected.reports_incomplete;
            left_out = collected.why();
            if let Some(why) = &left_out {
                tracing::warn!(step = %step.name, "artifact left out: {why}");
            }
            for (p, size) in collected.files {
                let rel = p
                    .strip_prefix(log_dir)
                    .map(|r| {
                        r.components()
                            .map(|c| c.as_os_str().to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .unwrap_or_else(|_| p.display().to_string());
                if uses_xml && rel.ends_with(".xml") {
                    match read_report(&p, size) {
                        Ok(bytes) => reports.push((rel.clone(), bytes)),
                        Err(_) => reports_incomplete = true,
                    }
                }
                st.artifacts.push(rel);
            }
        }
        let bytes = read_log(&log);
        let child_end = r
            .parsed_bytes
            .map_or(bytes.len(), |n| bytes.len().min(n as usize));
        let child_bytes = &bytes[..child_end];
        let mut parsed = parse::parse(
            step.parser,
            child_bytes,
            step.patterns.as_ref(),
            &Reports {
                files: reports
                    .iter()
                    .map(|(n, b)| (n.clone(), b.as_slice()))
                    .collect(),
            },
        );
        // A known failure wins this attempt, but the unobserved cases must
        // still prevent a retry from establishing complete coverage.
        let output_incomplete = r.output_incomplete || bytes.len() as u64 != st.log_bytes;
        parsed.incomplete_xml |= uses_xml && (reports_incomplete || output_incomplete);
        st.cache = parsed.cache.map(String::from);
        if st.status == StepStatus::Pass
            && (parsed.unnamed.1 > 0
                || parsed
                    .tests
                    .iter()
                    .any(|t| t.outcome == parse::Outcome::Fail))
        {
            st.status = StepStatus::Fail;
            st.reason = Some("test report contains failures".into());
        } else if st.status == StepStatus::Pass && uses_xml && parsed.incomplete_xml {
            st.status = StepStatus::NotRun;
            let why = left_out.map(|why| format!(": {why}")).unwrap_or_default();
            st.reason = Some(format!("{INCOMPLETE_XML}{why}"));
        } else if st.status == StepStatus::Pass && output_incomplete {
            // Exit zero alone cannot clear an earlier failure or judge a
            // repetition when the parser only saw a prefix of its output.
            st.status = StepStatus::NotRun;
            st.reason = Some(INCOMPLETE_OUTPUT.into());
        }
        if st.status == StepStatus::Fail && !uses_xml && output_incomplete {
            match &mut st.reason {
                Some(reason) => reason.push_str(&format!(", {INCOMPLETE_OUTPUT}")),
                None => st.reason = Some(INCOMPLETE_OUTPUT.into()),
            }
        }
        if st.status == StepStatus::Fail
            && *own
            && !r.absent
            && let Some(why) = exec.no_room(child_bytes)
        {
            st.status = StepStatus::NotRun;
            st.reason = Some(why);
        }
        if self.opts.only.is_some() && parsed.tests.is_empty() && parsed.unnamed == (0, 0, 0) {
            match st.status {
                StepStatus::Pass => parsed.unnamed.0 = 1,
                StepStatus::Fail => parsed.unnamed.1 = 1,
                _ => {}
            }
        }
        let mut child_ranges = Vec::new();
        if child_end > 0 {
            child_ranges.push(0..child_end as u64);
        }
        Completion {
            summary: st,
            parsed,
            unreachable: false,
            host_oom,
            output_incomplete,
            blocked: r.blocked,
            child_ranges,
        }
    }
}

crate::integration_items! {
    #[cfg(all(unix, test, feature = "integration"))]
    #[path = "../../integration/repeats.rs"]
    mod repeats;
}

crate::integration_items! {
    #[cfg(all(unix, test, feature = "integration"))]
    #[path = "../../integration/inherited.rs"]
    mod inherited;
}

fn read_report(path: &std::path::Path, expected: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let file = std::fs::File::open(path)?;
    file.take(expected.min(super::PARSE_LIMIT) + 1)
        .read_to_end(&mut bytes)?;
    if expected > super::PARSE_LIMIT || bytes.len() as u64 != expected {
        return Err(std::io::Error::other("incomplete XML report"));
    }
    Ok(bytes)
}

#[test]
fn failed_rotation_preserves_observed_attempt_costs() {
    let mut row = StepSummary::new("suite", StepStatus::Fail);
    row.start_offset_ms = Some(37);
    row.wall_ms = 15;
    row.cpu_ms = Some(12);
    row.peak_bytes = Some(45);
    row.cap_bytes = Some(1024);
    let dir = tempfile::tempdir().unwrap();
    for (run, cpu, peak) in [
        (
            StepRun {
                unreachable: true,
                ..Default::default()
            },
            12,
            45,
        ),
        (
            StepRun {
                wall: std::time::Duration::from_millis(23),
                cpu: Some(std::time::Duration::from_millis(8)),
                peak: Some(78),
                unreachable: true,
                ..Default::default()
            },
            20,
            78,
        ),
    ] {
        let first = Completion {
            summary: row.clone(),
            parsed: Parsed::default(),
            unreachable: false,
            host_oom: false,
            output_incomplete: false,
            blocked: false,
            child_ranges: Vec::new(),
        };
        let done = first.rotation_failed(
            StepSummary::new("suite", StepStatus::Running),
            &dir.path().join("suite.log"),
            &run,
            "rotation failed".into(),
        );
        assert_eq!(done.summary.start_offset_ms, Some(37));
        assert_eq!(done.summary.wall_ms, 15 + run.wall.as_millis() as u64);
        assert_eq!(done.summary.cpu_ms, Some(cpu));
        assert_eq!(done.summary.peak_bytes, Some(peak));
        assert_eq!(done.summary.cap_bytes, Some(1024));
        assert_eq!(done.unreachable, run.unreachable);
    }
}

#[test]
fn unreadable_or_short_report_is_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.xml");
    assert!(read_report(&path, 42).is_err());
    std::fs::write(&path, b"<testsuite/>").unwrap();
    assert!(read_report(&path, 42).is_err());
}

#[cfg(all(unix, test, feature = "integration"))]
fn packed_suite(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    times: u32,
    budget: u64,
) -> StepSummary {
    packed_completion(root, recipe, script, times, budget).summary
}

#[cfg(all(unix, test, feature = "integration"))]
fn packed_completion(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    times: u32,
    budget: u64,
) -> Completion {
    packed_selected(root, recipe, script, times, budget, None)
}

#[cfg(all(unix, test, feature = "integration"))]
fn packed_fixture(
    root: &Path,
    script: &str,
    marks: &Path,
) -> (Workspace, crate::exec::local::Local) {
    use crate::exec::{launch::Launcher, local::Local};
    use std::os::unix::fs::PermissionsExt;
    let path = |name: &str| {
        let p = root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.display().to_string()
    };
    let ws = Workspace {
        src: path("pack"),
        build: path("out"),
        tmp: path("scratch"),
    };
    path("pack/tests");
    let program = root.join("pack/tests/check");

    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut launcher = Launcher::recorded(root.join("records"), crate::cap::Method::Rlimit);
    launcher.marks.push(marks.to_path_buf());
    let exec = Local {
        launcher,
        input_root: root.to_path_buf(),
        inputs: Default::default(),
        place: None,
        sdk: Default::default(),
        rustup_home: None,
        apple: Default::default(),
        states: Default::default(),
    };
    (ws, exec)
}

/// [`packed_completion`] of a run that selects steps, as `only` names them.
#[cfg(all(unix, test, feature = "integration"))]
fn packed_selected(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    times: u32,
    budget: u64,
    only: Option<Vec<String>>,
) -> Completion {
    let opts = Options {
        release: true,
        times,
        only,
        ..Default::default()
    };
    packed_with_options(root, recipe, script, budget, opts)
}

#[cfg(all(unix, test, feature = "integration"))]
fn packed_with_options(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    budget: u64,
    mut opts: Options,
) -> Completion {
    let step = &recipe.steps[0];
    let marks = root.join("marks");
    std::fs::create_dir_all(&marks).unwrap();
    let mark = marks.join("mark").display().to_string();
    let (ws, exec) = packed_fixture(&root, script, &marks);
    opts.log_dir = root;
    let cancel = Cancel::default();
    let ctx = StepContext {
        started: Instant::now(),
        exec: &exec,
        ws: &ws,
        opts: &opts,
        recipe,
        build_stop: &cancel,
        // An attempt leaves nothing in the next one's workspace. A script that
        // must tell them apart makes this directory outside of it. Cap lets it
        // write there because the launcher names the parent in `marks`.
        build_env: vec![("MARK".into(), mark)],
        scratch_root: exec.prepare_step_dirs(&ws, &[0]).unwrap(),
    };
    let mut spec = ctx.prepare(0, step, vec![]).unwrap();

    spec.log_budget = budget;
    let mut initial = StepSummary::new("suite", StepStatus::Running);
    initial.log = Some(ctx.log(step).display().to_string());
    ctx.execute(step, spec, initial, &cancel, || {})
}

crate::integration_items!("src_driver_step.rs");
