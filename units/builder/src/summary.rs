//! Summaries (BUILD-4): gathering the steps' parsed output into a [`Summary`], the
//! bounded copy kept on the hub, and the text an agent reads (at most [`TEXT_LIMIT`]).

use std::collections::{BTreeMap, HashMap};

use crate::build::{BuildStatus, Diag, StepStatus, StepSummary, Summary, TestFailure};
pub use crate::render::{SHOWN, TEXT_LIMIT, render};

use crate::parse::{Found, Outcome, Parsed};

/// Errors and failing tests kept in `summary.json` and receipts.
pub const KEEP: usize = 200;

/// Everything the steps reported, deduplicated across steps.
#[derive(Debug, Default)]
pub struct Collect {
    errors: Vec<(String, Found)>,
    warnings: Vec<(String, Found)>,
    passed: u64,
    failed: u64,
    skipped: u64,
    failures: Vec<TestFailure>,
}

impl Collect {
    pub(crate) fn test_counts(&self) -> [u64; 3] {
        [self.passed, self.failed, self.skipped]
    }

    pub(crate) fn retain_tests(&mut self, [passed, failed, skipped]: [u64; 3]) {
        self.passed = passed;
        self.failed = failed;
        self.skipped = skipped;
    }

    /// Add one step's findings; returns its distinct error and warning counts.
    pub fn add(&mut self, step: &str, p: Parsed) -> (u64, u64) {
        let counts = (p.errors.len() as u64, p.warnings.len() as u64);
        self.errors
            .extend(p.errors.into_iter().map(|f| (step.to_string(), f)));
        self.warnings
            .extend(p.warnings.into_iter().map(|f| (step.to_string(), f)));
        for t in p.tests {
            match t.outcome {
                Outcome::Pass => self.passed += 1,
                Outcome::Skip => self.skipped += 1,
                Outcome::Fail => {
                    self.failed += 1;
                    if self.failures.len() < KEEP {
                        let name = match &t.group {
                            Some(g) => format!("{} ({g})", t.name),
                            None => t.name,
                        };
                        self.failures.push(TestFailure {
                            step: step.to_string(),
                            name,
                            message: t.message,
                            start: t.start,
                            end: t.end,
                            source: t.source,
                        });
                    }
                }
            }
        }
        self.passed += p.unnamed.0;
        self.failed += p.unnamed.1;
        self.skipped += p.unnamed.2;
        counts
    }

    /// Write the errors, tests and warnings into `s`.
    pub fn fill(&self, s: &mut Summary) {
        Self::fill_ordered(std::slice::from_ref(self), s);
    }

    /// Project all completed findings in recipe order, independently of when
    /// workers reported them. Each step has already discarded passed case names.
    pub(crate) fn fill_ordered(steps: &[Self], s: &mut Summary) {
        let errors = fold(steps.iter().flat_map(|step| &step.errors));
        s.errors_total = errors.len() as u64;
        s.errors = errors.into_iter().take(KEEP).collect();
        let warnings = fold(steps.iter().flat_map(|step| &step.warnings));
        s.warnings_total = warnings.len() as u64;
        let mut by_kind = BTreeMap::new();
        for w in &warnings {
            let kind = w.code.clone().unwrap_or_else(|| "warning".into());
            *by_kind.entry(kind).or_insert(0) += 1;
        }
        s.warnings = by_kind;
        s.tests.passed = steps.iter().map(|step| step.passed).sum();
        s.tests.failed = steps.iter().map(|step| step.failed).sum();
        s.tests.skipped = steps.iter().map(|step| step.skipped).sum();
        s.tests.failures = steps
            .iter()
            .flat_map(|step| &step.failures)
            .take(KEEP)
            .cloned()
            .collect();
    }
}

/// Deduplicate across steps on file, line, column, code and message; the first step's
/// occurrence stands and counts the rest.
fn fold<'a>(items: impl Iterator<Item = &'a (String, Found)>) -> Vec<Diag> {
    let mut out: Vec<Diag> = Vec::new();
    let mut at: HashMap<crate::parse::DiagKey, usize> = HashMap::new();
    for (step, f) in items {
        let k = (
            f.file.clone(),
            f.line,
            f.col,
            f.code.clone(),
            f.message.clone(),
        );
        match at.get(&k) {
            Some(&i) => out[i].count += f.count,
            None => {
                at.insert(k, out.len());
                out.push(Diag {
                    step: step.clone(),
                    file: f.file.clone(),
                    line: f.line,
                    col: f.col,
                    code: f.code.clone(),
                    message: f.message.clone(),
                    count: f.count,
                    start: f.start,
                    end: f.end,
                    source: f.source.clone(),
                });
            }
        }
    }
    out
}

pub use crate::client::summary::{bounded, bounded_with, portable, portable_with};

/// The overall status from the steps: a failure wins, then a missing need, then a stop.
pub fn overall(steps: &[StepSummary]) -> BuildStatus {
    let has = |st: StepStatus| steps.iter().any(|s| s.status == st);
    if has(StepStatus::Fail) {
        BuildStatus::Fail
    } else if has(StepStatus::NotRun) {
        BuildStatus::NotRun
    } else if has(StepStatus::Stopped) {
        BuildStatus::Stopped
    } else if has(StepStatus::Running) {
        BuildStatus::Running
    } else if steps.is_empty() {
        BuildStatus::NotRun
    } else {
        BuildStatus::Pass
    }
}

/// The step outcomes the text summary counts: passed, failed and skipped.
#[cfg(test)]
fn step_counts(s: &Summary) -> (usize, usize, usize) {
    let count = |status: StepStatus| s.steps.iter().filter(|x| x.status == status).count();
    (
        count(StepStatus::Pass),
        count(StepStatus::Fail),
        count(StepStatus::Skipped),
    )
}

pub fn ms(ms: u64) -> String {
    if ms < 10_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 120_000 {
        format!("{}s", ms / 1000)
    } else if ms < 7_200_000 {
        format!("{}m{:02}s", ms / 60_000, (ms / 1000) % 60)
    } else {
        format!("{}h{:02}m", ms / 3_600_000, (ms / 60_000) % 60)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::build::{BUILD_VERSION, Platform, SlotUse, Tests};
    use crate::parse::Severity;

    pub(crate) fn sample() -> Summary {
        Summary {
            reused: None,
            builder_job: false,
            slot: None,
            slot_reason: None,
            worktree: false,
            reoffered_from: None,
            queued_ms: None,
            queue_position: None,
            source_head: None,
            checkout_sha: None,
            tree: None,
            v: BUILD_VERSION,
            id: "20261127-083000-3fa9c1".into(),
            repo: "demo".into(),
            head: Some("8a5c3d264c2edbbdaa61530d810bff276c3eebba".into()),
            base: None,
            base_sha: None,
            dirty: false,
            host: "lab1".into(),
            platform: Platform::Linux,
            executor: "local".into(),
            proxy: None,
            requester: None,
            issue: None,
            status: BuildStatus::Fail,
            reason: None,
            not_run_cause: None,
            recipe_rev: Some(1),
            started_at: "20261127T083000Z".into(),
            ended_at: None,
            wall_ms: 75_000,
            log_dir: "/w/build-logs/20261127-083000-3fa9c1".into(),
            resources: Vec::new(),
            steps: vec![],
            total_steps: None,
            errors: vec![],
            errors_total: 0,
            tests: Tests::default(),
            warnings_total: 0,
            warnings: BTreeMap::new(),
            cxx_cache_unsaved: None,
            admission: None,
        }
    }

    #[test]
    fn shared_summaries_omit_local_log_paths() {
        let mut s = sample();
        let mut step = StepSummary::new("test", StepStatus::Pass);
        step.log = Some("/private/logs/test.log".into());
        s.steps.push(step);
        let hub = bounded(&s);
        assert!(hub.log_dir.is_empty());
        assert!(hub.steps[0].log.is_none());
        let receipt: Summary = serde_json::from_str(&crate::store::receipt_body(&s)).unwrap();
        assert!(receipt.log_dir.is_empty());
        assert!(receipt.steps[0].log.is_none());
        assert_eq!(s.steps[0].log.as_deref(), Some("/private/logs/test.log"));
    }

    #[test]
    fn bounded_text() {
        let mut s = sample();
        let mut c = Collect::default();
        let mut p = Parsed::default();
        for i in 0..300 {
            let mut f = Found::new(Severity::Error, "x".repeat(900) + &i.to_string(), 0, 10);
            f.file = Some(format!("src/f{i}.rs"));
            f.line = Some(i);
            p.errors.push(f.clone());
            if i < 3 {
                p.errors.push(f); // the same again: folded
            }
            p.tests.push(crate::parse::TestCase {
                name: format!("t{i}"),
                outcome: Outcome::Fail,
                message: "assertion failed\nleft: 1\nright: 2".into(),
                start: 0,
                end: 1,
                source: None,
                group: None,
            });
        }
        let mut w = Found::new(Severity::Warning, "unused", 0, 1);
        w.code = Some("unused_variables".into());
        p.warnings.push(w);
        c.add("test", p);
        s.steps.push(StepSummary::new("test", StepStatus::Fail));
        c.fill(&mut s);
        assert_eq!(s.errors_total, 300);
        assert_eq!(s.errors.len(), KEEP);
        assert_eq!(s.errors[0].count, 2);
        assert_eq!(s.tests.failed, 300);
        assert_eq!(s.warnings["unused_variables"], 1);
        let t = render(&s);
        assert!(t.len() <= TEXT_LIMIT, "{}", t.len());
        assert!(t.contains("errors: 300"), "{t}");
        assert!(t.starts_with(
            "build 20261127-083000-3fa9c1 demo at 8a5c3d264c2e on lab1 (linux): FAIL in 75s"
        ));
        let b = bounded(&s);
        assert_eq!(b.errors.len(), SHOWN);
        assert!(b.errors[0].message.len() <= crate::client::summary::HUB_MESSAGE);
    }

    #[test]
    fn statuses() {
        let st = |x| StepSummary::new("a", x);
        assert_eq!(overall(&[st(StepStatus::Pass)]), BuildStatus::Pass);
        assert_eq!(
            overall(&[st(StepStatus::Pass), st(StepStatus::NotRun)]),
            BuildStatus::NotRun
        );
        assert_eq!(
            overall(&[st(StepStatus::NotRun), st(StepStatus::Fail)]),
            BuildStatus::Fail
        );
        assert_eq!(overall(&[]), BuildStatus::NotRun);
        assert_eq!(ms(1500), "1.5s");
        assert_eq!(ms(75_000), "75s");
        assert_eq!(ms(200_000), "3m20s");
    }

    /// hgl-ai#992: a gate build that kept going reports each outcome on its own line and
    /// keeps every skip's reason, while its overall status stays failed.
    #[test]
    fn kept_going_steps_are_counted_by_outcome() {
        let mut s = sample();
        let mut failed = StepSummary::new("failed", StepStatus::Fail);
        failed.exit = Some(1);
        let mut dependent = StepSummary::new("dependent", StepStatus::Skipped);
        dependent.reason = Some("needs step failed, which did not pass".into());
        s.steps.extend([
            StepSummary::new("passed", StepStatus::Pass),
            failed,
            dependent,
        ]);
        assert_eq!(s.status, overall(&s.steps));
        let t = render(&s);
        assert!(t.contains("steps: 1 passed, 1 failed, 1 skipped"), "{t}");
        assert!(t.contains("needs step failed, which did not pass"), "{t}");
        assert_eq!(step_counts(&s), (1, 1, 1));
    }

    /// hgl-ai#1065: a builder job's summary says whether it started warm or cold, in the
    /// text and the JSON; a local run's says neither.
    #[test]
    fn a_builder_job_says_warm_or_cold() {
        let mut s = sample();
        assert!(!render(&s).contains("cold") && !render(&s).contains("warm"));
        s.slot = Some(SlotUse::Cold);
        assert!(
            render(&s).contains("\n  cold: from scratch, without using the change's warm slot\n")
        );
        assert!(crate::store::receipt_body(&s).contains(r#""slot":"cold""#));
        let reason = "builder roots changed from generation 1 to 2";
        s.slot_reason = Some(reason.into());
        assert!(render(&s).contains(reason));
        let receipt: serde_json::Value =
            serde_json::from_str(&crate::store::receipt_body(&s)).unwrap();
        assert_eq!(receipt["slot_reason"], reason);
        s.slot = Some(SlotUse::Warm);
        s.slot_reason = None;
        assert!(render(&s).contains("\n  warm: in the change's build slot\n"));
    }

    /// hgl-ai#6257: a cache that was not saved is one line, in the text, in the record that
    /// `build status` prints and in the JSON.
    #[test]
    fn a_cache_that_was_not_saved_is_one_line() {
        let mut s = sample();
        let row = |s: &Summary| serde_json::to_value(bounded(s)).unwrap();
        assert!(!render(&s).contains("C++ cache"));
        assert!(row(&s).get("cxx_cache_unsaved").is_none());
        s.cxx_cache_unsaved = Some("Invalid cross-device link\n(os error 18)".into());
        let line = "C++ cache not saved: Invalid cross-device link";
        for text in [render(&s), crate::render::status(&row(&s))] {
            let found: Vec<_> = text.lines().filter(|l| l.contains("os error 18")).collect();
            assert_eq!(found.len(), 1, "{text}");
            assert!(found[0].trim_start().starts_with(line), "{text}");
        }
        // More steps than the text has room for do not cut it.
        for i in 0..67 {
            let mut step = StepSummary::new(format!("{i:0>40}"), StepStatus::Skipped);
            step.reason = Some("its inputs did not change ".repeat(4));
            s.steps.push(step);
        }
        let text = render(&s);
        assert!(text.contains("... cut; read summary.json"), "{text}");
        assert!(text.contains(line), "{text}");
    }

    /// hgl-ai#1662: a build answered from an identical execution names it, in the text
    /// and the JSON.
    #[test]
    fn a_reused_build_names_the_build_that_ran() {
        let mut s = sample();
        assert!(!render(&s).contains("reused"));
        s.reused = Some(crate::build::Reused {
            from: "20261211-100000-aaaaaa".into(),
            host: "lab1".into(),
            how: crate::build::ReuseKind::Pass,
        });
        let text = render(&s);
        assert!(
            text.contains("\n  reused: answered by the recent pass of the identical build 20261211-100000-aaaaaa on lab1;"),
            "{text}"
        );
        let body = crate::store::receipt_body(&s);
        assert!(
            body.contains(
                r#""reused":{"from":"20261211-100000-aaaaaa","host":"lab1","how":"pass"}"#
            ),
            "{body}"
        );
    }

    /// hgl-ai#1321: a worktree build is marked in the text and the JSON, and says how long
    /// it queued; a pushed build says neither.
    #[test]
    fn a_worktree_build_is_marked_and_says_its_queue_time() {
        let mut s = sample();
        let plain = render(&s);
        assert!(
            !plain.contains("worktree") && !plain.contains("queued"),
            "{plain}"
        );
        assert!(!crate::store::receipt_body(&s).contains("worktree"));
        s.worktree = true;
        s.dirty = true;
        s.queued_ms = Some(12_500);
        let text = render(&s);
        let first = text.lines().next().unwrap();
        assert!(first.contains("+worktree on "), "{first}");
        assert!(!first.contains("+changes"), "{first}");
        assert!(text.contains("\n  worktree build: "), "{text}");
        assert!(text.contains("no verdict"), "{text}");
        assert!(
            text.contains("\n  queued 12s before it started\n"),
            "{text}"
        );
        let body = crate::store::receipt_body(&s);
        assert!(
            body.contains(r#""worktree":true"#) && body.contains(r#""queued_ms":12500"#),
            "{body}"
        );
    }
}
