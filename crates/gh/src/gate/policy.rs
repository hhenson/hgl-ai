//! Evidence shared by the incremental gate and the read-only Land report.
//! Keep fetching, rendering and actions in the callers.
use std::collections::BTreeMap;

use hgl_ai_proto::{Family, Verdict};
use regex::Regex;

use super::{CheckRun, GateFailure, GateRules, VerdictResult, VerdictState, carry};

/// Incomplete comparisons establish neither a build skip nor a hosted relaxation.
pub(crate) fn comparison_paths(
    read: crate::Result<Vec<crate::forge::ChangedPath>>,
) -> crate::Result<Vec<crate::forge::ChangedPath>> {
    match read {
        Err(crate::Error::IncompleteComparison(_)) => Ok(Vec::new()),
        result => result,
    }
}

/// Notes are bound to this PR, delta bases to actual main. The build reader
/// verifies the exact pair (or a proven equivalent landing tree) before use.
pub(crate) struct Snapshot<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub head: &'a str,
    pub main: Option<&'a str>,
    pub reviews: Reviews<'a>,
    pub required: &'a [String],
    pub states: Option<&'a [VerdictResult]>,
    pub skipped: bool,
    pub comparison: &'a [crate::forge::ChangedPath],
    pub checks: Option<&'a [CheckRun]>,
}

impl<'a> Snapshot<'a> {
    pub fn at_head(&self) -> Review {
        self.reviews.at(self.head)
    }

    pub fn patch_passed(&self, proof: &carry::SamePatch) -> bool {
        !self.skipped
            && self.main.zip(self.states).is_some_and(|(main, states)| {
                self.builds().passed() && proof.passed(self.head, main, states)
            })
    }

    pub fn builds(&self) -> Builds<'a> {
        Builds::judge(self.required, self.states.unwrap_or_default())
    }

    pub fn hosted<'b>(&'b self, rules: CheckRules<'b>) -> Checks<'b> {
        rules.judge(self.checks, self.skipped, self.comparison)
    }
}

/// A build skip can restore mandatory hosted checks. Otherwise a path
/// comparison only matters if relaxation could clear every outstanding job.
pub(crate) fn needs_comparison(rules: &GateRules, checks: Option<&[CheckRun]>) -> bool {
    (!rules.verdicts.is_empty() && !rules.verdicts_skip_paths.is_empty())
        || CheckRules::from(rules)
            .judge(checks, rules.verdicts_skipped, &[])
            .needs_paths
}

impl<'a> CheckRules<'a> {
    fn judge(
        self,
        checks: Option<&'a [CheckRun]>,
        skipped: bool,
        comparison: &[crate::forge::ChangedPath],
    ) -> Checks<'a> {
        let mut result = Checks {
            advisory: self.advisory && !skipped,
            unread: checks.is_none(),
            ..Checks::default()
        };
        if result.advisory {
            return result;
        }
        let Some(checks) = checks else {
            return result;
        };
        let required = self
            .required
            .iter()
            .chain(self.relax_required.iter().filter(|_| skipped));
        for name in required.clone() {
            if !checks.iter().any(|c| c.name == *name) && !result.absent.contains(&name.as_str()) {
                result.absent.push(name);
            }
        }
        let prerequisites = !self.relax_paths.is_empty()
            && self
                .relax_required
                .iter()
                .all(|n| checks.iter().any(|c| c.name == *n && c.passed()));
        let optional = |name: &str| {
            !required.clone().any(|n| n == name)
                && self.relax_optional.iter().any(|r| r.is_match(name))
        };
        for check in checks {
            if check.failed() {
                result.failed.push(&check.name);
            } else if check.passed() {
                result.passed += 1;
            } else {
                result.open.push(&check.name);
            }
        }
        result.needs_paths = prerequisites
            && result.absent.is_empty()
            && result.failed.is_empty()
            && !result.open.is_empty()
            && result.open.iter().all(|name| optional(name));
        if prerequisites && super::every_path_matches(comparison, self.relax_paths) {
            result.relaxed = true;
            result.open.retain(|name| !optional(name));
        }
        result
    }
}

/// Keep the receipt for item 2 even when item 4 blocks it. The index
/// identifies the original record, independent of delivery order.
#[derive(Default, Clone, Copy)]
pub(crate) struct Review {
    clean: Option<(u64, usize)>,
    finding: Option<u64>,
}

impl Review {
    pub fn clean(self) -> Option<usize> {
        self.clean.map(|(_, index)| index)
    }

    pub fn open(self, seq: u64) -> bool {
        self.clean.is_none_or(|(clean, _)| seq > clean)
    }

    pub fn verdict(self) -> Option<Verdict> {
        if self.finding.is_some_and(|seq| self.open(seq)) {
            Some(Verdict::Findings)
        } else {
            self.clean.map(|_| Verdict::Clean)
        }
    }
}

#[derive(Default)]
pub(crate) struct Reviews<'a>(BTreeMap<&'a str, Review>);

impl<'a> Reviews<'a> {
    pub fn record(
        &mut self,
        head: &'a str,
        seq: u64,
        index: usize,
        verdict: Verdict,
        independent: bool,
    ) {
        match verdict {
            Verdict::Findings => {
                let r = self.0.entry(head).or_default();
                r.finding = Some(seq.max(r.finding.unwrap_or_default()));
            }
            Verdict::Clean if independent => {
                let r = self.0.entry(head).or_default();
                r.clean = Some((seq, index).max(r.clean.unwrap_or_default()));
            }
            Verdict::Clean => {}
        }
    }

    pub fn at(&self, head: &str) -> Review {
        self.0.get(head).copied().unwrap_or_default()
    }

    pub fn can_carry(&self, head: &str) -> bool {
        self.at(head).verdict().is_none()
            && self.0.values().any(|r| r.verdict() == Some(Verdict::Clean))
    }

    pub fn verdicts(&self) -> BTreeMap<&'a str, Verdict> {
        self.0
            .iter()
            .filter_map(|(&head, r)| Some((head, r.verdict()?)))
            .collect()
    }
}

/// Callers establish that an implementation family is known before
/// adding signers to the exclusion set.
pub(crate) fn independent<'a>(
    family: Family,
    excluded: impl IntoIterator<Item = &'a Family>,
) -> bool {
    !excluded.into_iter().any(|f| *f == family)
}

#[derive(Default)]
pub(crate) struct Builds<'a> {
    pub failed: Vec<(&'a str, &'a str)>,
    pub not_run: Vec<(&'a str, &'a str)>,
    pub passes: Vec<(&'a str, &'a str)>,
    pub building: Vec<(&'a str, &'a str)>,
    pub missing: Vec<(&'a str, Option<&'a str>)>,
    pub pending: Vec<&'a str>,
    pub absent: Vec<&'a str>,
}

impl<'a> Builds<'a> {
    pub fn judge(required: &'a [String], states: &'a [VerdictResult]) -> Self {
        let mut result = Self::default();
        for (name, state) in states {
            match state {
                VerdictState::Fail(d) => result.failed.push((name, d)),
                VerdictState::NotRun(d) => result.not_run.push((name, d)),
                VerdictState::Pass(value) => result.passes.push((name, value)),
                VerdictState::Building(detail) => result.building.push((name, detail)),
                VerdictState::Missing(detail) => result.missing.push((name, detail.as_deref())),
            }
        }
        for name in required {
            if result.pending.contains(&name.as_str()) {
                continue;
            }
            if !states.iter().any(|(n, _)| n == name) {
                result.absent.push(name);
                result.pending.push(name);
            } else if result.building.iter().any(|(n, _)| n == name)
                || result.missing.iter().any(|(n, _)| n == name)
            {
                result.pending.push(name);
            }
        }
        result
    }

    pub fn passed(&self) -> bool {
        self.pending.is_empty() && self.failed.is_empty() && self.not_run.is_empty()
    }

    pub fn failure(&self, conflict: bool) -> Option<(GateFailure, String)> {
        if let Some((name, detail)) = self.failed.first() {
            return Some((GateFailure::BuildFailed, format!("{name} {detail}")));
        }
        if !conflict && let Some((name, detail)) = self.not_run.first() {
            return Some((GateFailure::BuildNotRun, format!("{name} {detail}")));
        }
        None
    }
}

pub(crate) struct CheckRules<'a> {
    pub advisory: bool,
    pub required: &'a [String],
    pub relax_paths: &'a [Regex],
    pub relax_required: &'a [String],
    pub relax_optional: &'a [Regex],
}

impl<'a> From<&'a GateRules> for CheckRules<'a> {
    fn from(rules: &'a GateRules) -> Self {
        Self {
            advisory: rules.hosted_advisory_after_builds(),
            required: &rules.required_checks,
            relax_paths: &rules.relax_paths,
            relax_required: &rules.relax_required,
            relax_optional: &rules.relax_optional,
        }
    }
}

#[derive(Default)]
pub(crate) struct Checks<'a> {
    pub unread: bool,
    pub advisory: bool,
    pub failed: Vec<&'a str>,
    pub absent: Vec<&'a str>,
    pub open: Vec<&'a str>,
    pub needs_paths: bool,
    pub relaxed: bool,
    pub passed: usize,
}

pub(crate) fn tiered(repo: &str, branch: &str) -> bool {
    repo.eq_ignore_ascii_case(crate::tier::LANDING_REPO) || branch.starts_with("release-bump/")
}

pub(crate) fn needs_receipt(
    configured: bool,
    tool_made: bool,
    tier: Option<crate::tier::LandingTier>,
) -> bool {
    configured && !tool_made && tier != Some(crate::tier::LandingTier::RecordedBump)
}
