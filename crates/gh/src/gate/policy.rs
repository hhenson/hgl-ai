//! Evidence shared by the incremental gate and the read-only Land report.
//! The three review callers share the same task and diff classification.
use std::collections::BTreeMap;

use hgl_ai_proto::{Family, Verdict};
use regex::Regex;

use super::{CheckRun, GateFailure, GateRules, VerdictResult, VerdictState, carry};

mod neon;
pub(crate) use neon::{StageReviewers, VerifiedReviews};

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
    pub(crate) fn judge(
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Model {
    Sol,
    Astra,
    Neon,
}

impl Model {
    pub fn receipt(family: Family, model: &str) -> Option<Self> {
        if family == Family::Gemini {
            let version = model.strip_prefix("gemini-")?.strip_suffix("-neon")?;
            return (!version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()))
                .then_some(Self::Neon);
        }
        Self::parse(family, model)
    }

    pub fn serves(self, hosts: &[hgl_ai_proto::HostRecord], seat: &hgl_ai_proto::Seat) -> bool {
        let mut records = hosts
            .iter()
            .flat_map(|h| &h.seats)
            .filter(|r| &r.seat == seat)
            .peekable();
        let Some(&first) = records.peek() else {
            return false;
        };
        // A receipt must match every live advertisement of the seat exactly.
        Self::receipt(first.family, &first.model) == Some(self)
            && records.all(|r| {
                r.role == hgl_ai_proto::Role::Reviewer
                    && r.family == first.family
                    && r.model == first.model
                    && (self != Self::Neon || r.runtime == hgl_ai_proto::Runtime::Agy)
            })
    }

    pub fn serves_stage(
        self,
        hosts: &[hgl_ai_proto::HostRecord],
        seat: &hgl_ai_proto::Seat,
    ) -> bool {
        self.serves(hosts, seat)
            && (self != Self::Astra
                || hosts
                    .iter()
                    .flat_map(|h| &h.seats)
                    .filter(|r| &r.seat == seat)
                    .all(|r| matches!(r.effort.as_deref(), Some("high" | "xhigh"))))
    }

    pub fn parse(family: Family, model: &str) -> Option<Self> {
        if family != Family::Gpt {
            return None;
        }
        let (version, name) = model.strip_prefix("gpt-")?.split_once('-')?;
        let (major, minor) = version.split_once('.')?;
        if [major, minor]
            .iter()
            .any(|v| v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        match name {
            "sol" => Some(Self::Sol),
            "astra" => Some(Self::Astra),
            _ => None,
        }
    }
}

/// Choose a re-review path for moved train cars, including older cars
/// without a bound ledger. The landing decision still requires the ledger.
pub(crate) async fn review_authors(
    bus: &hgl_ai_bus::Bus,
    repo: &str,
    pr: u64,
    branch: &str,
) -> crate::Result<crate::authors::Authorship> {
    Ok(
        match crate::authors::authors_or_branch_tasks(bus, repo, pr, branch).await {
            Ok(bound) => bound,
            Err(crate::Error::Invalid(e)) if e == crate::authors::TASK_UNKNOWN => {
                let trees = bus.trees_strict().await?;
                let issue = crate::state::pr_task(&trees, repo, branch, pr);
                crate::authors::Authorship {
                    seats: crate::state::author_seats(&trees, repo, branch, issue, &[], &[])
                        .into_iter()
                        .map(|seat| seat.to_string())
                        .collect(),
                    families: crate::state::author_families(&trees, repo, issue),
                    tasks: [issue].into(),
                }
            }
            Err(e) => return Err(e),
        },
    )
}

pub(crate) fn gpt(authors: &[Family]) -> bool {
    !authors.is_empty() && authors.iter().all(|f| *f == Family::Gpt)
}

pub(crate) fn exclusions(authors: &[Family]) -> std::collections::BTreeSet<Family> {
    if gpt(authors) {
        Default::default()
    } else {
        authors.iter().copied().collect()
    }
}

/// A missing or ambiguous task class cannot establish the exception.
fn non_complex_label(labels: &[String]) -> bool {
    let mut classes = labels
        .iter()
        .filter_map(|label| {
            let (key, value) = label.split_once(':')?;
            key.eq_ignore_ascii_case("complexity").then_some(value)
        })
        .peekable();
    classes.peek().is_some()
        && classes.all(|value| {
            value.eq_ignore_ascii_case("simple") || value.eq_ignore_ascii_case("standard")
        })
}

/// These failures apply beyond one pull request. Never treat one as missing evidence.
pub(crate) fn stop_round(error: &crate::Error) -> bool {
    matches!(
        error,
        crate::Error::RateLimited(_)
            | crate::Error::Held { .. }
            | crate::Error::LeaseLost(_)
            | crate::Error::Auth(_)
    )
}

pub(crate) fn bound_task(issue: &crate::forge::IssueRef, task: &crate::forge::TierIssue) -> bool {
    !task.is_pull_request
        && issue.number == task.number
        && task.full_repo.eq_ignore_ascii_case(&issue.full_repo)
}

/// Only the bound task can establish standard or simple work. A small
/// change to a complex task still requires the complex review path.
pub(crate) async fn non_complex(
    forge: &impl crate::forge::Forge,
    s: &crate::Settings,
    repo: &str,
    tasks: &std::collections::BTreeSet<u64>,
) -> crate::Result<bool> {
    for &number in tasks {
        let issue = crate::forge::IssueRef::new(s.full(repo), number);
        match forge.tier_issue(&issue).await {
            Ok(Some(task)) if bound_task(&issue, &task) && non_complex_label(&task.labels) => {}
            Err(e) if stop_round(&e) => return Err(e),
            _ => return Ok(false),
        }
    }
    Ok(!tasks.is_empty())
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Rule {
    #[default]
    Independent,
    Sol,
    Final,
}

impl Rule {
    pub fn for_authors(authors: &[Family], non_complex: bool) -> Self {
        if !gpt(authors) {
            Self::Independent
        } else if non_complex {
            Self::Sol
        } else {
            Self::Final
        }
    }
}

/// The selected ROLE-11 evidence, pinned to both inputs to the merge.
/// A later dispatch replaces the earlier decision, even if Sol no longer suffices.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SolApproval {
    pub main: String,
    pub head: String,
    pub reviewer: String,
    pub model: String,
}

impl SolApproval {
    pub fn key(repo: &str, pr: u64) -> String {
        format!("review.approved.{repo}.{pr}")
    }

    /// Publish the decision only at dispatch, under the same fence as the intent.
    pub async fn dispatch(
        bus: &hgl_ai_bus::Bus,
        lock: &crate::lock::LandLock,
        repo: &str,
        pr: u64,
        approval: &Option<Self>,
    ) -> crate::Result<()> {
        let key = Self::key(repo, pr);
        if approval.is_some() || bus.state_get(&key).await?.is_some() {
            let value = serde_json::to_string(approval).expect("approval encodes");
            lock.write_under_fence(bus, &key, &value).await?;
        }
        Ok(())
    }

    pub async fn record(
        bus: &hgl_ai_bus::Bus,
        repo: &str,
        pr: u64,
        revision: u64,
        approval: Option<Self>,
    ) -> crate::Result<()> {
        if approval.is_some() || revision != 0 {
            bus.state_update(
                &Self::key(repo, pr),
                &serde_json::to_string(&approval).expect("approval encodes"),
                revision,
            )
            .await?;
        }
        Ok(())
    }
}

/// Keep the receipt for item 2 even when item 4 blocks it. The index
/// identifies the original record, independent of delivery order.
#[derive(Default, Clone, Copy)]
pub(crate) struct Review {
    rule: Rule,
    first: bool,
    astra: bool,
    independent_first: bool,
    clean: Option<(u64, usize)>,
    finding: Option<u64>,
}

impl Review {
    pub fn has_sol(self) -> bool {
        self.first
    }

    pub fn missing(self) -> Option<&'static str> {
        match self.rule {
            Rule::Independent => None,
            Rule::Final if self.first => {
                Some("need a clean high-effort Astra final after Sol at this head")
            }
            Rule::Sol | Rule::Final => {
                Some("need a clean Neon or fallback Sol review at this head")
            }
        }
    }

    pub fn sol_only(self) -> Option<usize> {
        self.clean().filter(|_| {
            self.rule == Rule::Sol
                && !self.independent_first
                && !self.astra
                && self.verdict() == Some(Verdict::Clean)
        })
    }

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

// A seat can change models. Keep candidates until the finding cutoff
// and the other stage's reviewer are both known, independent of read order.
#[derive(Default)]
struct Rounds<'a> {
    review: Review,
    first_finding: Option<u64>,
    neon: Option<(u64, usize)>,
    first: Vec<(u64, usize, &'a str)>,
    astra: Vec<(u64, usize, &'a str)>,
}

#[derive(Default)]
pub(crate) struct Reviews<'a> {
    rule: Rule,
    verified: Option<&'a VerifiedReviews>,
    by_head: BTreeMap<&'a str, Rounds<'a>>,
}

impl<'a> Reviews<'a> {
    pub fn for_pull(rule: Rule, verified: Option<&'a VerifiedReviews>) -> Self {
        Self {
            rule,
            verified,
            ..Self::default()
        }
    }

    pub fn new(rule: Rule) -> Self {
        Self {
            rule,
            ..Self::default()
        }
    }

    pub fn record_receipt(
        &mut self,
        head: &'a str,
        seq: u64,
        index: usize,
        verdict: Verdict,
        eligible: bool,
        (family, model, reviewer, base): (Family, &str, &'a str, Option<&str>),
    ) {
        let kind = Model::receipt(family, model);
        let eligible = eligible
            && (self.rule == Rule::Independent
                || !matches!(kind, Some(Model::Neon | Model::Astra))
                || self
                    .verified
                    .is_some_and(|proof| proof.eligible(head, seq, reviewer, family, model, base)));
        self.record(head, seq, index, verdict, eligible, (kind, reviewer));
    }

    pub fn record(
        &mut self,
        head: &'a str,
        seq: u64,
        index: usize,
        verdict: Verdict,
        eligible: bool,
        (model, reviewer): (Option<Model>, &'a str),
    ) {
        let r = self.by_head.entry(head).or_default();
        let at = Some((seq, index));
        if verdict == Verdict::Findings {
            r.review.finding = r.review.finding.max(Some(seq));
            if matches!(model, Some(Model::Neon | Model::Sol)) {
                r.first_finding = r.first_finding.max(Some(seq));
            }
        } else if eligible {
            match (self.rule, model) {
                (Rule::Independent, _) => r.review.clean = r.review.clean.max(at),
                (_, Some(Model::Neon)) => r.neon = r.neon.max(at),
                (_, Some(Model::Sol)) => r.first.push((seq, index, reviewer)),
                (_, Some(Model::Astra)) => r.astra.push((seq, index, reviewer)),
                _ => {}
            }
        }
    }

    /// A pending request and a completed final cover the same first round.
    pub fn follows_first(&self, head: &str, seq: u64, reviewer: &str) -> bool {
        self.first_before(head, seq, reviewer).is_some()
    }

    pub fn first_before(&self, head: &str, seq: u64, reviewer: &str) -> Option<usize> {
        let rounds = self.by_head.get(head)?;
        rounds
            .first
            .iter()
            .copied()
            .filter(|&(prior, _, seat)| {
                prior < seq && seat != reviewer && rounds.first_finding.is_none_or(|f| f < prior)
            })
            .max()
            .map(|(_, i, _)| i)
    }

    pub fn at(&self, head: &str) -> Review {
        let Some(rounds) = self.by_head.get(head) else {
            return Review {
                rule: self.rule,
                ..Default::default()
            };
        };
        let first = rounds
            .first
            .iter()
            .filter(|(seq, ..)| rounds.first_finding.is_none_or(|f| f < *seq));
        let mut r = rounds.review;
        r.rule = self.rule;
        r.first = first.clone().next().is_some();
        r.astra = !rounds.astra.is_empty();
        r.clean = match self.rule {
            Rule::Independent => r.clean,
            Rule::Sol => first.map(|&(seq, i, _)| (seq, i)).max(),
            Rule::Final => rounds
                .astra
                .iter()
                .filter(|(seq, _, seat)| self.follows_first(head, *seq, seat))
                .map(|&(seq, i, _)| (seq, i))
                .max(),
        };
        // Prefer an independent first review. A later finding must still
        // be answered, even when a Sol round was completed earlier.
        if let Some(neon) = rounds.neon
            && rounds.first_finding.is_none_or(|seq| seq < neon.0)
            && r.finding.is_none_or(|seq| seq < neon.0)
        {
            r.clean = Some(neon);
            r.first = false;
            r.independent_first = true;
        }
        r
    }

    pub fn can_carry(&self, head: &str) -> bool {
        self.rule == Rule::Independent
            && self.at(head).verdict().is_none()
            && self
                .by_head
                .values()
                .any(|r| r.review.verdict() == Some(Verdict::Clean))
    }

    pub fn verdicts(&self) -> BTreeMap<&'a str, Verdict> {
        self.by_head
            .keys()
            .filter_map(|&head| {
                let verdict = self.at(head).verdict()?;
                (self.rule == Rule::Independent || verdict == Verdict::Findings)
                    .then_some((head, verdict))
            })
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
