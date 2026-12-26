//! Preparation, execution and parsing of an individual recipe step.
use std::path::PathBuf;
use std::time::Instant;

use super::{Options, read_log};
use crate::build::{FailedAttempt, StepStatus, StepSummary};
use crate::exec::{
    ArtifactVersions, Cancel, Executor, HostError, StepRun, StepSpec, Workspace, expand_vars,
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
    output_incomplete: bool,
    /// Byte ranges in `STEP.log` holding child output (excluding supervisor
    /// stop/limit diagnostics appended to the log).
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

    fn push_child_range(&mut self, range: std::ops::Range<u64>) {
        if range.is_empty() {
            return;
        }
        if let Some(last) = self.child_ranges.last_mut()
            && last.end == range.start
        {
            last.end = range.end;
        } else {
            self.child_ranges.push(range);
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
            ("HOME".to_owned(), crate::exec::step_home(&scratch)),
        ];
        let reserved = |key: &str| paths.iter().any(|(k, _)| key.eq_ignore_ascii_case(k));
        let mut env = self.build_env.clone();
        env.retain(|(key, _)| !reserved(key));
        env.extend_from_slice(&paths);
        for n in exec.sdk_names() {
            if let Some(p) = exec.sdk(&n) {
                env.push((sdk_var(&n), p));
            }
        }
        let mut sdks = Vec::new();
        for need in step.needs() {
            match &need {
                Need::Step(_) => {} // The coordinator checks planned prerequisites.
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
            if matches!(k.as_str(), "HGL_AI_BUILD_COLD" | "HGL_AI_RECORD") {
                continue;
            }
            if reserved(k) {
                continue;
            }
            let v = expand_vars(v, &env);
            env.push((k.clone(), v));
        }
        let script = step
            .run_for(exec.platform())
            .expect("planned steps run here")
            .to_owned();
        Ok(StepSpec {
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
            mem_bytes: step.memcap_bytes(),
            time: step.time_limit(),
            address_limit: step.address_limit.unwrap_or(true),
            pooled: self.opts.admission.is_some(),
            sockets: step.sockets,
            terminal: step.terminal,
            sdks,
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
        let mut done = self.attempts(step, &spec, st, cancel, retrying);
        if done.summary.status == StepStatus::Fail {
            super::failed::tell(self.opts, &self.log(step), &mut done);
        }
        // Without proof that the attempt ended, its workspace is still in use.
        if !done.unreachable {
            let needed = Need::Step(step.name.clone());
            let keep = done.summary.status == StepStatus::Pass
                && self
                    .recipe
                    .steps
                    .iter()
                    .any(|s| s.needs().contains(&needed));
            self.exec.settle(&spec, keep);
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
        let mut first = self.finish(step, &at, st.clone(), cancel, &mut versions, run, 1);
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
                        for range in next.child_ranges {
                            first.push_child_range(range.start + offset..range.end + offset);
                        }
                        for test in &mut next.parsed.tests {
                            if test.source.is_none() {
                                test.start += offset;
                                test.end += offset
                            }
                        }
                        for f in next
                            .parsed
                            .errors
                            .iter_mut()
                            .chain(&mut next.parsed.warnings)
                        {
                            if f.source.is_none() {
                                f.start += offset;
                                f.end += offset
                            }
                        }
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
        let clean = self.attempt(spec, cancel).and_then(|at| {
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
        if stopped || run.exit.is_none() && run.limit.is_some() {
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
            if stopped {
                result.wall_ms = result.wall_ms.saturating_add(run.wall.as_millis() as u64);
                first.retry_stopped(self.build_stop.is_cancelled());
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
                    .map(|r| r.display().to_string())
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
            child_ranges,
        }
    }
}

#[cfg(all(test, feature = "integration"))]
mod repeats;

#[cfg(all(test, feature = "integration"))]
mod inherited;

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
fn child_ranges_coalesce_adjacent_and_omit_empty() {
    let mut done = Completion {
        summary: StepSummary::new("suite", StepStatus::Pass),
        parsed: Parsed::default(),
        unreachable: false,
        host_oom: false,
        output_incomplete: false,
        child_ranges: Vec::new(),
    };
    done.push_child_range(0..0);
    done.push_child_range(0..10);
    done.push_child_range(10..10);
    done.push_child_range(10..25);
    done.push_child_range(25..30);
    done.push_child_range(90..110);
    done.push_child_range(110..110);
    assert_eq!(done.child_ranges, [0..30, 90..110]);
}

#[test]
fn unreadable_or_short_report_is_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.xml");
    assert!(read_report(&path, 42).is_err());
    std::fs::write(&path, b"<testsuite/>").unwrap();
    assert!(read_report(&path, 42).is_err());
}

#[cfg(all(test, feature = "integration"))]
fn packed_suite(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    times: u32,
    budget: u64,
) -> StepSummary {
    packed_completion(root, recipe, script, times, budget).summary
}

#[cfg(all(test, feature = "integration"))]
fn packed_completion(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    times: u32,
    budget: u64,
) -> Completion {
    packed_selected(root, recipe, script, times, budget, None)
}

/// [`packed_completion`] of a run that selects steps, as `only` names them.
#[cfg(all(test, feature = "integration"))]
fn packed_selected(
    root: PathBuf,
    recipe: &Recipe,
    script: &str,
    times: u32,
    budget: u64,
    only: Option<Vec<String>>,
) -> Completion {
    use crate::exec::{launch::Launcher, local::Local};
    use std::os::unix::fs::PermissionsExt;
    let step = &recipe.steps[0];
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
    let marks = PathBuf::from(path("marks"));
    let mark = marks.join("mark").display().to_string();

    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut launcher = Launcher::recorded(root.join("records"), crate::cap::Method::Rlimit);
    launcher.marks.push(marks);
    let exec = Local {
        launcher,
        input_root: root.clone(),
        inputs: Default::default(),
        place: None,
        sdk: Default::default(),
        rustup_home: None,
        states: Default::default(),
    };
    let opts = Options {
        release: true,
        times,
        only,
        log_dir: root,
        ..Default::default()
    };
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

#[cfg(all(test, feature = "integration"))]
#[test]
fn quoted_comment_opener_cannot_hide_a_packed_failure() {
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (prefix, tail) in [
            (
                r#"diagnostic: expected "<!--""#,
                "<!-- actual XML trailer -->",
            ),
            (
                r#"diagnostic: expected "<!-- comment""#,
                r#"diagnostic: expected "-->""#,
            ),
            (
                r#"diagnostic: expected "<!-- <!-- comment""#,
                r#"diagnostic: expected "-->""#,
            ),
            (
                "diagnostic: expected <?example",
                r#"diagnostic: expected "?>""#,
            ),
        ] {
            let script = format!(
                r#"#!/bin/sh
echo '{prefix}'
echo '<testsuite><testcase name="broken"><failure/></testcase></testsuite>'
echo '{tail}'
echo '<testsuite><testcase name="saved"/></testsuite>' >report.xml
"#
            );
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let done = packed_completion(
                root,
                &recipe,
                &script,
                1,
                crate::exec::launch::PIPED_LOG_BYTES,
            );
            assert_eq!(done.summary.status, StepStatus::Fail, "{parser} {script}");
            assert!(!done.summary.flaky);
            assert_eq!(done.parsed.tests[0].name, "broken");
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn completed_failures_after_unterminated_diagnostic_attributes_keep_their_ranges() {
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (prefix, case) in [
            (
                r#"<detail><detail attr="unterminated</detail><testcase name="> example"/></detail>"#,
                r#"<testcase name="real"><failure/></testcase>"#,
            ),
            (
                r#"<detail><detail attr="unterminated</detail></other></detail>"#,
                r#"<testcase name="> threshold"><failure/></testcase>"#,
            ),
            (
                r#"<detail><detail attr="unterminated</detail><other></detail>"#,
                r#"<testcase name="> threshold"><failure/></testcase>"#,
            ),
            (
                r#"<detail attr="unterminated</detail>"#,
                r#"<testcase classname='x > y' name="> threshold"><failure/></testcase>"#,
            ),
            (
                r#"<detail><part attr="unterminated</part></detail>"#,
                r#"<testcase name="> threshold"><failure/></testcase>"#,
            ),
        ] {
            let report = format!("<testsuite>{prefix}{case}</testsuite>");
            for redirect in ["", ">saved.xml"] {
                let script = format!("#!/bin/sh\ncat {redirect} <<'END'\n{report}\nEND\n");
                let dir = tempfile::tempdir().unwrap();
                let done = packed_completion(
                    dir.path().canonicalize().unwrap(),
                    &recipe,
                    &script,
                    1,
                    crate::exec::launch::PIPED_LOG_BYTES,
                );
                assert_eq!(done.summary.exit, Some(0));
                assert_eq!(
                    done.summary.status,
                    StepStatus::Fail,
                    "{parser} {redirect} {report}"
                );
                assert!(!done.summary.flaky);
                assert_eq!(done.parsed.tests.len(), 1);
                let test = &done.parsed.tests[0];
                assert_eq!(&report[test.start as usize..test.end as usize], case);
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn packed_xml_recovers_only_independent_failures_after_a_framing_error() {
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'"
        ))
        .unwrap();
        for (output, expected) in [
            (
                r#"<testsuite><detail example="</sample><sample attr="/><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"<testsuite><detail example="<sample>\"/><testcase name='example'><failure/></testcase>">"quoted body"</detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="x < y <sample>\"/><testcase name='example'><failure/></testcase>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="<sample>\"/><testcase name='example'><failure/></testcase></sample>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="<sample></sample> code="/>expected ">"<testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"<testsuite><detail example="<sample attr="/><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"<testsuite><detail example="<sample>\"/><testcase name='broken'><failure/></testcase><![CDATA[">]]></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                r#"diagnostic: <detail example="<sample>\"/><testsuite><testcase name='example'><failure/></testcase></testsuite>"></detail>"#,
                StepStatus::NotRun,
            ),
            (
                r#"<testsuite><detail example="prefix
<sample>\"/><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<testsuite><testcase name='broken'><failure><detail><failure </detail></failure></testcase><testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                r#"<detail example="<sample>\"/>
<testsuite><testcase name='broken'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<testsuite><testcase name='broken'><failure><detail><part </detail></failure></testcase><testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                r#"diagnostic: expected "
<!--
<testsuite><testcase name='example'><failure/></testcase></testsuite>
-->
<testsuite><testcase name='ok'/></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "diagnostic: <?example <literal>?> <testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "diagnostic: </detail\n<testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "</detail\"><testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "<testsuite><system-out <testcase name='example'><failure/></testcase></system-out></testsuite>",
                StepStatus::NotRun,
            ),
            (
                "<testsuite><system-out><detail </system-out><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "<diagnostic <testsuite><testcase name='example'><failure/></testcase></testsuite></diagnostic>",
                StepStatus::NotRun,
            ),
            (
                "<diagnostic><detail></diagnostic><testsuite><testcase name='broken'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
        ] {
            let script = format!("#!/bin/sh\ncat <<'END'\n{output}\nEND\n");
            let dir = tempfile::tempdir().unwrap();
            let done = packed_completion(
                dir.path().canonicalize().unwrap(),
                &recipe,
                &script,
                1,
                crate::exec::launch::PIPED_LOG_BYTES,
            );
            assert_eq!(done.summary.status, expected, "{parser} {output}");
            assert!(!done.summary.flaky);
            if expected == StepStatus::Fail {
                assert_eq!(done.parsed.tests[0].name, "broken");
            } else {
                assert!(done.parsed.tests.is_empty());
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn leading_xml_example_does_not_invalidate_a_packed_pass() {
    let script = r#"#!/bin/sh
echo '<!-- Example: <testsuite> -->'
echo '<testsuite><testcase name="inline"/></testsuite>'
echo '<testsuite><testcase name="saved"/></testsuite>' >report.xml
"#;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let done = packed_completion(
            root,
            &recipe,
            script,
            1,
            crate::exec::launch::PIPED_LOG_BYTES,
        );
        assert_eq!(done.summary.status, StepStatus::Pass);
        assert_eq!(done.parsed.tests.len(), 2);
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn failed_rotation_keeps_original_inline_and_artifact_ranges_readable() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    let inline = r#"<testcase name="inline"><failure message="inline"/></testcase>"#;
    let saved = r#"<testcase name="saved"><failure message="saved"/></testcase>"#;
    let script = format!(
        r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
    echo 'retry log'
else
    echo '<testsuite>{inline}</testsuite>'
    echo '<testsuite>{saved}</testsuite>' >report.xml
fi
"#
    );
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for blocked in ["artifacts/suite@first", "suite@first.log"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir_all(root.join(blocked)).unwrap();
            std::fs::write(root.join(blocked).join("block"), b"occupied").unwrap();
            let done = packed_completion(root.clone(), &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(
                done.summary.status,
                if blocked.starts_with("artifacts/") {
                    StepStatus::NotRun
                } else {
                    StepStatus::Fail
                }
            );
            let summary = serde_json::from_value(serde_json::json!({
                "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
                "executor": "local", "status": "fail", "started_at": "now", "log_dir": "",
                "steps": [done.summary]
            }))
            .unwrap();
            assert_eq!(done.parsed.tests.len(), 2);
            for (test, expected) in done.parsed.tests.iter().zip([inline, saved]) {
                let selector = test.source.as_deref().unwrap_or("suite");
                let range = format!("{}-{}", test.start, test.end);
                let bytes =
                    crate::log::read(&root, &summary, Some(selector), Some(&range)).unwrap();
                assert_eq!(bytes, expected.as_bytes(), "{parser} {blocked} {selector}");
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn retry_needs_a_unique_named_case_across_inline_and_saved_xml() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    let fail = r#"<testcase classname="c" name="x"><failure message="bad"/></testcase>"#;
    let pass = r#"<testcase classname="c" name="x"/>"#;
    let unnamed = r#"<testcase classname="c"><failure message="bad"/></testcase>"#;
    let empty = r#"<testcase classname="c" name=""/>"#;
    let spaces = fail.replace('x', "a b") + &pass.replace('x', "a\tb");
    let fresh = pass.replace('x', "a b");
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (first, stdout, retry, retry_stdout, wrap) in [
            (fail, pass, pass, "", false),
            (pass, fail, pass, "", false),
            (fail, "", pass, pass, false),
            (unnamed, "", empty, "", false),
            (&spaces, "", &fresh, "", false),
            (fail, pass, pass, "", true),
            (fail, "", pass, pass, true),
        ] {
            let (open, close) = if wrap {
                ("<testsuites>", "</testsuites>")
            } else {
                ("", "")
            };
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
  printf '%s\n' '<testsuite name="s">{retry}</testsuite>' >fresh.xml
  printf '%s\n' '{open}<testsuite name="s">{retry_stdout}</testsuite>{close}'
else
  printf '%s\n' '<testsuite name="s">{first}</testsuite>' >failed.xml
  printf '%s\n' '{open}<testsuite name="s">{stdout}</testsuite>{close}'
fi
"#
            );
            let done = packed_completion(root.clone(), &recipe, &script, 1, PIPED_LOG_BYTES);
            let got = done.summary;
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, StepStatus::NotRun, "{parser} {script} {got:?}");
            assert!(!got.flaky);
            let first = got.first_attempt.unwrap();
            let bad = done
                .parsed
                .tests
                .iter()
                .find(|t| t.outcome == parse::Outcome::Fail)
                .unwrap();
            assert_eq!(bad.message, "bad");
            let source = bad.source.as_deref().unwrap();
            let file = if stdout == fail {
                assert_eq!(source, "suite@first");
                root.join("suite@first.log")
            } else {
                assert_eq!(source, first.artifacts[0]);
                root.join(source)
            };
            let evidence = std::fs::read_to_string(file).unwrap();
            assert!(evidence[bad.start as usize..bad.end as usize].contains("<failure"));
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn retry_needs_fresh_xml_after_a_reported_failure() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (retry, expected) in [
            (":", StepStatus::NotRun),
            (
                "echo '<testsuite><testcase name=\"y\"/></testsuite>' >fresh.xml",
                StepStatus::NotRun,
            ),
            (
                "echo '<testsuite name=\"other\"><testcase name=\"x\"/></testsuite>'",
                StepStatus::NotRun,
            ),
            (
                "echo '<testsuite><testcase classname=\"other.global\" name=\"x\"/></testsuite>'",
                StepStatus::NotRun,
            ),
            ("echo '<testsuite/>' >fresh.xml", StepStatus::NotRun),
            (
                r#"echo "<diagnostic>$pass</diagnostic>""#,
                StepStatus::NotRun,
            ),
            (r#"echo "<diagnostic/>$pass""#, StepStatus::Pass),
            (
                r#"echo 'diagnostic: <detail/> <?hint'
                   echo '<testsuite><testcase name="real"><failure/></testcase></testsuite>'
                   echo '?>'
                   echo "$pass""#,
                StepStatus::Fail,
            ),
            (
                r#"echo 'diagnostic: expected "'
                   echo "$pass"
                   echo '"'
                   echo '<testsuite/>'"#,
                StepStatus::NotRun,
            ),
            (
                r#"cat >fresh.xml <<'REPORT'
<!DOCTYPE testsuite [
  <!ENTITY sample "><testsuite><testcase name='x'/></testsuite>">
]>
<testsuite/>
REPORT"#,
                StepStatus::NotRun,
            ),
            (
                r#"echo 'diagnostic: expected "<!-- <testsuite><testcase name="x"/></testsuite> -->"'"#,
                StepStatus::NotRun,
            ),
            (
                r#"echo '<?xml version="1.0"?>'
                   echo "<?example $pass ?>"
                   echo '<testsuite/>'"#,
                StepStatus::NotRun,
            ),
            (
                r#"echo '<?xml version="1.0"?>'
                   echo "<?example $pass ?>"
                   echo "$pass""#,
                StepStatus::Pass,
            ),
            (
                "echo '<testsuite><testcase name=\"x\"><skipped/></testcase></testsuite>'",
                StepStatus::NotRun,
            ),
            ("echo \"$pass\" >fresh.xml", StepStatus::Pass),
            (
                r#"echo "$pass" >report.xml; echo "$pass" >fresh.xml"#,
                StepStatus::NotRun,
            ),
            ("echo \"$pass\"; echo 'elapsed < 1s' >&2", StepStatus::Pass),
            (
                "echo \"$pass\"; echo 'elapsed < 1s' >&2; echo '<testsuite><testcase'",
                StepStatus::NotRun,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
  pass='<testsuite><testcase name="x"/></testsuite>'
  {retry}
else
  echo '<testsuite><testcase name="x"><failure/></testcase></testsuite>' >report.xml
fi
"#
            );
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, expected, "{parser} {retry} {got:?}");
            assert_eq!(got.flaky, expected == StepStatus::Pass);
            let first = got.first_attempt.unwrap();
            assert_eq!(first.exit, Some(0));
            assert_eq!(first.artifacts.len(), 1);
            assert!(first.artifacts[0].ends_with("/report.xml"));
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn inline_suites_keep_separate_results_and_require_all_failures_to_pass() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'"
        ))
        .unwrap();
        let fail = "<testsuite><testcase name=\"x\"><failure/></testcase></testsuite>";
        let pass = "<testsuite><testcase name=\"x\"/></testsuite>";
        let other = "<testsuite><testcase name=\"y\"><failure/></testcase></testsuite>";
        let both = "<testsuite><testcase name=\"y\"/><testcase name=\"x\"/></testsuite>";
        for (second, retry, expected) in [
            (pass, "", StepStatus::Fail),
            (fail, pass, StepStatus::NotRun),
            (
                fail,
                "<testsuite><testcase name=\"x\"/><testcase name=\"x\"/></testsuite>",
                StepStatus::NotRun,
            ),
            (other, pass, StepStatus::NotRun),
            (other, both, StepStatus::Pass),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null && test -n '{retry}'; then
  echo '{retry}'
else
  echo '{fail}'
  echo 'elapsed < 1s' >&2
  echo '{second}'
fi
"#
            );
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert!(got.first_attempt.is_some(), "{got:?}");
            assert_eq!(got.status, expected, "{parser} {second} {retry} {got:?}");
            assert_eq!(got.flaky, expected == StepStatus::Pass);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn incomplete_first_xml_cannot_be_cleared_by_passing_the_visible_case() {
    use crate::exec::{ARTIFACT_FILES, launch::PIPED_LOG_BYTES};
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        let overflow = format!(
            r#"
echo "$bad</testsuite>" >a.xml
i=1
while test "$i" -lt {ARTIFACT_FILES}; do
  echo '<testsuite/>' >"b$i.xml"
  i=$((i+1))
done
echo '<testsuite><testcase name="y"><failure/></testcase></testsuite>' >z.xml"#
        );
        for first in [
            overflow.as_str(),
            r#"echo "$bad<testcase name='y'><failure>""#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
if ! mkdir "$MARK" 2>/dev/null; then
  echo '<testsuite><testcase name="x"/></testsuite>' >fresh.xml
else
  bad='<testsuite><testcase name="x"><failure/></testcase>'
  {first}
fi
"#
            );
            let got = packed_suite(
                dir.path().canonicalize().unwrap(),
                &recipe,
                &script,
                1,
                PIPED_LOG_BYTES,
            );
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert!(got.first_attempt.is_some(), "{got:?}");
            assert_eq!(got.artifacts.len(), 1);
            assert_eq!(got.status, StepStatus::NotRun, "{got:?}");
            assert!(!got.flaky);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn colliding_xml_failures_cannot_be_cleared_by_report_paths() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']"
        )).unwrap();
        for (retry, fresh) in [
            ("cp a.xml copied.tmp; mv -f copied.tmp b.xml", 1),
            (r#"echo "$pass" >b.xml"#, 1),
            (r#"echo "$pass" >a.xml; echo "$pass" >copy.xml"#, 2),
            (r#"echo "$pass" >a.xml; echo "$pass" >b.xml"#, 2),
            ("mv -f a.xml b.xml", 0),
            ("ln -f a.xml b.xml", 0),
            (r#"mv -f a.xml b.xml; echo "$pass" >a.xml"#, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"#!/bin/sh
set -eu
pass='<testsuite name="s"><testcase classname="c" name="x"/></testsuite>'
if ! mkdir "$MARK" 2>/dev/null; then
  {retry}
else
  echo "<!--first-->$pass" >a.xml
  echo '<!--first--><testsuite name="s"><testcase classname="c" name="x"><failure/></testcase></testsuite>' >b.xml
fi
"#
            );
            // Both attempts find these reports in their workspace. The first writes its own.
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir(root.join("pack")).unwrap();
            for (name, body) in [
                (
                    "a.xml",
                    r#"<!--initial--><testsuite name="s"><testcase classname="c" name="x"/></testsuite>"#,
                ),
                (
                    "b.xml",
                    r#"<testsuite name="s"><testcase classname="c" name="x"><failure/></testcase></testsuite>"#,
                ),
            ] {
                std::fs::write(root.join("pack").join(name), body).unwrap();
            }
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.first_attempt.as_ref().unwrap().artifacts.len(), 2);
            assert_eq!(got.artifacts.len(), fresh, "{retry}: {got:?}");
            assert_eq!(got.status, StepStatus::NotRun, "{retry}: {got:?}");
            assert!(!got.flaky);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn incomplete_xml_cannot_clear_a_failure_or_produce_a_pass() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']")).unwrap();
        for (result, tail, expected) in [
            (
                "",
                r#"<detail example="</sample><sample attr="/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='example'><failure/></testcase>">"quoted body"</detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="x < y <sample>\"/><testcase name='example'><failure/></testcase>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='example'><failure/></testcase></sample>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="<sample></sample> code="/>expected ">"<testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample attr="/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='real'><failure/></testcase><![CDATA[">]]></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='example'><failure/></testcase>"></detail></testsuite>"#,
                StepStatus::NotRun,
            ),
            (
                "",
                r#"<detail example="prefix
<sample>\"/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<failure><detail><failure </detail></failure>",
                "<testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            (
                "",
                r#"<detail example="<sample>\"/><testcase name='real'><failure/></testcase></testsuite>"#,
                StepStatus::Fail,
            ),
            (
                "<failure><detail><part </detail></failure>",
                "<testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
            ("", "<testcase name='cut'><failure>", StepStatus::NotRun),
            (
                "<failure/>",
                "<testcase name='cut'><failure>",
                StepStatus::Fail,
            ),
            (
                "",
                "<system-out <testcase name='example'><failure/></testcase></system-out></testsuite>",
                StepStatus::NotRun,
            ),
            (
                "",
                "<system-out><detail </system-out><testcase name='real'><failure/></testcase></testsuite>",
                StepStatus::Fail,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let script = format!(
                r#"#!/bin/sh
out=first.xml
if ! mkdir "$MARK" 2>/dev/null; then out=second.xml; fi
cat >"$out" <<'REPORT'
<testsuite><testcase name="done">{result}</testcase>{tail}
REPORT
"#
            );
            let got = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, expected, "{got:?}");
            assert!(!got.flaky);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn rejected_artifact_directory_only_affects_possible_xml_globs() {
    use crate::exec::launch::PIPED_LOG_BYTES;
    for parser in ["junit", "catch2"] {
        for (glob, expected) in [("*.txt", StepStatus::Pass), ("*.x?l", StepStatus::NotRun)] {
            let recipe = Recipe::parse(&format!("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['report.xml','notes/{glob}']")).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir(root.join("pack")).unwrap();
            std::fs::create_dir(root.join("outside")).unwrap();
            std::fs::write(root.join("outside/note.txt"), "private").unwrap();
            std::os::unix::fs::symlink("../outside", root.join("pack/notes")).unwrap();
            let script =
                "#!/bin/sh\necho '<testsuite><testcase name=\"ok\"/></testsuite>' >report.xml\n";
            let got = packed_suite(root, &recipe, script, 1, PIPED_LOG_BYTES);
            assert_eq!(got.exit, Some(0), "{got:?}");
            assert_eq!(got.status, expected, "{got:?}");
            assert_eq!(got.artifacts.len(), 1);
        }
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn lost_xml_report_prevents_a_zero_exit_pass() {
    use crate::exec::{ARTIFACT_FILES, ArtifactLimit, launch::PIPED_LOG_BYTES};
    for parser in ["junit", "catch2"] {
        let recipe = Recipe::parse(&format!("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['*.xml']")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
set -eu
i=0
while test "$i" -lt {ARTIFACT_FILES}; do
  echo '<testsuite><testcase name="passed"/></testsuite>' >"a$i.xml"
  i=$((i+1))
done
echo '<testsuite><testcase name="lost"><failure/></testcase></testsuite>' >z.xml
"#
        );
        let result = packed_suite(root, &recipe, &script, 1, PIPED_LOG_BYTES);
        assert_eq!(result.exit, Some(0), "{result:?}");
        assert_eq!(result.artifacts.len(), ARTIFACT_FILES);
        assert_eq!(result.status, StepStatus::NotRun);
        let why = result.reason.unwrap();
        assert!(why.contains("XML reports for verdict: z.xml ("), "{why}");
        assert!(why.ends_with("): a step keeps at most 100 files"), "{why}");

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("pack")).unwrap();
        std::fs::File::create(root.join("pack/large.xml"))
            .unwrap()
            .set_len(ArtifactLimit::default().0 + 1)
            .unwrap();
        let result = packed_suite(root, &recipe, "#!/bin/sh\nexit 0\n", 1, PIPED_LOG_BYTES);
        assert_eq!(result.exit, Some(0), "{result:?}");
        assert_eq!(result.status, StepStatus::NotRun);
        assert_eq!(
            result.reason.unwrap(),
            "incomplete XML reports for verdict: large.xml (257M): \
             a step keeps 256M of artifacts (tester.step_artifacts_mib)"
        );
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn zero_exit_packed_failure_after_the_last_retained_byte_cannot_pass() {
    let recipe =
        Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='cargo'")
            .unwrap();
    for (times, first) in [(1, "FAILED"), (2, "ok")] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
if ! mkdir "$MARK" 2>/dev/null; then
  echo 'test x ... FAILED'
  touch "$MARK/twice"
else
  echo 'test x ... {first}'
fi
"#
        );
        // Spend the entire budget on the first complete line.
        let budget = format!("test x ... {first}\n").len() as u64;
        let result = packed_suite(root.clone(), &recipe, &script, times, budget);
        assert!(root.join("marks/mark/twice").exists(), "{result:?}");
        assert_eq!(result.exit, Some(0));
        assert_eq!(result.status, StepStatus::NotRun);
        assert!(!result.flaky);
        assert_eq!(result.first_attempt.is_some(), times == 1);
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn truncated_first_cargo_log_survives_a_silent_retry_as_incomplete() {
    let recipe =
        Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='cargo'")
            .unwrap();
    let prefix = "ordinary output\n";
    for (tail, expected, reason) in [
        ("", StepStatus::Pass, None),
        (
            "echo 'test x ... FAILED'",
            StepStatus::NotRun,
            Some(INCOMPLETE_OUTPUT),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
if mkdir "$MARK" 2>/dev/null; then
  printf '%s' '{prefix}'
  {tail}
  exit 1
fi
exit 0
"#
        );
        let result = packed_suite(root.clone(), &recipe, &script, 1, prefix.len() as u64);
        assert_eq!(result.status, expected, "{result:?}");
        assert_eq!(result.exit, Some(0));
        assert_eq!(result.flaky, expected == StepStatus::Pass);
        assert_eq!(result.reason.as_deref(), reason);
        let first = result.first_attempt.unwrap();
        assert_eq!(first.exit, Some(1));
        assert_eq!(first.reason.as_deref(), reason);
        assert_eq!(first.log_bytes, prefix.len() as u64);
        assert_eq!(
            std::fs::read_to_string(root.join("suite@first.log")).unwrap(),
            prefix
        );
    }
}

#[cfg(all(test, feature = "integration"))]
#[test]
fn a_failed_setup_reports_nothing_from_the_shared_pack() {
    let recipe = Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='junit'\nartifacts=['report.xml']").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("pack")).unwrap();
    let report = "<testsuite><testcase name='packed'><failure/></testcase></testsuite>";
    std::fs::write(root.join("pack/report.xml"), report).unwrap();
    // A path this long has no copy: the workspace is a few names deeper.
    let mut deep = root.join("pack");
    let longest = libc::PATH_MAX as usize - 2;
    while longest - deep.as_os_str().len() > 1 {
        let left = longest - deep.as_os_str().len() - 1;
        deep.push("d".repeat(left.min(200)));
        std::fs::create_dir(&deep).unwrap();
    }
    let done = packed_completion(root.clone(), &recipe, "#!/bin/sh\n", 1, 1 << 20);
    assert_eq!(done.summary.status, StepStatus::NotRun);
    let reason = done.summary.reason.unwrap();
    assert!(reason.contains("workspace"), "{reason}");
    assert!(done.summary.artifacts.is_empty() && done.parsed.tests.is_empty());
    assert!(!root.join("scratch/s0.run").exists());
}

/// Two steps that run at the same time, one that builds on the first, and one
/// whose first attempt leaves a file that would fail its retry.
#[cfg(all(test, feature = "integration"))]
#[test]
fn packed_steps_and_retries_share_only_declared_state() {
    use crate::exec::{launch::Launcher, local::Local};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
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
    let script = r#"#!/bin/sh
set -eu
meet() { # Both sides pass only once both have written.
  if test "$1" = left; then echo >"$MARK/one"; read -r _ <"$MARK/two"
  else read -r _ <"$MARK/one"; echo >"$MARK/two"; fi
}
# A side that fails must not leave the other waiting.
trap 'code=$?; test $code = 0 || { echo >"$MARK/one"; echo >"$MARK/two"; }; exit $code' EXIT
test "$(cat input)" = packed
case "$1" in
left | right)
  test ! -e state
  test ! -e "$HGL_AI_BUILD_DIR/state"
  echo "$1" >state
  echo "$1" >"$HGL_AI_BUILD_DIR/state"
  echo "$1" >input
  meet "$1"
  test "$(cat state "$HGL_AI_BUILD_DIR/state" input)" = "$(printf '%s\n' "$1" "$1" "$1")"
  echo packed >input ;;
after)
  test "$(cat state)" = left
  test "$(cat "$HGL_AI_BUILD_DIR/state")" = left ;;
flaky)
  test ! -e state
  test ! -e stale
  test ! -e "$TMPDIR/stale"
  touch stale "$TMPDIR/stale"
  echo changed >input
  ! mkdir "$MARK/flaky" 2>/dev/null ;;
esac
"#;
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(root.join("pack/input"), "packed\n").unwrap();
    let mark = path("mark");
    // Held open here, so that neither side waits for the other to open it.
    let mut pipes = ["one", "two"].map(|name| {
        let pipe = root.join("mark").join(name);
        let mut mkfifo = std::process::Command::new("mkfifo");
        let made =
            crate::exec::launch::start_child(mkfifo.arg(&pipe)).and_then(|mut child| child.wait());
        assert!(made.unwrap().success());
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(pipe)
            .unwrap()
    });
    let mut text = "repo='fixture'\n".to_owned();
    for (name, needs) in [
        ("left", ""),
        ("right", ""),
        ("after", "'step:left'"),
        ("flaky", ""),
    ] {
        text.push_str(&format!(
            "[[step]]\nname='{name}'\nrun='tests/check {name}'\nneeds=[{needs}]\n"
        ));
    }
    let mut launcher = Launcher::recorded(root.join("records"), crate::cap::Method::Rlimit);
    launcher.marks.push(root.join("mark"));
    let exec = Local {
        launcher,
        input_root: root.clone(),
        inputs: Default::default(),
        place: None,
        sdk: Default::default(),
        rustup_home: None,
        states: Default::default(),
    };
    let opts = Options {
        release: true,
        times: 1,
        keep_going: true,
        log_dir: root.clone(),
        env: vec![
            ("MARK".into(), mark),
            ("HGL_AI_BUILD_DIR".into(), ws.build.clone()),
        ],
        ..Default::default()
    };
    let done = super::drive_at_width::<2>(
        &exec,
        &ws,
        &Recipe::parse(&text).unwrap(),
        &Default::default(),
        &opts,
        &Cancel::default(),
        // A side that never reached its script must not leave the other waiting.
        &mut |summary| {
            let ended = |s: &StepSummary| {
                use StepStatus::{Fail, NotRun, Stopped};
                matches!(s.status, Fail | NotRun | Stopped)
            };
            if summary.steps.iter().any(ended) {
                for pipe in &mut pipes {
                    std::io::Write::write_all(pipe, b"\n").unwrap();
                }
            }
        },
    );
    let rows: Vec<_> = done
        .summary
        .steps
        .iter()
        .map(|s| (s.name.as_str(), s.status, s.flaky))
        .collect();
    assert_eq!(
        rows,
        [
            ("left", StepStatus::Pass, false),
            ("right", StepStatus::Pass, false),
            ("after", StepStatus::Pass, false),
            ("flaky", StepStatus::Pass, true),
        ],
        "{:?}",
        done.summary
    );
    // The unpacked files were read only, and no copy outlives the run.
    assert_eq!(
        std::fs::read_to_string(root.join("pack/input")).unwrap(),
        "packed\n"
    );
    assert!(!root.join("pack/state").exists());
    drop(exec);
    let left = std::fs::read_dir(root.join("scratch")).unwrap();
    assert!(
        left.map(|e| e.unwrap().file_name().into_string().unwrap())
            .all(|name| !name.ends_with(".run"))
    );
}
