//! Review routing for an exact pull request head (hgl-ai#195).

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::lock::LandLock;
use crate::table::PrInfo;
use crate::{Error, GateRules, Result, Settings, exec, invalid, state};

pub(crate) const LANDING_REPO: &str = "hgl-ai";
const TIER_LABELS: [(u8, &str); 3] = [(3, "tier-3"), (2, "tier-2"), (1, "tier-1")];

pub(crate) fn landing_repo(repo: &str) -> Result<&str> {
    hgl_ai_proto::build::check_repo(repo).map_err(|_| invalid("invalid repository name"))?;
    Ok(canonical_repo(repo))
}

pub(crate) fn canonical_repo(repo: &str) -> &str {
    if repo.eq_ignore_ascii_case(LANDING_REPO) {
        LANDING_REPO
    } else {
        repo
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Assessment {
    pub head: String,
    pub tier: u8,
    pub paths: BTreeSet<String>,
    /// A PR or an associated issue carries `risk-high`.
    pub risk_high: bool,
}

#[derive(Deserialize)]
struct Pull {
    head: Head,
    base: Base,
    changed_files: usize,
    labels: Vec<Label>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct Head {
    sha: String,
    #[serde(rename = "ref")]
    branch: String,
    repo: Option<Repository>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct Base {
    sha: String,
    #[serde(rename = "ref")]
    branch: String,
    repo: Repository,
}

#[derive(Deserialize, PartialEq, Eq)]
struct Repository {
    #[serde(alias = "nameWithOwner")]
    full_name: String,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

fn find_label<'a>(labels: &'a [Label], name: &str) -> Option<&'a str> {
    labels
        .iter()
        .find(|label| label.name.eq_ignore_ascii_case(name))
        .map(|label| label.name.as_str())
}

fn has_label(labels: &[Label], name: &str) -> bool {
    find_label(labels, name).is_some()
}

fn highest_tier(labels: &[Label]) -> Option<u8> {
    TIER_LABELS
        .into_iter()
        .find_map(|(tier, name)| has_label(labels, name).then_some(tier))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingTier {
    Labeled(u8),
    /// A tier-1 release bump authenticated by the hub's exact PR record.
    RecordedBump,
    Missing(u8),
    TooLow {
        label: u8,
        minimum: u8,
    },
    Moved,
}

#[derive(Deserialize)]
struct ChangedFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    additions: u64,
    deletions: u64,
}

#[derive(Deserialize)]
struct Comparison {
    files: Vec<ChangedFile>,
}

impl ChangedFile {
    fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.filename.as_str()).chain(self.previous_filename.as_deref())
    }
}

fn test_only(path: &str) -> bool {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    name == "tests.rs" || name.ends_with("_tests.rs") || dir.split('/').any(|p| p == "tests")
}

fn tier_two_floor(path: &str) -> bool {
    matches!(path, "docs/roles.md" | "docs/protocol.md")
        || matches!(
            path.rsplit('/').next(),
            Some("AGENTS.md" | "Cargo.toml" | "Cargo.lock")
        )
        || path.starts_with(".github/workflows/")
        || path.starts_with("recipes/")
        || path.starts_with("skill/")
}

fn docs_or_tests(path: &str) -> bool {
    path == "README.md" || path.starts_with("docs/") || test_only(path)
}

fn classify<'a>(
    repo: &str,
    rules: &GateRules,
    files: &'a [ChangedFile],
    risk_high: bool,
    bug: bool,
) -> (u8, BTreeSet<&'a str>) {
    let paths = || files.iter().flat_map(ChangedFile::paths);
    let mut high: BTreeSet<_> = paths()
        .filter(|path| {
            rules
                .tier3_paths
                .iter()
                .any(|prefix| path.starts_with(prefix))
        })
        .collect();
    if repo == "hgl-ai" {
        high.extend(paths().filter(|path| {
            hgl_ai_config::github::unlisted_sensitive_path(path)
                && !rules
                    .tier3_new_exceptions
                    .iter()
                    .any(|except| except == path)
        }));
    }
    if risk_high || !high.is_empty() {
        return (3, high);
    }
    let ordinary: BTreeSet<_> = paths()
        .filter(|path| tier_two_floor(path) || !docs_or_tests(path))
        .collect();
    let small_fix = bug
        && files.len() <= 3
        && !paths().any(tier_two_floor)
        && files
            .iter()
            .filter(|file| !file.paths().all(test_only))
            .fold(0u64, |sum, file| {
                sum.saturating_add(file.additions)
                    .saturating_add(file.deletions)
            })
            <= 40;
    if !files.is_empty() && (ordinary.is_empty() || small_fix) {
        (1, paths().collect())
    } else {
        (2, ordinary)
    }
}

fn decode<T: DeserializeOwned>(what: &str, value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|e| Error::Response {
        what: what.into(),
        msg: e.to_string(),
    })
}

const CLOSING_ISSUES: &str =
    "query ClosingIssues($owner: String!, $name: String!, $endCursor: String) {
  rateLimit { cost remaining resetAt limit }
  repository(owner: $owner, name: $name) { pullRequest(number: PR_NUMBER) {
    closingIssuesReferences(first: 100, after: $endCursor) {
      pageInfo { hasNextPage endCursor }
      nodes { number repository { nameWithOwner } }
    }
  } }
}";

#[derive(Deserialize)]
struct LinkedIssue {
    number: u64,
    repository: Repository,
}

pub(crate) async fn closing_issue_pages<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
) -> Result<Vec<Value>> {
    let args = [("owner", s.owner.clone()), ("name", repo.to_string())];
    let query = CLOSING_ISSUES.replace("PR_NUMBER", &number.to_string());
    exec::graphql(gh, &query, &args, true).await
}

pub(crate) fn linked_issues(nodes: &Value) -> Result<Vec<(String, u64)>> {
    Ok(decode::<Vec<LinkedIssue>>("linked issues", nodes)?
        .into_iter()
        .map(|issue| {
            (
                issue.repository.full_name.to_ascii_lowercase(),
                issue.number,
            )
        })
        .collect())
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    labels: Vec<Label>,
    pull_request: Option<Value>,
    repository_url: String,
}

#[derive(Deserialize)]
struct LabelActor {
    login: String,
}

#[derive(Deserialize)]
struct LabelEvent {
    id: u64,
    created_at: DateTime<Utc>,
    actor: Option<LabelActor>,
}

/// A missing label clears the risk only if GitHub attributes its removal to the owner.
async fn risk_high<G: exec::Gh>(
    gh: &G,
    owner: &str,
    full: &str,
    number: u64,
    labels: &[Label],
) -> Result<bool> {
    if has_label(labels, "risk-high") {
        return Ok(true);
    }
    let endpoint = format!("repos/{full}/issues/{number}/events?per_page=100");
    let mut latest = None;
    let pages = exec::get_pages(gh, &endpoint)
        .await
        .map_err(landing_read_error)?;
    if pages.is_empty() {
        return Err(invalid("missing GitHub issue events page"));
    }
    for page in pages {
        let events = page
            .as_array()
            .ok_or_else(|| invalid("invalid GitHub issue events page"))?;
        for value in events {
            let event = value
                .get("event")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("invalid GitHub issue event"))?;
            if !matches!(event, "labeled" | "unlabeled") {
                continue;
            }
            let label = value
                .pointer("/label/name")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("GitHub label event has no label name"))?;
            if !label.eq_ignore_ascii_case("risk-high") {
                continue;
            }
            let change: LabelEvent = LabelEvent::deserialize(value)
                .map_err(|_| invalid("invalid GitHub risk-high event"))?;
            let removed_by_owner = event == "unlabeled"
                && change
                    .actor
                    .is_some_and(|actor| actor.login.eq_ignore_ascii_case(owner));
            let order = (change.created_at, change.id);
            if latest.is_none_or(|(previous, _)| order > previous) {
                latest = Some((order, removed_by_owner));
            }
        }
    }
    Ok(latest.is_some_and(|(_, removed_by_owner)| !removed_by_owner))
}

fn issue_repo(url: &str) -> Result<&str> {
    if let Some(repo) = url.strip_prefix("https://api.github.com/repos/")
        && let Some((owner, name)) = repo.split_once('/')
        && hgl_ai_proto::build::check_repo(owner).is_ok()
        && hgl_ai_proto::build::check_repo(name).is_ok()
    {
        return Ok(repo);
    }
    Err(invalid("invalid GitHub issue repository"))
}

#[allow(clippy::too_many_arguments)]
async fn issue_labels<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
    pr: &Pull,
    landing_tasks: &[u64],
    use_branch_task: bool,
    complete_labels: bool,
) -> Result<(bool, bool)> {
    let pages = closing_issue_pages(gh, s, repo, number).await?;
    let mut linked = BTreeSet::new();
    for page in pages {
        let issues = page
            .pointer("/data/repository/pullRequest/closingIssuesReferences/nodes")
            .unwrap_or(&Value::Null);
        linked.extend(linked_issues(issues)?);
    }
    let full = pr.base.repo.full_name.to_ascii_lowercase();
    let same_repo = pr
        .head
        .repo
        .as_ref()
        .is_some_and(|source| source.full_name.eq_ignore_ascii_case(&full));
    let mut tasks = BTreeSet::new();
    if same_repo {
        tasks.extend(landing_tasks.iter().map(|n| (full.clone(), *n)));
        if use_branch_task
            && (complete_labels || tasks.is_empty())
            && let Some(n) = state::issue_from_branch(&pr.head.branch, &s.branch_prefix)
        {
            tasks.insert((full.clone(), n));
        }
    }
    let mut issue_risk = false;
    let mut bug = same_repo && (!linked.is_empty() || !tasks.is_empty());
    for key in linked
        .iter()
        .chain(tasks.iter().filter(|key| !linked.contains(*key)))
    {
        let path = format!("repos/{}/issues/{}", key.0, key.1);
        let mut issue = match exec::get(gh, &path).await {
            Ok(value) => decode::<Issue>(&path, &value)?,
            Err(e)
                if !linked.contains(key)
                    && !landing_tasks.contains(&key.1)
                    && exec::is_not_found(&e) =>
            {
                bug = false;
                continue;
            }
            Err(e) => return Err(e),
        };
        if issue.pull_request.is_some() {
            bug = false;
            continue;
        }
        // The issue endpoint can return the target of a redirection.
        let returned_repo = issue_repo(&issue.repository_url)?;
        if complete_labels {
            let labels_path = format!(
                "repos/{returned_repo}/issues/{}/labels?per_page=100",
                issue.number
            );
            let pages = exec::get_pages(gh, &labels_path).await?;
            if pages.is_empty() {
                return Err(invalid("missing issue labels page"));
            }
            issue.labels.clear();
            for page in pages {
                issue
                    .labels
                    .extend(decode::<Vec<Label>>(&labels_path, &page)?);
            }
        }
        if !issue_risk {
            issue_risk =
                risk_high(gh, &s.owner, returned_repo, issue.number, &issue.labels).await?;
        }
        bug &= key.0 == full
            && returned_repo.eq_ignore_ascii_case(&full)
            && has_label(&issue.labels, "bug");
    }
    Ok((issue_risk, bug))
}

/// Read the automatic-landing policy for an exact PR head. Any failed or
/// incomplete read is an error and must prevent automatic landing.
pub async fn auto_land_block<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
    head: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    closes: Option<u64>,
) -> Result<Option<String>> {
    hgl_ai_proto::check_head(head)?;
    let full = s.full(repo);
    let path = format!("repos/{full}/pulls/{number}");
    let pr: Pull = decode(&path, &exec::get(gh, &path).await?)?;
    if pr.head.sha != head
        || pr.base.branch != "main"
        || !pr.base.repo.full_name.eq_ignore_ascii_case(&full)
        || !pr
            .head
            .repo
            .as_ref()
            .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&full))
    {
        return Err(invalid("automatic landing target changed"));
    }
    let labels_path = format!("repos/{full}/issues/{number}/labels?per_page=100");
    let pages = exec::get_pages(gh, &labels_path).await?;
    if pages.is_empty() {
        return Err(invalid("missing labels page"));
    }
    let mut labels = Vec::new();
    for page in pages {
        labels.extend(decode::<Vec<Label>>(&labels_path, &page)?);
    }
    let pr_risk = risk_high(gh, &s.owner, &full, number, &labels).await?;
    let issue_risk = if pr_risk {
        false
    } else {
        let trees = match bus {
            Some(bus) => bus.trees().await?,
            None => Vec::new(),
        };
        let tasks = [
            closes,
            state::registered_pr_task(&trees, repo, &pr.head.branch, number),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        issue_labels(gh, s, repo, number, &pr, &tasks, true, true)
            .await?
            .0
    };
    let current: Pull = decode(&path, &exec::get(gh, &path).await?)?;
    if current.head != pr.head || current.base != pr.base {
        return Err(invalid("automatic landing target changed"));
    }
    if pr_risk || issue_risk {
        return Ok(Some("risk-high".into()));
    }
    Ok(s.auto_land_block_labels(repo)
        .iter()
        .find(|name| has_label(&labels, name))
        .cloned())
}

/// Classify GitHub's PR diff at `head` without changing labels or coordinator state.
pub async fn evaluate<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
    head: &str,
) -> Result<Assessment> {
    hgl_ai_proto::check_head(head)?;
    assess(gh, s, repo, number, head, None, None)
        .await?
        .map(|(assessment, _, _)| assessment)
        .ok_or_else(|| {
            invalid(format!(
                "{repo} #{number} moved while checking {head}; refresh its head and base"
            ))
        })
}

async fn assess<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
    head: &str,
    main: Option<&str>,
    landing_task: Option<u64>,
) -> Result<Option<(Assessment, Pull, Value)>> {
    let full = s.full(repo);
    let path = format!("repos/{full}/pulls/{number}");
    let pr: Pull = decode(&path, &exec::get(gh, &path).await?)?;
    if pr.head.sha != head {
        return Ok(None);
    }
    let base = main.unwrap_or(&pr.base.sha);
    hgl_ai_proto::check_head(base)?;
    // Immutable SHAs keep the files bound to the requested head even if the branch is
    // force-pushed away and back. The first page holds the entire file list, up to 300.
    let compare = format!("repos/{full}/compare/{base}...{head}?per_page=1");
    let Comparison { files } = decode("comparison", &exec::get(gh, &compare).await?)?;
    // When main advanced, the PR's older file count cannot prove completeness.
    if files.len() >= crate::gate::COMPARE_FILE_LIMIT
        && (base != pr.base.sha || files.len() != pr.changed_files)
    {
        return Err(Error::TierComparisonLimit);
    }
    if base == pr.base.sha && files.len() != pr.changed_files {
        return Err(invalid(format!(
            "{repo} #{number} has an incomplete comparison at {head} ({} of {} files)",
            files.len(),
            pr.changed_files
        )));
    }
    if files.iter().any(|file| {
        file.filename.is_empty()
            || (file.status == "renamed"
                && file.previous_filename.as_deref().is_none_or(str::is_empty))
    }) {
        return Err(invalid(format!(
            "{repo} #{number} has a comparison file without a path"
        )));
    }
    let (issue_risk, bug) = issue_labels(
        gh,
        s,
        repo,
        number,
        &pr,
        &landing_task.into_iter().collect::<Vec<_>>(),
        main.is_none(),
        false,
    )
    .await?;
    let raw = exec::get(gh, &path).await?;
    let current: Pull = decode(&path, &raw)?;
    if current.head != pr.head
        || current.base.repo != pr.base.repo
        || current.base.branch != pr.base.branch
        || (main.is_none()
            && (current.base != pr.base || current.changed_files != pr.changed_files))
    {
        return Ok(None);
    }
    let risk_high = issue_risk || risk_high(gh, &s.owner, &full, number, &current.labels).await?;
    let (tier, paths) = classify(repo, &s.gate_rules(repo), &files, risk_high, bug);
    let bump_branch = current.head.branch.starts_with("release-bump/");
    let tier = if tier < 3
        && bump_branch
        && current.base.branch == "main"
        && current.base.repo.full_name.eq_ignore_ascii_case(&full)
        && current
            .head
            .repo
            .as_ref()
            .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&full))
        && raw["user"]["login"]
            .as_str()
            .is_some_and(|u| crate::bump::allowed_bump_author(u, s))
        && crate::bump::version_only(gh, &full, repo, base, head, &current.head.branch).await?
    {
        1
    } else if bump_branch {
        tier.max(2)
    } else {
        tier
    };
    let assessment = Assessment {
        head: head.to_string(),
        tier,
        paths: paths.into_iter().map(String::from).collect(),
        risk_high,
    };
    Ok(Some((assessment, current, raw)))
}

impl Pull {
    fn matches_ready(&self, raw: &Value, assessed: &Self, ready: &PrInfo, full: &str) -> bool {
        self.head == assessed.head
            && self.base == assessed.base
            && self.head.branch == ready.branch
            && self.base.branch == "main"
            && self.base.repo.full_name.eq_ignore_ascii_case(full)
            && raw["number"].as_u64() == Some(ready.row.number)
            && raw["state"].as_str() == Some("open")
            && raw["draft"].as_bool() == Some(false)
    }
}

/// Use the same minimum, manual raises and registered task as Ready labeling,
/// including when the label has not yet caught up with a new head.
pub(crate) async fn for_routing<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    ready: &PrInfo,
    task: u64,
) -> Result<Option<Assessment>> {
    let main = crate::gate::main_head(gh, s, &ready.row.repo).await?;
    for_routing_at(gh, s, ready, task, &main).await
}

pub(crate) async fn for_routing_at<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    ready: &PrInfo,
    task: u64,
    main: &str,
) -> Result<Option<Assessment>> {
    let repo = &ready.row.repo;
    let number = ready.row.number;
    let full = s.full(repo);
    let Some((mut assessment, assessed, _)) =
        assess(gh, s, repo, number, &ready.row.head, Some(main), Some(task)).await?
    else {
        return Ok(None);
    };
    if crate::gate::main_head(gh, s, repo).await? != main {
        return Ok(None);
    }
    let raw = exec::get(gh, &format!("repos/{full}/pulls/{number}")).await?;
    let current: Pull = decode("Ready pull request", &raw)?;
    if !current.matches_ready(&raw, &assessed, ready, &full) {
        return Ok(None);
    }
    assessment.tier = assessment
        .tier
        .max(highest_tier(&current.labels).unwrap_or(0));
    assessment.risk_high |= has_label(&current.labels, "risk-high");
    Ok(Some(assessment))
}

/// Apply the minimum for a Ready head under the coordinator's lease. `false` leaves
/// the Ready pending for the next round's snapshot.
pub(crate) async fn label_ready<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lock: &LandLock,
    ready: &PrInfo,
) -> Result<bool> {
    let repo = &ready.row.repo;
    let number = ready.row.number;
    let head = &ready.row.head;
    let full = s.full(repo);
    let pull_path = format!("repos/{full}/pulls/{number}");
    let labels_path = format!("repos/{full}/issues/{number}/labels");
    let result = async {
        check_ready_hold(bus).await?;
        let main = crate::gate::main_head(gh, s, repo).await?;
        let trees = bus.trees().await?;
        let task = state::registered_pr_task(&trees, repo, &ready.branch, number);
        let Some((assessment, assessed, _)) =
            assess(gh, s, repo, number, head, Some(&main), task).await?
        else {
            return Ok(false);
        };

        // At most one add and two deletes. Refresh after each write so a retry can
        // finish removing lower tiers if a previous round already added the new one.
        for writes in 0..=TIER_LABELS.len() {
            check_ready_hold(bus).await?;
            lock.confirm("checking Ready labels").await?;
            if crate::gate::main_head(gh, s, repo).await? != main {
                return Ok(false);
            }
            let raw = exec::get(gh, &pull_path).await?;
            let pr: Pull = decode("Ready pull request", &raw)?;
            if !pr.matches_ready(&raw, &assessed, ready, &full) {
                return Ok(false);
            }
            let minimum = if has_label(&pr.labels, "risk-high") {
                3
            } else {
                assessment.tier
            };
            let highest = highest_tier(&pr.labels).unwrap_or(0);
            let add = highest < minimum;
            let label = TIER_LABELS.into_iter().find_map(|(tier, name)| {
                if add {
                    (tier == minimum).then_some(name)
                } else if tier < highest {
                    find_label(&pr.labels, name)
                } else {
                    None
                }
            });
            let Some(label) = label else { return Ok(true) };
            if writes == TIER_LABELS.len() {
                break;
            }
            lock.confirm("writing Ready labels").await?;
            let write = if add {
                let body = serde_json::json!({"labels": [label]});
                exec::write_json(gh, "POST", &labels_path, &body).await
            } else {
                exec::write(gh, "DELETE", &format!("{labels_path}/{label}"), &[]).await
            };
            write.map_err(|error| Error::ReadyTierWrite {
                number,
                rate_limited: matches!(error, Error::RateLimited(_)),
            })?;
        }
        Err(Error::ReadyTierWrite {
            number,
            rate_limited: false,
        })
    }
    .await;
    result.map_err(|e| match e {
        Error::RateLimited(_) => Error::RateLimited("applying Ready review tiers".into()),
        Error::Held { .. } | Error::LeaseLost(_) | Error::Bus(_) | Error::ReadyTierWrite { .. } => {
            e
        }
        _ => invalid(format!(
            "{repo}#{number}: could not verify or apply the Ready review tier"
        )),
    })
}

async fn check_ready_hold(bus: &Bus) -> Result<()> {
    if let Some(until) = crate::intent::hold_now(bus).await? {
        return Err(Error::Held {
            until,
            before: "applying Ready review tiers".into(),
        });
    }
    Ok(())
}

/// Compare against the gate's main SHA and read the labels at that PR head.
/// The highest label is the stricter choice.
pub(crate) async fn for_landing<G: exec::Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    pr: &crate::gate::Pr,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    closes: Option<u64>,
) -> Result<LandingTier> {
    let trees = match bus {
        Some(bus) => bus.trees().await?,
        None => Vec::new(),
    };
    let task = closes.or_else(|| state::registered_pr_task(&trees, repo, &pr.branch, pr.number));
    let Some((assessment, current, raw)) =
        assess(gh, s, repo, pr.number, &pr.head, Some(main), task)
            .await
            .map_err(landing_read_error)?
    else {
        return Ok(LandingTier::Moved);
    };
    let latest = crate::gate::Pr::from_rest(&raw).map_err(landing_read_error)?;
    if latest.number != pr.number
        || latest.branch != pr.branch
        || latest.head_repo != pr.head_repo
        || latest.base != "main"
        || latest.state != "open"
        || latest.draft
    {
        return Ok(LandingTier::Moved);
    }
    let minimum = assessment.tier;
    let label = highest_tier(&current.labels);
    if label == Some(1)
        && minimum == 1
        && latest.branch.starts_with("release-bump/")
        && let Some(bus) = bus
    {
        let full = s.full(repo);
        if latest.head_is_on(&full)
            && current.base.repo.full_name.eq_ignore_ascii_case(&full)
            && crate::bump::recorded_landing(bus, repo, &latest, main).await?
        {
            return Ok(LandingTier::RecordedBump);
        }
    }
    Ok(match label {
        Some(label) if label >= minimum => LandingTier::Labeled(label),
        Some(label) => LandingTier::TooLow { label, minimum },
        None => LandingTier::Missing(minimum),
    })
}

pub(crate) fn landing_read_error(error: Error) -> Error {
    // GitHub diagnostics can include arbitrary response text or paths. The gate only
    // needs to distinguish a rate limit or the landing guard from a failed tier read.
    match error {
        Error::RateLimited(_) => Error::RateLimited("reading the landing tier".into()),
        Error::Held { .. } | Error::LeaseLost(_) | Error::Bus(_) | Error::TierComparisonLimit => {
            error
        }
        _ => invalid("could not verify the landing tier at the current head and main"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{ReadOnly, fake::FakeGh};
    use crate::testutil::settings;
    use serde_json::json;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const PR_PATH: &str = "pulls/7";

    fn file(path: &str, changes: u64) -> ChangedFile {
        ChangedFile {
            filename: path.into(),
            previous_filename: None,
            status: "modified".into(),
            additions: changes,
            deletions: 0,
        }
    }

    #[test]
    fn tier_paths_and_precedence() {
        let s = settings();
        let mut rules = s.gate_rules("hgl-ai");
        let classify = |rules: &GateRules, files: &[ChangedFile]| {
            let (tier, paths) = super::classify("hgl-ai", rules, files, false, true);
            (tier, paths.into_iter().collect::<Vec<_>>().join(" "))
        };
        assert_eq!(
            classify(
                &rules,
                &[
                    file("docs/design.md", 100),
                    file("crates/gh/src/live_tests.rs", 100)
                ]
            )
            .0,
            1
        );
        for path in [
            ".github/workflows/ci.yml",
            ".github/workflows/test.yml",
            "docs/protocol.md",
            "docs/roles.md",
            "docs/AGENTS.md",
            "recipes/n.toml",
            "skill/SKILL.md",
            "AGENTS.md",
        ] {
            for bug in [false, true] {
                assert_eq!(
                    super::classify("hgl-ai", &rules, &[file(path, 1)], false, bug),
                    (2, BTreeSet::from([path]))
                );
            }
        }
        let mut rename = file("docs/old-gate.md", 0);
        rename.previous_filename = Some("crates/gh/src/gate.rs".into());
        assert_eq!(
            classify(&rules, &[rename, file("docs/roles.md", 1)]),
            (3, "crates/gh/src/gate.rs".into())
        );
        let path = "crates/gh/tests/new.rs";
        assert_eq!(classify(&rules, &[file(path, 1)]), (3, path.into()));
        rules.tier3_new_exceptions.push(path.into());
        assert_eq!(classify(&rules, &[file(path, 99)]), (1, path.into()));
        rules.tier3_paths.push("crates/gh/tests/".into());
        assert_eq!(classify(&rules, &[file(path, 1)]), (3, path.into()));
    }

    #[test]
    fn small_fix_bounds() {
        let rules = settings().gate_rules("other");
        let mut fix = vec![
            file("src/lib.rs", 39),
            file("src/parser.rs", 0),
            file("tests/parser.rs", 200),
        ];
        fix[1].deletions = 1;
        let tier = |files: &[ChangedFile], bug| classify("other", &rules, files, false, bug).0;
        assert_eq!(tier(&fix, true), 1);
        assert_eq!(tier(&fix, false), 2);
        fix[1].deletions = 2;
        assert_eq!(tier(&fix, true), 2);
        fix[1].deletions = 1;
        fix.push(file("tests/resource.txt", 0));
        assert_eq!(tier(&fix, true), 2);
        assert_eq!(tier(&[file("crates/new/Cargo.toml", 1)], true), 2);
        assert_eq!(tier(&[file("Cargo.lock", 1)], true), 2);
        assert_eq!(tier(&[file("src/contests/example.rs", 60)], true), 2);
    }

    #[test]
    fn cargo_files_have_tier_two_floor() {
        let rules = settings().gate_rules("hgl-ai");
        for path in ["tests/Cargo.toml", "docs/examples/Cargo.lock"] {
            for bug in [false, true] {
                assert_eq!(
                    classify("hgl-ai", &rules, &[file(path, 1)], false, bug),
                    (2, BTreeSet::from([path]))
                );
            }
        }
    }

    #[test]
    fn github_gate_config_is_tier_three() {
        let path = "crates/config/src/github.rs";
        let rules = settings().gate_rules("hgl-ai");
        assert_eq!(
            classify("hgl-ai", &rules, &[file(path, 1)], false, true),
            (3, BTreeSet::from([path]))
        );
    }

    #[test]
    fn github_codeowners_edit_is_tier_three() {
        let path = ".github/CODEOWNERS";
        let rules = settings().gate_rules("hgl-ai");
        for bug in [false, true] {
            assert_eq!(
                classify("hgl-ai", &rules, &[file(path, 1)], false, bug),
                (3, BTreeSet::from([path]))
            );
        }
    }

    fn pr(head: &str, count: usize, labels: &[Value]) -> Value {
        let full = settings().full("hgl-ai");
        json!({
            "head": {"sha": head, "ref": "codex/q41-fix", "repo": {"full_name": full}},
            "base": {"sha": BASE, "ref": "main", "repo": {"full_name": full}},
            "changed_files": count,
            "labels": labels,
        })
    }

    fn fake(links: &[(&str, u64)]) -> FakeGh {
        let nodes: Vec<_> = links
            .iter()
            .map(|(repo, number)| json!({"number": number, "repository": {"nameWithOwner": repo}}))
            .collect();
        FakeGh::default()
            .on("/events?per_page=100", "[]")
            .on(
                &format!("compare/{BASE}...{HEAD}?per_page=1"),
                r#"{"files":[{"filename":"src/lib.rs","status":"modified","additions":2,"deletions":1}]}"#,
            )
            .on(
                "closingIssuesReferences",
                &json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{
                    "nodes": nodes
                }}}}}).to_string(),
            )
    }

    fn issue(repo: &str, number: u64, label: Option<&str>) -> String {
        let labels: Vec<_> = label
            .into_iter()
            .map(|name| json!({"name": name}))
            .collect();
        json!({
            "number": number,
            "labels": labels,
            "repository_url": format!("https://api.github.com/repos/{repo}"),
        })
        .to_string()
    }

    #[tokio::test]
    async fn auto_landing_checks_labels_and_refuses_unreadable_or_moved_heads() {
        let mut s = settings();
        s.gates
            .entry("hgl-ai".into())
            .or_default()
            .auto_land_block_labels = vec!["hold".into(), "needs-native-check".into()];
        let repo = s.full("hgl-ai");
        let pull = pr(HEAD, 1, &[]).to_string();
        for (label, expected) in [
            ("hold", "hold"),
            ("needs-native-check", "needs-native-check"),
            ("risk-high", "risk-high"),
        ] {
            let gh = ReadOnly(
                fake(&[])
                    .on(PR_PATH, &pull)
                    .on(
                        "issues/7/labels?per_page=100",
                        &json!([{"name":label}]).to_string(),
                    )
                    .on("issues/41/labels?per_page=100", "[]")
                    .on("issues/41", &issue(&repo, 41, None)),
            );
            assert_eq!(
                auto_land_block(&gh, &s, "hgl-ai", 7, HEAD, None, None)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
        }
        let gh = ReadOnly(
            fake(&[(&repo, 53)])
                .on(PR_PATH, &pull)
                .on("issues/7/labels?per_page=100", "[]")
                .on("issues/41/labels?per_page=100", "[]")
                .on("issues/53/labels?per_page=100", r#"[{"name":"risk-high"}]"#)
                .on("issues/41", &issue(&repo, 41, None))
                .on("issues/53", &issue(&repo, 53, Some("risk-high"))),
        );
        assert_eq!(
            auto_land_block(&gh, &s, "hgl-ai", 7, HEAD, None, None)
                .await
                .unwrap()
                .as_deref(),
            Some("risk-high")
        );
        let unreadable = ReadOnly(
            fake(&[])
                .on(PR_PATH, &pull)
                .on("issues/7/labels?per_page=100", "{}"),
        );
        assert!(
            auto_land_block(&unreadable, &s, "hgl-ai", 7, HEAD, None, None)
                .await
                .is_err()
        );
        let moved = ReadOnly(fake(&[]).on(PR_PATH, &pr(BASE, 1, &[]).to_string()));
        assert!(
            auto_land_block(&moved, &s, "hgl-ai", 7, HEAD, None, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn only_issue_bug_lowers_and_risk_high_raises() {
        let s = settings();
        let repo = s.full("hgl-ai");
        let uppercase = repo.to_ascii_uppercase();
        let plain = pr(HEAD, 1, &[json!({"name":"tier-1"}), json!({"name":"bug"})]);
        let risk = pr(HEAD, 1, &[json!({"name":"risk-high"})]);
        let bug = Some("bug");
        let mut local = plain.clone();
        local["head"]["repo"]["full_name"] = json!(uppercase);
        for (pr, task, linked, expected) in [
            (&local, bug, bug, 1),
            (&plain, bug, None, 2),
            (&plain, None, bug, 2),
            (&plain, bug, Some("risk-high"), 3),
            (&risk, None, None, 3),
        ] {
            let gh = ReadOnly(
                fake(&[(&uppercase, 53), (&repo, 54)])
                    .on(PR_PATH, &pr.to_string())
                    .on("issues/41", &issue(&repo, 41, task))
                    .on("issues/53", &issue(&repo, 53, linked))
                    .on("issues/54", &issue(&repo, 54, bug)),
            );
            let a = evaluate(&gh, &s, "hgl-ai", 7, HEAD).await.unwrap();
            assert_eq!(a.head, HEAD);
            assert_eq!(a.tier, expected);
            assert_eq!(a.risk_high, expected == 3);
            assert_eq!(a.paths.is_empty(), expected == 3);
        }
        let mut without_task = plain.clone();
        without_task["head"]["ref"] = json!("topic");
        for (linked_repo, returned_repo, label, expected) in [
            (repo.as_str(), uppercase.as_str(), "bug", 1),
            ("another/hgl-ai", "another/hgl-ai", "bug", 2),
            ("another/hgl-ai", "another/hgl-ai", "risk-high", 3),
            (repo.as_str(), "another/hgl-ai", "bug", 2),
        ] {
            let gh = ReadOnly(
                fake(&[(linked_repo, 53)])
                    .on(PR_PATH, &without_task.to_string())
                    .on("issues/53", &issue(returned_repo, 53, Some(label))),
            );
            assert_eq!(
                evaluate(&gh, &s, "hgl-ai", 7, HEAD).await.unwrap().tier,
                expected
            );
        }
        let mut fork = plain;
        fork["head"]["repo"]["full_name"] = json!("another/hgl-ai");
        let gh = ReadOnly(
            fake(&[(&repo, 53)])
                .on(PR_PATH, &fork.to_string())
                .on("issues/41", &issue(&repo, 41, bug))
                .on("issues/53", &issue(&repo, 53, bug)),
        );
        assert_eq!(evaluate(&gh, &s, "hgl-ai", 7, HEAD).await.unwrap().tier, 2);
        assert!(gh.0.calls().iter().all(|call| !call.contains("issues/41")));
    }

    #[tokio::test]
    async fn only_the_owner_can_clear_risk_high_on_a_pr_or_issue() {
        let s = settings();
        let repo = s.full("hgl-ai");
        let task = issue(&repo, 41, Some("bug"));
        let pr = pr(HEAD, 1, &[json!({"name":"tier-1"})]);
        for endpoint in ["issues/7/events?", "issues/41/events?"] {
            for (actor, expected) in [
                (Some("someone-else"), 3),
                (None, 3),
                (Some(s.owner.as_str()), 1),
            ] {
                let event = |id, kind, login: Option<&str>| {
                    json!({
                        "id": id,
                        "event": kind,
                        "created_at": "2026-11-28T17:18:39Z",
                        "actor": login.map(|login| json!({"login": login})),
                        "label": {"name": "risk-high"}
                    })
                };
                // Pages are intentionally out of order with tied timestamps. A prior owner
                // removal cannot clear a more recent application and foreign removal.
                let pages = format!(
                    "{}{}",
                    json!([
                        event(4, "unlabeled", actor),
                        event(2, "unlabeled", Some(&s.owner))
                    ]),
                    json!([
                        event(3, "labeled", Some("someone-else")),
                        event(1, "labeled", Some("someone-else"))
                    ])
                );
                let gh = FakeGh::default().on(endpoint, &pages);
                gh.rules
                    .lock()
                    .unwrap()
                    .extend(fake(&[]).rules.into_inner().unwrap());
                let gh = gh.on(PR_PATH, &pr.to_string()).on("issues/41", &task);
                let result = evaluate(&gh, &s, "hgl-ai", 7, HEAD).await.unwrap();
                assert_eq!(result.tier, expected, "{endpoint} {actor:?}");
                assert_eq!(result.risk_high, expected == 3);
            }
        }
    }

    #[tokio::test]
    async fn rejects_stale_head_and_partial_diff() {
        let s = settings();
        let stale = fake(&[]).on(PR_PATH, &pr(BASE, 1, &[]).to_string());
        assert!(
            evaluate(&stale, &s, "hgl-ai", 7, HEAD)
                .await
                .unwrap_err()
                .to_string()
                .contains("moved")
        );
        assert_eq!(stale.calls().len(), 1);
        let partial = fake(&[]).on(PR_PATH, &pr(HEAD, 2, &[]).to_string());
        assert!(
            evaluate(&partial, &s, "hgl-ai", 7, HEAD)
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        let race = fake(&[])
            .once(PR_PATH, &pr(HEAD, 1, &[]).to_string())
            .on(PR_PATH, &pr(BASE, 1, &[]).to_string())
            .on("issues/41", &issue(&s.full("hgl-ai"), 41, None));
        assert!(
            evaluate(&race, &s, "hgl-ai", 7, HEAD)
                .await
                .unwrap_err()
                .to_string()
                .contains("moved")
        );
    }

    #[tokio::test]
    async fn release_tier_one_requires_an_allowed_non_owner_author() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let s = settings();
        let contents = |text: &str| {
            json!({"type": "file", "encoding": "base64", "content": STANDARD.encode(text)})
                .to_string()
        };
        let tree = |sha: &str| {
            json!({"truncated":false, "tree":[{"path":"VERSION","type":"blob","mode":"100644","sha":sha}]}).to_string()
        };
        let config = "[[release]]\n[release.version]\nscheme='semver'\ntag='v{version}'\nsources=[{kind='file',path='VERSION'}]\n[release.trigger]\nkind='tag'\ntimeout='1m'";
        for (author, tier) in [("Octo", 1), ("hhenson", 2), ("unlisted", 2)] {
            let mut pull = pr(HEAD, 1, &[]);
            pull["user"] = json!({"login":author});
            pull["head"]["ref"] = json!(format!("release-bump/hgl-ai/1.2.4/{BASE}"));
            let gh = fake(&[])
                .on(PR_PATH, &pull.to_string())
                .on("contents/release.toml", &contents(config))
                .on(&format!("git/trees/{BASE}"), &tree(BASE))
                .on(&format!("git/trees/{HEAD}"), &tree(HEAD))
                .on(&format!("contents/VERSION?ref={BASE}"), &contents("1.2.3"))
                .on(&format!("contents/VERSION?ref={HEAD}"), &contents("1.2.4"));
            assert_eq!(
                evaluate(&gh, &s, "hgl-ai", 7, HEAD).await.unwrap().tier,
                tier,
                "{author}"
            );
        }
    }

    #[tokio::test]
    async fn landing_tier_refuses_a_lagging_pr_comparison_at_the_file_limit() {
        let s = settings();
        let main = "b".repeat(40);
        let files: Vec<_> = (0..crate::gate::COMPARE_FILE_LIMIT)
            .map(|i| json!({"filename": format!("docs/{i}.md"), "status": "modified", "additions": 1, "deletions": 0}))
            .collect();
        let gh = fake(&[]).on(PR_PATH, &pr(HEAD, 1, &[]).to_string()).on(
            &format!("compare/{main}...{HEAD}?per_page=1"),
            &json!({"files": files}).to_string(),
        );
        let error = assess(&gh, &s, "hgl-ai", 7, HEAD, Some(&main), None)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("300-file limit"));
        assert!(matches!(
            landing_read_error(error),
            Error::TierComparisonLimit
        ));
    }

    #[tokio::test]
    async fn landing_task_overrides_the_issue_encoded_in_the_branch() {
        let s = settings();
        let repo = s.full("hgl-ai");
        let gh = fake(&[])
            .on(
                PR_PATH,
                &pr(HEAD, 1, &[json!({"name":"tier-1"})]).to_string(),
            )
            .on("issues/41", &issue(&repo, 41, Some("bug")))
            .on("issues/53", &issue(&repo, 53, Some("risk-high")));
        let (assessment, _, _) = assess(&gh, &s, "hgl-ai", 7, HEAD, Some(BASE), Some(53))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assessment.tier, 3);
        assert!(gh.calls().iter().all(|call| !call.contains("issues/41")));
    }

    #[tokio::test]
    async fn landing_uses_explicit_and_linked_issues_without_pr_fallback() {
        let s = settings();
        let repo = s.full("hgl-ai");
        let mut raw = pr(HEAD, 1, &[json!({"name":"tier-1"})]);
        for (key, value) in [
            ("number", json!(7)),
            ("state", json!("open")),
            ("merged", json!(false)),
            ("merge_commit_sha", Value::Null),
            ("draft", json!(false)),
            ("mergeable", json!(true)),
            ("mergeable_state", json!("clean")),
        ] {
            raw[key] = value;
        }
        let pr = crate::gate::Pr::from_rest(&raw).unwrap();
        let gh = fake(&[(&repo, 54)])
            .on(PR_PATH, &raw.to_string())
            .on("issues/41", &issue(&repo, 41, Some("bug")))
            .on("issues/53", &issue(&repo, 53, Some("risk-high")))
            .on("issues/54", &issue(&repo, 54, Some("bug")))
            .on("issues/7", &json!({"number":7,"labels":[], "repository_url":format!("https://api.github.com/repos/{repo}"), "pull_request": {}}).to_string());
        assert_eq!(
            for_landing(&gh, &s, "hgl-ai", &pr, BASE, None, Some(53))
                .await
                .unwrap(),
            LandingTier::TooLow {
                label: 1,
                minimum: 3
            }
        );
        assert_eq!(
            for_landing(&gh, &s, "hgl-ai", &pr, BASE, None, None)
                .await
                .unwrap(),
            LandingTier::Labeled(1)
        );
        assert!(gh.calls().iter().all(|call| !call.contains("issues/41")));
        assert!(gh.calls().iter().all(|call| !call.ends_with("/issues/7")));

        let gh = fake(&[(&repo, 54)])
            .on(PR_PATH, &raw.to_string())
            .on("issues/54", &issue(&repo, 54, None));
        assert_eq!(
            for_landing(&gh, &s, "hgl-ai", &pr, BASE, None, None)
                .await
                .unwrap(),
            LandingTier::TooLow {
                label: 1,
                minimum: 2
            }
        );

        let gh = fake(&[]).on(PR_PATH, &raw.to_string());
        assert_eq!(
            for_landing(&gh, &s, "hgl-ai", &pr, BASE, None, None)
                .await
                .unwrap(),
            LandingTier::TooLow {
                label: 1,
                minimum: 2
            }
        );
    }
}
