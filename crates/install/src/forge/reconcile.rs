//! Post-restore reconciliation pass and issue/PR numbering floor (FORGE-15, §12.8).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use hgl_ai_bus::Bus;
use hgl_ai_config::{ForgeDatabase, ForgeInstall, ForgeServer};
use hgl_ai_proto::{TreeRecord, check_head, land_lock_key, repo_key};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::forge::api::{Http, Req};
use crate::forge::scopes::database_file;
use crate::forge::staging::{
    self, clear_reconcile_fence, delete_staged_ref, list_staged_refs, mark_pr_landed,
    parse_pr_from_change, query_git, recovered_branch, run_git, set_reconcile_fence,
};
use crate::sys::{Cmd, System};
use crate::{Result, other};

/// Error returned when a provider ensures issue/PR numbers cannot be reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NumberingError {
    /// The provider cannot ensure no number at or below the floor will be issued (FORGE-15).
    CannotSatisfy(String),
    /// Any other configuration, lookup, or transport failure.
    Other(String),
}

impl std::fmt::Display for NumberingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NumberingError::CannotSatisfy(why) => write!(f, "cannot satisfy numbering: {why}"),
            NumberingError::Other(why) => f.write_str(why),
        }
    }
}

/// Ensures no issue or pull-request number is issued at or below `min_exclusive` (FORGE-15).
pub trait NumberingProvider {
    fn ensure_min_number(
        &self,
        owner: &str,
        repo: &str,
        min_exclusive: u64,
    ) -> std::result::Result<(), NumberingError>;
}

/// Provider that always returns `CannotSatisfy` (for providers without counter control or tests).
pub struct CannotSatisfyNumbering {
    pub reason: String,
}

impl CannotSatisfyNumbering {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl NumberingProvider for CannotSatisfyNumbering {
    fn ensure_min_number(
        &self,
        _owner: &str,
        _repo: &str,
        _min_exclusive: u64,
    ) -> std::result::Result<(), NumberingError> {
        Err(NumberingError::CannotSatisfy(self.reason.clone()))
    }
}

/// Raises Forgejo's `issue_index.max_index` in its SQLite database via `sqlite3`.
pub struct ForgejoSqliteNumbering<'a> {
    pub sys: &'a dyn System,
    pub server: &'a ForgeServer,
}

fn sql_safe_name(s: &str) -> std::result::Result<String, NumberingError> {
    if s.is_empty()
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(NumberingError::Other(format!(
            "invalid repository or owner name {s:?}"
        )));
    }
    Ok(s.replace('\'', "''"))
}

impl NumberingProvider for ForgejoSqliteNumbering<'_> {
    fn ensure_min_number(
        &self,
        owner: &str,
        repo: &str,
        min_exclusive: u64,
    ) -> std::result::Result<(), NumberingError> {
        if self.server.database != ForgeDatabase::Sqlite3 {
            return Err(NumberingError::CannotSatisfy(
                "forge uses a non-SQLite database; cannot raise issue counter".into(),
            ));
        }
        let db_path =
            database_file(self.sys, self.server).map_err(NumberingError::CannotSatisfy)?;
        let owner_q = sql_safe_name(owner)?;
        let repo_q = sql_safe_name(repo)?;
        let db_str = db_path.display().to_string();

        let repo_sql = format!(
            "SELECT id FROM repository WHERE lower(owner_name) = lower('{owner_q}') AND lower_name = lower('{repo_q}') LIMIT 1;"
        );
        let out = self
            .sys
            .query(&Cmd::new("sqlite3").args([
                "-readonly",
                "-cmd",
                ".timeout 30000",
                &db_str,
                &repo_sql,
            ]))
            .map_err(|e| {
                NumberingError::CannotSatisfy(format!("cannot run sqlite3: {}", e.kind()))
            })?;
        if !out.ok() {
            return Err(NumberingError::CannotSatisfy(format!(
                "sqlite3 could not read {}: {}",
                db_path.display(),
                out.detail()
            )));
        }
        let repo_id: i64 = out.stdout.trim().parse().map_err(|_| {
            NumberingError::Other(format!("repository {owner}/{repo} not found in database"))
        })?;

        if min_exclusive == 0 {
            return Ok(());
        }
        let min_i64 = i64::try_from(min_exclusive).map_err(|_| {
            NumberingError::CannotSatisfy("recorded number exceeds SQLite integer range".into())
        })?;
        let update_sql = format!(
            "PRAGMA busy_timeout = 30000; \
                 BEGIN IMMEDIATE; \
                 INSERT INTO issue_index (group_id, max_index) VALUES ({repo_id}, {min_i64}) \
                 ON CONFLICT(group_id) DO UPDATE SET max_index = MAX(COALESCE(max_index, 0), excluded.max_index); \
                 COMMIT; \
                 SELECT max_index FROM issue_index WHERE group_id = {repo_id};"
        );
        let upd = self
            .sys
            .run(&Cmd::new("sqlite3").args([&db_str, &update_sql]))
            .map_err(|e| {
                NumberingError::CannotSatisfy(format!("cannot run sqlite3: {}", e.kind()))
            })?;
        if !upd.ok() {
            return Err(NumberingError::CannotSatisfy(format!(
                "sqlite3 could not update issue_index: {}",
                upd.detail()
            )));
        }
        let got: i64 = upd
            .stdout
            .lines()
            .last()
            .map(str::trim)
            .and_then(|l| l.parse().ok())
            .ok_or_else(|| {
                NumberingError::CannotSatisfy("unreadable issue_index after update".into())
            })?;
        if got < min_i64 {
            return Err(NumberingError::CannotSatisfy(format!(
                "issue_index stayed at {got}, below required {min_i64}"
            )));
        }
        Ok(())
    }
}

/// Choose the default numbering provider for `f`.
pub fn default_numbering<'a>(
    sys: &'a dyn System,
    f: &'a ForgeInstall,
) -> Box<dyn NumberingProvider + 'a> {
    match &f.server {
        Some(s) if s.database == ForgeDatabase::Sqlite3 => {
            Box::new(ForgejoSqliteNumbering { sys, server: s })
        }
        Some(_) => Box::new(CannotSatisfyNumbering::new(
            "non-SQLite forge database cannot raise issue counter",
        )),
        None => Box::new(CannotSatisfyNumbering::new(
            "no [forge_install.server] on this host",
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredPr {
    pub change: String,
    pub pr: u64,
    pub branch: String,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingDbItem {
    pub number: u64,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub repo: String,
    pub main_sha: String,
    pub public_sha: Option<String>,
    pub closed_landed_prs: Vec<u64>,
    pub deleted_staged_refs: Vec<String>,
    pub kept_staged_refs: Vec<String>,
    pub recovered_prs: Vec<RecoveredPr>,
    pub missing_from_db: Vec<MissingDbItem>,
    pub max_recorded_number: u64,
    pub controller_lines: Vec<String>,
}

#[derive(Debug)]
pub enum ReconcileError {
    /// Pass stopped before opening anything or clearing the reconcile fence (FORGE-15).
    Stopped {
        reason: String,
        controller_lines: Vec<String>,
    },
    /// Infrastructure or transport failure.
    Other(Box<crate::Error>),
}

impl std::fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReconcileError::Stopped { reason, .. } => write!(f, "reconcile stopped: {reason}"),
            ReconcileError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReconcileError {}

impl From<crate::Error> for ReconcileError {
    fn from(e: crate::Error) -> Self {
        ReconcileError::Other(Box::new(e))
    }
}

impl From<hgl_ai_bus::BusError> for ReconcileError {
    fn from(e: hgl_ai_bus::BusError) -> Self {
        ReconcileError::Other(Box::new(e.into()))
    }
}

/// Inputs needed to reconcile one repository after a restore.
pub struct ReconcileRepoConfig<'a> {
    pub repo: &'a str,
    pub owner: &'a str,
    pub main_branch: &'a str,
    pub forge_git_url: &'a str,
    pub lander_user: &'a str,
    pub lander_token: &'a str,
    pub admin_token: &'a str,
    pub mirror_url: &'a str,
    /// Optional public remote (GitHub `main`) for reconciling `public` and the release record.
    pub public_remote_url: Option<&'a str>,
    pub work_root: &'a Path,
}

#[derive(Debug, Default)]
pub struct RecordedState {
    /// Issue / PR numbers named by hub records (`prs`, `backlog`, `tasks`, `landed.log`,
    /// `landing.<repo>.*`, `HGL_TREES`, `HGL_BUILD/intake.<repo>.*`).
    pub hub_numbers: BTreeMap<u64, BTreeSet<String>>,
    /// Landed commits recorded on the hub (`(pr, merge_sha, source)`).
    pub landed_commits: Vec<(Option<u64>, String, String)>,
}

impl RecordedState {
    fn add_num(&mut self, n: u64, src: &str) {
        if n > 0 {
            self.hub_numbers
                .entry(n)
                .or_default()
                .insert(src.to_string());
        }
    }
}

pub(crate) fn parse_prs_into(repo: &str, text: &str, rec: &mut RecordedState) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# pr\t") {
            let cols: Vec<&str> = rest.split('\t').collect();
            if cols.len() >= 2
                && cols[0] == repo
                && let Ok(n) = cols[1].parse::<u64>()
            {
                rec.add_num(n, "HGL_STATE/prs");
            }
        } else if let Some(rest) = line.strip_prefix("# taskpr\t") {
            let cols: Vec<&str> = rest.split('\t').collect();
            if cols.len() >= 3 && cols[0] == repo {
                if let Ok(issue) = cols[1].parse::<u64>() {
                    rec.add_num(issue, "HGL_STATE/prs");
                }
                if let Ok(pr) = cols[2].parse::<u64>() {
                    rec.add_num(pr, "HGL_STATE/prs");
                }
            }
        } else if !line.starts_with('#') {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 2
                && cols[0] == repo
                && let Ok(n) = cols[1].parse::<u64>()
            {
                rec.add_num(n, "HGL_STATE/prs");
            }
        }
    }
}

pub(crate) fn parse_backlog_into(repo: &str, text: &str, rec: &mut RecordedState) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("# screen ")
            .or_else(|| line.strip_prefix("# unassigned "))
        {
            let mut p = rest.split_whitespace();
            if p.next() == Some(repo)
                && let Some(Ok(n)) = p.next().map(str::parse::<u64>)
            {
                rec.add_num(n, "HGL_STATE/backlog");
            }
        } else if !line.starts_with('#') {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 2
                && cols[0] == repo
                && let Ok(n) = cols[1].parse::<u64>()
            {
                rec.add_num(n, "HGL_STATE/backlog");
            }
        }
    }
}

pub(crate) fn parse_tasks_into(repo: &str, text: &str, rec: &mut RecordedState) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# tree\t") {
            let cols: Vec<&str> = rest.split('\t').collect();
            if cols.len() >= 4
                && cols[2] == repo
                && let Ok(n) = cols[3].parse::<u64>()
            {
                rec.add_num(n, "HGL_STATE/tasks");
            }
        } else if !line.starts_with('#') {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 2
                && cols[0] == repo
                && let Ok(n) = cols[1].parse::<u64>()
            {
                rec.add_num(n, "HGL_STATE/tasks");
            }
        }
    }
}

pub(crate) fn parse_landed_log_into(repo: &str, text: &str, rec: &mut RecordedState) {
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4
            && parts[1] == repo
            && let Some(pr_s) = parts[2].strip_prefix('#')
            && let Ok(pr) = pr_s.parse::<u64>()
        {
            rec.add_num(pr, "HGL_STATE/landed.log");
            if check_head(parts[3]).is_ok() {
                rec.landed_commits.push((
                    Some(pr),
                    parts[3].to_string(),
                    "HGL_STATE/landed.log".to_string(),
                ));
            }
        }
    }
}

/// Parse hub state buckets (`HGL_STATE`, `HGL_TREES`, `HGL_BUILD/intake.*`) for `repo`.
pub async fn collect_recorded_state(
    bus: &Bus,
    repo: &str,
) -> std::result::Result<RecordedState, crate::Error> {
    let mut rec = RecordedState::default();

    if let Some(prs) = bus.state_get("prs").await? {
        parse_prs_into(repo, &prs.value, &mut rec);
    }

    if let Some(backlog) = bus.state_get("backlog").await? {
        parse_backlog_into(repo, &backlog.value, &mut rec);
    }

    if let Some(tasks) = bus.state_get("tasks").await? {
        parse_tasks_into(repo, &tasks.value, &mut rec);
    }

    if let Some(landed) = bus.state_get("landed.log").await? {
        parse_landed_log_into(repo, &landed.value, &mut rec);
    }

    let mut landing_prefixes = vec![format!("landing.{repo}.")];
    let rk = repo_key(repo);
    let rk_prefix = format!("landing.{rk}.");
    if !landing_prefixes.contains(&rk_prefix) {
        landing_prefixes.push(rk_prefix);
    }
    let mut seen_keys = BTreeSet::new();
    for prefix in landing_prefixes {
        for key in bus.state_keys(&prefix).await? {
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            let Some(suffix) = key.strip_prefix(&prefix) else {
                continue;
            };
            let Ok(pr) = suffix.parse::<u64>() else {
                continue;
            };
            let src = format!("HGL_STATE/{key}");
            rec.add_num(pr, &src);
            if let Some(entry) = bus.state_get(&key).await?
                && let Ok(v) = serde_json::from_str::<Value>(&entry.value)
            {
                if let Some(task) = v.get("task").and_then(Value::as_u64) {
                    rec.add_num(task, &src);
                }
                if let Some(merge) = v.get("merge").and_then(Value::as_str)
                    && check_head(merge).is_ok()
                {
                    rec.landed_commits.push((Some(pr), merge.to_string(), src));
                }
            }
        }
    }

    let trees: Vec<TreeRecord> = bus.trees_strict().await?;
    for t in trees {
        if t.task.repo == repo {
            rec.add_num(t.task.issue, "HGL_TREES");
        }
    }

    let intake_prefix = format!("intake.{rk}.");
    for key in bus.build_keys(&intake_prefix).await? {
        if let Some(entry) = bus.build_get(&key).await?
            && let Ok(v) = serde_json::from_slice::<Value>(&entry.value)
            && let Some(n) = v.get("forge_number").and_then(Value::as_u64)
        {
            rec.add_num(n, &format!("HGL_BUILD/{key}"));
        }
    }

    Ok(rec)
}

#[derive(Debug, Clone)]
struct ForgePull {
    number: u64,
    head_sha: String,
    head_ref: String,
}

async fn paginate_pulls(
    http: &dyn Http,
    owner: &str,
    repo: &str,
    state: &str,
    token: &str,
) -> Result<Vec<ForgePull>> {
    let mut out = Vec::new();
    for page in 1u32..=200 {
        let path = format!("/repos/{owner}/{repo}/pulls?state={state}&limit=50&page={page}");
        let r = http
            .send(Req::get(&path, token))
            .await
            .map_err(|e| other(format!("GET {path}: {e}")))?;
        if !r.ok() {
            return Err(other(format!(
                "GET {path}: the forge answered {}",
                r.status
            )));
        }
        let arr = r
            .json()
            .and_then(|v| v.as_array().cloned())
            .ok_or_else(|| other(format!("GET {path}: expected a JSON array")))?;
        if arr.is_empty() {
            return Ok(out);
        }
        let count = arr.len();
        for item in arr {
            let number = item["number"]
                .as_u64()
                .ok_or_else(|| other(format!("GET {path}: pull missing number")))?;
            let head_sha = item["head"]["sha"].as_str().unwrap_or_default().to_string();
            let head_ref = item["head"]["ref"].as_str().unwrap_or_default().to_string();
            out.push(ForgePull {
                number,
                head_sha,
                head_ref,
            });
        }
        if count < 50 {
            return Ok(out);
        }
    }
    Err(other(format!(
        "listing {state} pull requests for {owner}/{repo} exceeded 200 pages"
    )))
}

async fn paginate_issue_numbers(
    http: &dyn Http,
    owner: &str,
    repo: &str,
    token: &str,
) -> Result<BTreeSet<u64>> {
    let mut out = BTreeSet::new();
    for page in 1u32..=200 {
        let path = format!("/repos/{owner}/{repo}/issues?state=all&limit=50&page={page}");
        let r = http
            .send(Req::get(&path, token))
            .await
            .map_err(|e| other(format!("GET {path}: {e}")))?;
        if !r.ok() {
            return Err(other(format!(
                "GET {path}: the forge answered {}",
                r.status
            )));
        }
        let arr = r
            .json()
            .and_then(|v| v.as_array().cloned())
            .ok_or_else(|| other(format!("GET {path}: expected a JSON array")))?;
        if arr.is_empty() {
            return Ok(out);
        }
        let count = arr.len();
        for item in arr {
            let number = item["number"]
                .as_u64()
                .ok_or_else(|| other(format!("GET {path}: issue missing number")))?;
            out.insert(number);
        }
        if count < 50 {
            return Ok(out);
        }
    }
    Err(other(format!(
        "listing issues for {owner}/{repo} exceeded 200 pages"
    )))
}

fn git_has_commit(sys: &dyn System, git_dir: &Path, sha: &str) -> bool {
    if check_head(sha).is_err() {
        return false;
    }
    query_git(
        sys,
        git_dir,
        None,
        &["cat-file", "-e", &format!("{sha}^{{commit}}")],
    )
    .is_ok()
}

fn git_is_ancestor(sys: &dyn System, git_dir: &Path, ancestor: &str, descendant: &str) -> bool {
    if !git_has_commit(sys, git_dir, ancestor) || !git_has_commit(sys, git_dir, descendant) {
        return false;
    }
    query_git(
        sys,
        git_dir,
        None,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .is_ok()
}

fn git_parents(sys: &dyn System, git_dir: &Path, sha: &str) -> Result<Vec<String>> {
    let out = query_git(
        sys,
        git_dir,
        None,
        &["rev-list", "--parents", "-n", "1", sha],
    )?;
    let mut parts = out.split_whitespace();
    let _self_sha = parts.next();
    Ok(parts.map(str::to_string).collect())
}

fn git_tree(sys: &dyn System, git_dir: &Path, sha: &str) -> Result<String> {
    let out = query_git(
        sys,
        git_dir,
        None,
        &["rev-parse", &format!("{sha}^{{tree}}")],
    )?;
    let tree = out.trim().to_string();
    check_head(&tree).map_err(|e| other(e.to_string()))?;
    Ok(tree)
}

fn git_ref_sha(sys: &dyn System, git_dir: &Path, refname: &str) -> Option<String> {
    let out = query_git(
        sys,
        git_dir,
        None,
        &["rev-parse", "--verify", "--quiet", refname],
    )
    .ok()?;
    let sha = out.trim().to_string();
    check_head(&sha).ok()?;
    Some(sha)
}

fn find_merge_for_head(
    sys: &dyn System,
    git_dir: &Path,
    head_sha: &str,
    main_sha: &str,
) -> Result<String> {
    if head_sha == main_sha {
        return Ok(main_sha.to_string());
    }
    let range = format!("{head_sha}..{main_sha}");
    if let Ok(out) = query_git(
        sys,
        git_dir,
        None,
        &[
            "rev-list",
            "--ancestry-path",
            "--merges",
            "--reverse",
            &range,
        ],
    ) && let Some(first) = out.lines().map(str::trim).find(|l| check_head(l).is_ok())
    {
        return Ok(first.to_string());
    }
    Ok(main_sha.to_string())
}

/// Parse `Fork-Commit: <sha>` trailers from a release commit message.
pub fn parse_fork_commit_trailer(message: &str) -> std::result::Result<Option<String>, String> {
    let mut found: Option<String> = None;
    for line in message.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Fork-Commit:") {
            let sha = rest.trim();
            check_head(sha).map_err(|_| format!("invalid Fork-Commit trailer {sha:?}"))?;
            if let Some(prev) = &found
                && prev != sha
            {
                return Err(format!("conflicting Fork-Commit trailers {prev} and {sha}"));
            }
            found = Some(sha.to_string());
        }
    }
    Ok(found)
}

/// Compatible subset of `HGL_BUILD/release-back.<repo>` (§12.6, §12.8, slice 4a), preserving
/// any extra fields written by slice 4a/4b.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ReleaseBackRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_public: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed: Option<ConfirmedRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_at: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ConfirmedRelease {
    release_commit: String,
    fork_commit: String,
    tree: String,
    history: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

fn validate_release_commit(
    sys: &dyn System,
    git_dir: &Path,
    release_sha: &str,
    fork_commit: &str,
    main_sha: &str,
) -> std::result::Result<(String, &'static str), String> {
    if !git_is_ancestor(sys, git_dir, fork_commit, main_sha) {
        return Err(format!(
            "Fork-Commit {fork_commit} is not in the fork's main {main_sha}"
        ));
    }
    let rel_tree = git_tree(sys, git_dir, release_sha).map_err(|e| e.to_string())?;
    let fork_tree = git_tree(sys, git_dir, fork_commit).map_err(|e| e.to_string())?;
    if rel_tree != fork_tree {
        return Err(format!(
            "release commit {release_sha} tree {rel_tree} differs from Fork-Commit {fork_commit} tree {fork_tree}"
        ));
    }
    let parents = git_parents(sys, git_dir, release_sha).map_err(|e| e.to_string())?;
    let history = match parents.as_slice() {
        [p] if p != fork_commit => "squash",
        [p, m] if m == fork_commit && p != m => "full",
        _ => {
            return Err(format!(
                "release commit {release_sha} has invalid parent layout for Fork-Commit {fork_commit}"
            ));
        }
    };
    Ok((rel_tree, history))
}

async fn reconcile_public_and_release_record(
    sys: &dyn System,
    bus: &Bus,
    git_dir: &Path,
    cfg: &ReconcileRepoConfig<'_>,
    mirror_main: &str,
    mut forge_public: Option<String>,
) -> std::result::Result<Option<String>, ReconcileError> {
    let gh_main = if let Some(pub_url) = cfg.public_remote_url {
        let spec = format!("+refs/heads/{}:refs/remotes/public/main", cfg.main_branch);
        // If public remote has no main yet (or is empty), ls-remote checks before fetch.
        let listed = query_git(
            sys,
            git_dir,
            None,
            &[
                "ls-remote",
                pub_url,
                &format!("refs/heads/{}", cfg.main_branch),
            ],
        )?;
        if listed.lines().any(|l| !l.trim().is_empty()) {
            run_git(sys, git_dir, None, &["fetch", pub_url, &spec])?;
            git_ref_sha(sys, git_dir, "refs/remotes/public/main")
        } else {
            None
        }
    } else {
        None
    };

    let rel_key = format!("release-back.{}", repo_key(cfg.repo));
    let (mut record, rev): (ReleaseBackRecord, u64) = match bus.build_get(&rel_key).await? {
        Some(entry) => {
            let parsed = serde_json::from_slice(&entry.value)
                .map_err(|e| other(format!("unreadable HGL_BUILD/{rel_key}: {e}")))?;
            (parsed, entry.revision)
        }
        None => (ReleaseBackRecord::default(), 0),
    };

    let record_empty =
        record.baseline.is_none() && record.confirmed.is_none() && record.closed_at.is_none();

    let mut target_commit: Option<String> = None;
    if let Some(g) = &gh_main {
        if let Some(p) = &forge_public
            && p != g
            && !git_is_ancestor(sys, git_dir, p, g)
        {
            return Err(ReconcileError::Stopped {
                reason: format!(
                    "forge public {p} is not an ancestor of GitHub main {g} for {}",
                    cfg.repo
                ),
                controller_lines: vec![format!(
                    "reconcile stopped ({}): forge public {p} diverged from GitHub main {g}",
                    cfg.repo
                )],
            });
        }
        target_commit = Some(g.clone());
    } else if record_empty && let Some(p) = &forge_public {
        target_commit = Some(p.clone());
    }

    let Some(g) = target_commit else {
        return Ok(forge_public);
    };

    let msg = query_git(sys, git_dir, None, &["show", "-s", "--format=%B", &g])?;
    let trailer = parse_fork_commit_trailer(&msg).map_err(|why| ReconcileError::Stopped {
        reason: why.clone(),
        controller_lines: vec![format!("reconcile stopped ({}): {why}", cfg.repo)],
    })?;

    let forge_needs_push = forge_public.as_deref() != Some(g.as_str());
    if forge_needs_push && trailer.is_none() {
        return Err(ReconcileError::Stopped {
            reason: format!(
                "GitHub main {g} is ahead of forge public without a Fork-Commit trailer"
            ),
            controller_lines: vec![format!(
                "reconcile stopped ({}): GitHub main {g} has no Fork-Commit trailer",
                cfg.repo
            )],
        });
    }

    let updated_record = if let Some(fork_commit) = trailer {
        let (tree, history) = validate_release_commit(sys, git_dir, &g, &fork_commit, mirror_main)
            .map_err(|why| ReconcileError::Stopped {
                reason: why.clone(),
                controller_lines: vec![format!("reconcile stopped ({}): {why}", cfg.repo)],
            })?;
        if let Some(prev) = &record.confirmed
            && prev.release_commit != g
            && !git_is_ancestor(sys, git_dir, &prev.release_commit, &g)
        {
            return Err(ReconcileError::Stopped {
                reason: format!(
                    "recorded release {} is not an ancestor of GitHub main {g}",
                    prev.release_commit
                ),
                controller_lines: vec![format!(
                    "reconcile stopped ({}): recorded release {} disagrees with GitHub main {g}",
                    cfg.repo, prev.release_commit
                )],
            });
        }
        let need_write = record.confirmed.as_ref().is_none_or(|c| {
            c.release_commit != g || c.fork_commit != fork_commit || c.tree != tree
        });
        if need_write {
            record.confirmed = Some(ConfirmedRelease {
                release_commit: g.clone(),
                fork_commit,
                tree,
                history: history.to_string(),
                extra: BTreeMap::new(),
            });
            true
        } else {
            false
        }
    } else if record_empty {
        // §12.8 row 5: empty record, `public` present without a trailer -> baseline B = P = public.
        record.baseline = Some(g.clone());
        record.initial_public = Some(g.clone());
        true
    } else {
        false
    };

    if forge_needs_push {
        run_git(
            sys,
            git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &["push", cfg.forge_git_url, &format!("{g}:refs/heads/public")],
        )?;
        forge_public = Some(g);
    }

    if updated_record {
        let bytes = serde_json::to_vec(&record)
            .map_err(|e| other(format!("serializing {rel_key}: {e}")))?;
        bus.build_update(&rel_key, &bytes, rev).await?;
    }

    Ok(forge_public)
}

/// Run the FORGE-15 post-restore reconcile pass for one repository.
///
/// Acquires the repository landing lock, ensures the reconcile fence stays active until clean
/// completion, raises/checks issue numbering BEFORE opening anything, reconciles `main`,
/// verifies recorded landings, closes open PRs whose head is in `main`, reconciles `public` and
/// the release record, takes up staged `refs/landing/*` refs (keeping open ones, recovering
/// orphans as `recovered/<change>`), and lists missing hub-recorded items for the controller.
pub async fn reconcile_repo(
    sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    numbering: &dyn NumberingProvider,
    cfg: &ReconcileRepoConfig<'_>,
) -> std::result::Result<ReconcileReport, ReconcileError> {
    let lock_name = land_lock_key(cfg.repo);
    let lease = bus.lock_acquire(&lock_name, "forge-reconcile").await?;
    if staging::reconcile_fence(bus, cfg.repo).await?.is_none() {
        set_reconcile_fence(bus, cfg.repo, "reconcile in progress").await?;
    }
    let res = reconcile_locked(sys, bus, http, numbering, cfg).await;
    if let Err(ReconcileError::Stopped { reason, .. }) = &res {
        let _ = set_reconcile_fence(bus, cfg.repo, reason).await;
    }
    let _ = lease.release().await;
    res
}

async fn reconcile_locked(
    sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    numbering: &dyn NumberingProvider,
    cfg: &ReconcileRepoConfig<'_>,
) -> std::result::Result<ReconcileReport, ReconcileError> {
    let git_dir = cfg
        .work_root
        .join(format!("reconcile-{}.git", repo_key(cfg.repo)));
    if !sys.exists(&git_dir) {
        sys.mkdir(&git_dir).map_err(crate::io_at(&git_dir))?;
        run_git(sys, &git_dir, None, &["init", "--bare"])?;
    }

    // Read hub records, task trees, and staged refs BEFORE opening anything.
    let recorded = collect_recorded_state(bus, cfg.repo).await?;
    let staged_refs = list_staged_refs(sys, &git_dir, cfg.mirror_url)?;

    let mut max_recorded = recorded
        .hub_numbers
        .keys()
        .next_back()
        .copied()
        .unwrap_or(0);
    for (change, _) in &staged_refs {
        if let Some(n) = parse_pr_from_change(change) {
            max_recorded = max_recorded.max(n);
        }
    }

    // Numbering FIRST: before opening anything, ensure no issue/PR number <= max_recorded is issued.
    if let Err(e) = numbering.ensure_min_number(cfg.owner, cfg.repo, max_recorded) {
        return match e {
            NumberingError::CannotSatisfy(why) => Err(ReconcileError::Stopped {
                reason: format!("cannot satisfy numbering above {max_recorded}: {why}"),
                controller_lines: vec![format!(
                    "reconcile stopped ({}): cannot satisfy numbering >= {} ({why})",
                    cfg.repo,
                    max_recorded + 1
                )],
            }),
            NumberingError::Other(why) => Err(ReconcileError::Other(Box::new(other(why)))),
        };
    }

    // Fetch second host mirror (`main` and `refs/landing/*`) and forge refs.
    run_git(
        sys,
        &git_dir,
        None,
        &[
            "fetch",
            "--prune",
            cfg.mirror_url,
            "+refs/heads/*:refs/remotes/mirror/*",
            "+refs/landing/*:refs/remotes/mirror-landing/*",
        ],
    )?;
    run_git(
        sys,
        &git_dir,
        Some((cfg.lander_user, cfg.lander_token)),
        &[
            "fetch",
            "--prune",
            cfg.forge_git_url,
            "+refs/heads/*:refs/remotes/forge/*",
        ],
    )?;

    let mirror_main_ref = format!("refs/remotes/mirror/{}", cfg.main_branch);
    let mirror_main =
        git_ref_sha(sys, &git_dir, &mirror_main_ref).ok_or_else(|| ReconcileError::Stopped {
            reason: format!(
                "second host mirror has no {} branch for {}",
                cfg.main_branch, cfg.repo
            ),
            controller_lines: vec![format!(
                "reconcile stopped ({}): second host mirror lacks {}",
                cfg.repo, cfg.main_branch
            )],
        })?;

    // 1. Set forge `main` to the second host's `main`.
    let forge_main_ref = format!("refs/remotes/forge/{}", cfg.main_branch);
    let forge_main = git_ref_sha(sys, &git_dir, &forge_main_ref);
    if forge_main.as_deref() != Some(mirror_main.as_str()) {
        run_git(
            sys,
            &git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &[
                "push",
                "--force",
                cfg.forge_git_url,
                &format!("{mirror_main}:refs/heads/{}", cfg.main_branch),
            ],
        )?;
    }

    // 2. Verify every landing the hub recorded has its commit in Git `main`.
    for (pr, sha, src) in &recorded.landed_commits {
        if !git_is_ancestor(sys, &git_dir, sha, &mirror_main) {
            let label = pr.map_or_else(String::new, |p| format!(" #{p}"));
            let why = format!(
                "recorded landing{label} ({sha} in {src}) is missing from {} main",
                cfg.repo
            );
            return Err(ReconcileError::Stopped {
                reason: why.clone(),
                controller_lines: vec![format!("reconcile stopped ({}): {why}", cfg.repo)],
            });
        }
    }

    // 3. Close any open PR on the forge whose head is in `main`, and delete its staged ref.
    let mut open_prs = paginate_pulls(http, cfg.owner, cfg.repo, "open", cfg.admin_token).await?;
    let closed_prs = paginate_pulls(http, cfg.owner, cfg.repo, "closed", cfg.admin_token).await?;
    let mut closed_landed_prs = Vec::new();
    let mut deleted_staged_refs = BTreeSet::new();

    for pr in &open_prs {
        if git_is_ancestor(sys, &git_dir, &pr.head_sha, &mirror_main) {
            let merge_sha = find_merge_for_head(sys, &git_dir, &pr.head_sha, &mirror_main)?;
            mark_pr_landed(
                http,
                cfg.owner,
                cfg.repo,
                pr.number,
                &merge_sha,
                cfg.lander_token,
                Some(cfg.admin_token),
            )
            .await?;
            closed_landed_prs.push(pr.number);
            for (change, _) in &staged_refs {
                if parse_pr_from_change(change) == Some(pr.number) {
                    delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
                    deleted_staged_refs.insert(change.clone());
                }
            }
        }
    }
    open_prs.retain(|p| !closed_landed_prs.contains(&p.number));

    // 4. Reconcile `public` and the release record against GitHub's `main`.
    let forge_public = git_ref_sha(sys, &git_dir, "refs/remotes/forge/public");
    let public_sha =
        reconcile_public_and_release_record(sys, bus, &git_dir, cfg, &mirror_main, forge_public)
            .await?;

    // 5. Take up every `refs/landing/*` on the second host.
    let mut kept_staged_refs = Vec::new();
    let mut recovered_prs = Vec::new();
    let mut controller_lines = Vec::new();

    for (change, merge_sha) in &staged_refs {
        if deleted_staged_refs.contains(change) {
            continue;
        }
        if git_is_ancestor(sys, &git_dir, merge_sha, &mirror_main) {
            delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
            deleted_staged_refs.insert(change.clone());
            continue;
        }
        let parents = git_parents(sys, &git_dir, merge_sha)?;
        if parents.len() >= 2 && git_is_ancestor(sys, &git_dir, &parents[1], &mirror_main) {
            // The change's head already landed on main (for example via a recovered PR).
            delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
            deleted_staged_refs.insert(change.clone());
            continue;
        }
        let staged_pr = parse_pr_from_change(change);
        if let Some(pr_num) = staged_pr {
            if open_prs.iter().any(|p| p.number == pr_num) {
                // Restored store still names this open PR: keep staged ref and let it pass the gate again.
                kept_staged_refs.push(change.clone());
                continue;
            }
            if closed_prs.iter().any(|p| p.number == pr_num) {
                // Change closed without landing: delete staged ref.
                delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
                deleted_staged_refs.insert(change.clone());
                continue;
            }
        }
        // Neither open nor closed PR exists in the restored database for this staged merge:
        // push merge's second parent as `recovered/<change>` and open a recovered PR.
        if parents.len() < 2 {
            return Err(ReconcileError::Stopped {
                reason: format!(
                    "staged merge {merge_sha} (refs/landing/{change}) lacks a second parent"
                ),
                controller_lines: vec![format!(
                    "reconcile stopped ({}): staged ref {change} is not a merge commit",
                    cfg.repo
                )],
            });
        }
        let head_sha = parents[1].clone();
        let rec_branch = recovered_branch(change)?;
        run_git(
            sys,
            &git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &[
                "push",
                "--force",
                cfg.forge_git_url,
                &format!("{head_sha}:refs/heads/{rec_branch}"),
            ],
        )?;

        let existing = open_prs.iter().find(|p| p.head_ref == rec_branch);
        let new_pr_num = if let Some(p) = existing {
            p.number
        } else {
            let subject = query_git(
                sys,
                &git_dir,
                None,
                &["show", "-s", "--format=%s", &head_sha],
            )
            .unwrap_or_default()
            .trim()
            .chars()
            .take(120)
            .collect::<String>();
            let title = if subject.is_empty() {
                format!("[recovered] {change}")
            } else {
                format!("[recovered] {change}: {subject}")
            };
            let body = format!(
                "Recovered from off-host staged ref `refs/landing/{change}` at head `{head_sha}`.\n\n\
                 Marked `recovered`: review again before landing."
            );
            let create_path = format!("/repos/{}/{}/pulls", cfg.owner, cfg.repo);
            let payload = json!({
                "title": title,
                "head": rec_branch,
                "base": cfg.main_branch,
                "body": body,
            })
            .to_string();
            let r = http
                .send(Req::with("POST", &create_path, cfg.admin_token, &payload))
                .await
                .map_err(|e| other(format!("POST {create_path}: {e}")))?;
            if !r.ok() {
                return Err(ReconcileError::Other(Box::new(other(format!(
                    "POST {create_path}: the forge answered {}",
                    r.status
                )))));
            }
            let num = r
                .json()
                .and_then(|v| v["number"].as_u64())
                .ok_or_else(|| other("created recovered pull request has no number"))?;
            if num <= max_recorded {
                return Err(ReconcileError::Stopped {
                    reason: format!(
                        "provider issued PR #{num} at or below recorded floor {max_recorded}"
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): PR #{num} violated numbering floor {max_recorded}",
                        cfg.repo
                    )],
                });
            }
            num
        };

        controller_lines.push(format!(
            "recovered PR #{new_pr_num} on {} from refs/landing/{change} at {} (review required)",
            cfg.repo,
            &head_sha[..8]
        ));
        recovered_prs.push(RecoveredPr {
            change: change.clone(),
            pr: new_pr_num,
            branch: rec_branch,
            head: head_sha,
        });
        kept_staged_refs.push(change.clone());
    }

    // 6. List any PR or issue the hub's records name and the forge database lacks.
    let db_numbers = paginate_issue_numbers(http, cfg.owner, cfg.repo, cfg.admin_token).await?;
    let mut missing_from_db = Vec::new();
    for (num, sources) in &recorded.hub_numbers {
        if db_numbers.contains(num) {
            continue;
        }
        // Double-check directly by number in case an item was missed by pagination boundaries.
        let check_path = format!("/repos/{}/{}/issues/{num}", cfg.owner, cfg.repo);
        let r = http
            .send(Req::get(&check_path, cfg.admin_token))
            .await
            .map_err(|e| other(format!("GET {check_path}: {e}")))?;
        if r.status == 404 {
            let src_list: Vec<String> = sources.iter().cloned().collect();
            controller_lines.push(format!(
                "missing in {} database: #{num} (named by {})",
                cfg.repo,
                src_list.join(", ")
            ));
            missing_from_db.push(MissingDbItem {
                number: *num,
                sources: src_list,
            });
        } else if !r.ok() {
            return Err(ReconcileError::Other(Box::new(other(format!(
                "GET {check_path}: the forge answered {}",
                r.status
            )))));
        }
    }

    // Pass finished cleanly: lift the reconcile fence so landing can resume.
    clear_reconcile_fence(bus, cfg.repo).await?;

    Ok(ReconcileReport {
        repo: cfg.repo.to_string(),
        main_sha: mirror_main,
        public_sha,
        closed_landed_prs,
        deleted_staged_refs: deleted_staged_refs.into_iter().collect(),
        kept_staged_refs,
        recovered_prs,
        missing_from_db,
        max_recorded_number: max_recorded,
        controller_lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    #[test]
    fn fork_commit_trailer_parses_single_and_rejects_conflicts() {
        let sha1 = "1".repeat(40);
        let sha2 = "2".repeat(40);
        assert_eq!(
            parse_fork_commit_trailer(&format!("Release 1\n\nFork-Commit: {sha1}\n")).unwrap(),
            Some(sha1.clone())
        );
        assert_eq!(parse_fork_commit_trailer("Initial commit\n").unwrap(), None);
        assert!(
            parse_fork_commit_trailer(&format!("Fork-Commit: {sha1}\nFork-Commit: {sha2}\n"))
                .is_err()
        );
        assert!(parse_fork_commit_trailer("Fork-Commit: notasha\n").is_err());
    }

    #[tokio::test]
    async fn sqlite_numbering_raises_issue_index_and_rejects_postgres() {
        let dir = tempfile::tempdir().unwrap();
        let mut f: ForgeInstall = toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/admin.token"
"#,
            d = dir.path().display()
        ))
        .unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(
            &dir.path().join("custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        sys.on(|c| {
            if c.program == "sqlite3" && c.args.first().map(String::as_str) == Some("-readonly") {
                Output::success("1\n")
            } else if c.program == "sqlite3" {
                Output::success("42\n")
            } else {
                Output::success("")
            }
        });
        let p = default_numbering(&sys, &f);
        p.ensure_min_number("fleet", "one", 42).unwrap();
        drop(p);
        assert!(
            sys.runs()
                .iter()
                .any(|r| r.contains("INSERT INTO issue_index") && r.contains("42"))
        );

        // Non-SQLite returns CannotSatisfy.
        f.server.as_mut().unwrap().database = ForgeDatabase::Postgres;
        let pg = default_numbering(&sys, &f);
        let err = pg.ensure_min_number("fleet", "one", 42).unwrap_err();
        assert!(matches!(err, NumberingError::CannotSatisfy(_)), "{err:?}");
    }

    #[test]
    fn hub_state_parsers_collect_numbers_and_landed_commits_for_one_repo() {
        let sha1 = "a".repeat(40);
        let sha2 = "b".repeat(40);
        let mut rec = RecordedState::default();
        parse_prs_into(
            "one",
            &format!(
                "# read 20261203T100000Z\n\
                 one\t11\t{sha1}\topen\tok\t0\tpass\t20261203T100000Z\n\
                 # pr\tone\t12\t1\t1\n\
                 # taskpr\tone\t10\t12\n\
                 other\t99\t{sha2}\topen\tok\t0\tpass\t20261203T100000Z\n"
            ),
            &mut rec,
        );
        parse_backlog_into(
            "one",
            "# screen one 14\n# unassigned one 15\none\t16\tready\t20261203T100000Z\ttitle\nother\t88\tready\t20261203T100000Z\ttitle\n",
            &mut rec,
        );
        parse_tasks_into(
            "one",
            "one\t17\tassign\tcontroller\tw19\t20261203T100000Z\n\
             # tree\tlinux192\tw19\tone\t18\timplement\t20261203T100000Z\tassign\tcontroller\tw19\t20261203T100000Z\n\
             # tree\tlinux192\tw19\tother\t77\timplement\t20261203T100000Z\tassign\tcontroller\tw19\t20261203T100000Z\n",
            &mut rec,
        );
        parse_landed_log_into(
            "one",
            &format!("20261203T100000Z one #19 {sha1} title\n20261203T100000Z other #66 {sha2}\n"),
            &mut rec,
        );

        let nums: Vec<u64> = rec.hub_numbers.keys().copied().collect();
        assert_eq!(nums, vec![10, 11, 12, 14, 15, 16, 17, 18, 19]);
        assert_eq!(
            rec.landed_commits,
            vec![(Some(19), sha1, "HGL_STATE/landed.log".to_string())]
        );
    }
}
