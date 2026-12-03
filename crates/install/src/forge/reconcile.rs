//! Post-restore reconciliation pass and issue/PR numbering floor (FORGE-15, §12.8).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_config::{ForgeDatabase, ForgeInstall, ForgeServer};
use hgl_ai_proto::{
    Kind, Note, ROUTING_PREFIX, STREAM_NOTES, STREAM_ROUTING, Seat, TreeRecord, check_branch,
    check_head, repo_key, routing::RoutingEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::forge::adopt::Ini;
use crate::forge::api::{Http, Req};
use crate::forge::backup::{
    clear_restore_archive_marker, restore_marker_archived_by_restore, restore_marker_path,
};
use crate::forge::scopes::database_file;
use crate::forge::staging::{
    self, ForgeLease, bump_max_number, clear_reconcile_fence, delete_staged_ref, list_staged_refs,
    mark_pr_landed, parse_pr_from_change, query_git, read_max_number, recovered_branch,
    restore_archive_key, run_git, set_reconcile_fence,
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

/// Surviving host selected as source of truth during FORGE-15 reconcile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SurvivingHost {
    /// Primary forge host was lost; second-host mirror survived (default).
    #[default]
    PrimaryLost,
    /// Second-host mirror was lost; primary forge host survived.
    SecondHostLost,
}

/// Active release provider configured for this repository (§12.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleaseProvider {
    #[default]
    Forge,
    GitHub,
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
    /// Forge server data directory, used to clear `<data_dir>/reconcile-pending.<repo>` on clean pass
    /// and update local SQLite protection allowlist during non-fast-forward rollback.
    pub data_dir: Option<&'a Path>,
    /// Which host survived a loss and acts as source of truth (`PrimaryLost` by default).
    pub survivor: SurvivingHost,
    /// Configured active release provider (`Forge` by default; `GitHub` after cut-over back).
    pub release_provider: ReleaseProvider,
    /// Configured controller seat (`[github] controller`, default when `None`).
    pub controller_seat: Option<&'a str>,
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

pub(crate) fn parse_verdict_key_pr(repo: &str, rk: &str, key: &str) -> Option<u64> {
    let rest = key
        .strip_prefix(&format!("verdict.{repo}."))
        .or_else(|| key.strip_prefix(&format!("verdict.{rk}.")))?;
    let num_str = rest.split('.').next()?;
    num_str.parse::<u64>().ok()
}

pub(crate) fn parse_ended_key_issue(repo: &str, key: &str) -> Option<u64> {
    let (_, after_seat) = key.split_once('.')?;
    let rest = after_seat.strip_prefix(&format!("{repo}-"))?;
    rest.parse::<u64>().ok()
}

pub(crate) fn parse_thread_issue(repo: &str, value: &Value) -> Option<u64> {
    let s = value.get("issue").and_then(Value::as_str)?;
    let rest = s.strip_prefix(&format!("{repo}#"))?;
    rest.parse::<u64>().ok()
}

fn collect_batch_numbers(v: &Value, src: &str, rec: &mut RecordedState) {
    if let Some(n) = v.get("draft_pr").and_then(Value::as_u64) {
        rec.add_num(n, src);
    }
    if let Some(omitted) = v.get("omitted").and_then(Value::as_array) {
        for item in omitted {
            if let Some(n) = item.as_u64() {
                rec.add_num(n, src);
            }
        }
    }
    for field in ["members", "dropped", "requested"] {
        if let Some(arr) = v.get(field).and_then(Value::as_array) {
            for item in arr {
                if let Some(n) = item.get("pr").and_then(Value::as_u64) {
                    rec.add_num(n, src);
                }
                if let Some(n) = item.get("task").and_then(Value::as_u64) {
                    rec.add_num(n, src);
                }
            }
        }
    }
    if let Some(ds) = v.get("drop_source") {
        collect_batch_numbers(ds, src, rec);
    }
}

fn collect_train_numbers(v: &Value, src: &str, rec: &mut RecordedState) {
    match v {
        Value::Array(arr) => {
            for item in arr {
                if let Some(n) = item.as_u64() {
                    rec.add_num(n, src);
                } else {
                    collect_train_numbers(item, src, rec);
                }
            }
        }
        Value::Object(map) => {
            for key in ["pr", "draft_pr", "task"] {
                if let Some(n) = map.get(key).and_then(Value::as_u64) {
                    rec.add_num(n, src);
                }
            }
            for arr_key in ["cars", "pending", "left", "order", "prs"] {
                if let Some(sub) = map.get(arr_key) {
                    collect_train_numbers(sub, src, rec);
                }
            }
        }
        _ => {}
    }
}

fn build_record_matches_repo(key: &str, repo: &str, rk: &str, v: &Value) -> bool {
    if v.get("repo").and_then(Value::as_str) == Some(repo) {
        return true;
    }
    for sep_repo in [repo, rk] {
        if key.ends_with(&format!(".{sep_repo}"))
            || key.contains(&format!(".{sep_repo}."))
            || key.starts_with(&format!("{sep_repo}."))
        {
            return true;
        }
    }
    false
}

fn collect_build_record_numbers(v: &Value, src: &str, rec: &mut RecordedState) {
    for key in ["forge_number", "pr", "issue", "draft_pr", "task"] {
        if let Some(n) = v.get(key).and_then(Value::as_u64) {
            rec.add_num(n, src);
        }
    }
    collect_batch_numbers(v, src, rec);
    collect_train_numbers(v, src, rec);
}

fn collect_train_state_value(raw: &str, src: &str, rec: &mut RecordedState) {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        if let Some(n) = v.as_u64() {
            rec.add_num(n, src);
        } else {
            collect_train_numbers(&v, src, rec);
        }
        return;
    }
    for word in raw.split_whitespace() {
        if let Ok(n) = word.parse::<u64>() {
            rec.add_num(n, src);
        }
    }
}

fn collect_authors_ledger(raw: &str, src: &str, rec: &mut RecordedState) {
    for line in raw.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if let ["task", issue] = fields.as_slice()
            && let Ok(n) = issue.parse::<u64>()
        {
            rec.add_num(n, src);
        }
    }
}

/// Parse durable hub buckets (`HGL_STATE`, `HGL_TREES`, `HGL_BUILD`, `HGL_VERDICTS`,
/// `HGL_ENDED`, `HGL_THREADS`, `HGL_ROUTING`, `HGL_NOTES`) for `repo`.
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

    let max_n = read_max_number(bus, repo).await?;
    if max_n > 0 {
        rec.add_num(max_n, "HGL_STATE/forge.max_number");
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
            let src = format!("HGL_STATE/{key}");
            if let Ok(pr) = suffix.parse::<u64>() {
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
            } else if suffix.starts_with("batch-") {
                if let Some(entry) = bus.state_get(&key).await?
                    && let Ok(v) = serde_json::from_str::<Value>(&entry.value)
                {
                    collect_batch_numbers(&v, &src, &mut rec);
                }
            } else if suffix == "t"
                && let Some(entry) = bus.state_get(&key).await?
                && let Ok(v) = serde_json::from_str::<Value>(&entry.value)
            {
                collect_train_numbers(&v, &src, &mut rec);
            }
        }
    }

    for key in [
        format!("train.{repo}"),
        format!("train.{rk}"),
        format!("train.order.{repo}"),
        format!("train.order.{rk}"),
    ] {
        if !seen_keys.insert(key.clone()) {
            continue;
        }
        if let Some(entry) = bus.state_get(&key).await? {
            collect_train_state_value(&entry.value, &format!("HGL_STATE/{key}"), &mut rec);
        }
    }

    let mut author_prefixes = vec![format!("authors.{repo}.")];
    let rk_author_prefix = format!("authors.{rk}.");
    if !author_prefixes.contains(&rk_author_prefix) {
        author_prefixes.push(rk_author_prefix);
    }
    for prefix in author_prefixes {
        for key in bus.state_keys(&prefix).await? {
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            let Some(suffix) = key.strip_prefix(&prefix) else {
                continue;
            };
            let src = format!("HGL_STATE/{key}");
            if let Ok(n) = suffix.parse::<u64>() {
                rec.add_num(n, &src);
            }
            if let Some(entry) = bus.state_get(&key).await? {
                collect_authors_ledger(&entry.value, &src, &mut rec);
            }
        }
    }

    let trees: Vec<TreeRecord> = bus.trees_strict().await?;
    for t in trees {
        if t.task.repo == repo {
            rec.add_num(t.task.issue, "HGL_TREES");
        }
    }

    let intake_prefixes = [format!("intake.{repo}."), format!("intake.{rk}.")];
    for key in bus.build_keys("").await? {
        let src = format!("HGL_BUILD/{key}");
        for intake_prefix in &intake_prefixes {
            if let Some(suffix) = key.strip_prefix(intake_prefix)
                && let Ok(n) = suffix.parse::<u64>()
            {
                rec.add_num(n, &src);
            }
        }
        if let Some(entry) = bus.build_get(&key).await?
            && let Ok(v) = serde_json::from_slice::<Value>(&entry.value)
            && (intake_prefixes.iter().any(|p| key.starts_with(p))
                || build_record_matches_repo(&key, repo, &rk, &v))
        {
            collect_build_record_numbers(&v, &src, &mut rec);
        }
    }

    let mut verdict_prefixes = vec![format!("verdict.{repo}.")];
    let rk_verdict = format!("verdict.{rk}.");
    if !verdict_prefixes.contains(&rk_verdict) {
        verdict_prefixes.push(rk_verdict);
    }
    for prefix in verdict_prefixes {
        for key in bus.verdict_keys(&prefix).await? {
            if let Some(pr) = parse_verdict_key_pr(repo, &rk, &key) {
                rec.add_num(pr, &format!("HGL_VERDICTS/{key}"));
            }
        }
    }

    for key in bus.ended_keys("").await? {
        if let Some(issue) = parse_ended_key_issue(repo, &key) {
            rec.add_num(issue, &format!("HGL_ENDED/{key}"));
        }
    }

    for t in bus.threads_strict::<Value>().await? {
        if let Some(n) = parse_thread_issue(repo, &t) {
            let id = t.get("id").and_then(Value::as_str).unwrap_or("thread");
            rec.add_num(n, &format!("HGL_THREADS/{id}"));
        }
    }

    let _ = bus
        .history_find(STREAM_NOTES, "hgl.notes.>", DateTime::UNIX_EPOCH, |m| {
            if let Ok(n) = serde_json::from_slice::<Note>(&m.payload)
                && n.repo.as_deref() == Some(repo)
            {
                if n.issue > 0 {
                    rec.add_num(n.issue, "HGL_NOTES");
                }
                if let Some(pr) = n.pr {
                    rec.add_num(pr, "HGL_NOTES");
                }
            }
            false
        })
        .await?;

    let routing_subject = format!("{ROUTING_PREFIX}.>");
    let _ = bus
        .history_find(
            STREAM_ROUTING,
            &routing_subject,
            DateTime::UNIX_EPOCH,
            |m| {
                if let Ok(ev) = serde_json::from_slice::<RoutingEvent>(&m.payload)
                    && ev.task.repo == repo
                    && ev.task.issue > 0
                {
                    rec.add_num(ev.task.issue, "HGL_ROUTING");
                }
                false
            },
        )
        .await?;

    Ok(rec)
}

#[derive(Debug, Clone)]
struct ForgePull {
    number: u64,
    head_sha: String,
    head_ref: String,
    base_ref: String,
    head_label: String,
    head_repo_full: Option<String>,
    merge_commit_sha: Option<String>,
    merged: bool,
}

fn is_same_repo_pr(pr: &ForgePull, owner: &str, repo: &str) -> bool {
    let expected_full = format!("{owner}/{repo}");
    let label_owner = pr.head_label.split_once(':').map(|(o, _)| o);
    pr.head_repo_full.as_deref() == Some(expected_full.as_str())
        && label_owner.is_none_or(|o| o == owner)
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
            let raw_ref = item["head"]["ref"].as_str().unwrap_or_default();
            let head_label = item["head"]["label"].as_str().unwrap_or_default();
            // Forgejo returns `refs/pull/<n>/head` for `head.ref` when the source branch ref
            // is absent from Git; recover the branch name from `head.label` in that case.
            let head_ref = if !raw_ref.is_empty() && !raw_ref.starts_with("refs/") {
                raw_ref.to_string()
            } else {
                head_label
                    .split_once(':')
                    .map_or(head_label, |(_, b)| b)
                    .to_string()
            };
            let merged = item["merged"].as_bool().unwrap_or(false);
            let base_ref = item["base"]["ref"].as_str().unwrap_or_default().to_string();
            let head_repo_full = item["head"]["repo"]["full_name"]
                .as_str()
                .map(str::to_string);
            let merge_commit_sha = item["merge_commit_sha"].as_str().map(str::to_string);
            out.push(ForgePull {
                number,
                head_sha,
                head_ref,
                base_ref,
                head_label: head_label.to_string(),
                head_repo_full,
                merge_commit_sha,
                merged,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ReleaseSideRefs {
    cutovers: BTreeMap<String, String>,
    closing: Option<String>,
    closed: Option<String>,
}

fn list_release_refs(sys: &dyn System, git_dir: &Path, prefix: &str) -> Result<ReleaseSideRefs> {
    let out = query_git(
        sys,
        git_dir,
        None,
        &["for-each-ref", "--format=%(refname) %(objectname)", prefix],
    )?;
    let mut side = ReleaseSideRefs::default();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((full, sha)) = line.split_once(' ') else {
            continue;
        };
        let Some(rel) = full.strip_prefix(prefix) else {
            continue;
        };
        if let Some(g) = rel.strip_prefix("cutover/") {
            side.cutovers.insert(g.to_string(), sha.to_string());
        } else if rel == "closing" {
            side.closing = Some(sha.to_string());
        } else if rel == "closed" {
            side.closed = Some(sha.to_string());
        }
        // Other `refs/release/<attempt>` archive refs are retained untouched and ignored.
    }
    Ok(side)
}

#[derive(Debug, Clone)]
struct ReleasePlan {
    target_public: Option<String>,
    forge_expected_public: Option<String>,
    mirror_expected_public: Option<String>,
    forge_push_public: Option<String>,
    mirror_push_public: Option<String>,
    forge_push_release: Vec<(String, String)>,
    mirror_push_release: Vec<(String, String)>,
    forge_delete_release: Vec<String>,
    mirror_delete_release: Vec<String>,
    rel_key: String,
    rev: u64,
    updated_record: Option<ReleaseBackRecord>,
    post_delete_record: Option<ReleaseBackRecord>,
}

fn parse_pending_cutover(record: &ReleaseBackRecord) -> Option<(String, String)> {
    let p = record.extra.get("pending")?;
    let from = p
        .get("from")
        .or_else(|| p.get("source"))
        .and_then(Value::as_str)
        .filter(|s| check_head(s).is_ok())?;
    let to = p
        .get("to")
        .or_else(|| p.get("target"))
        .and_then(Value::as_str)
        .or(record.baseline.as_deref())
        .filter(|s| check_head(s).is_ok())?;
    Some((from.to_string(), to.to_string()))
}

impl ReleasePlan {
    fn touches_forge(&self) -> bool {
        self.forge_push_public.is_some()
            || !self.forge_push_release.is_empty()
            || !self.forge_delete_release.is_empty()
    }
}

fn release_stopped(cfg: &ReconcileRepoConfig<'_>, reason: String, short: String) -> ReconcileError {
    ReconcileError::Stopped {
        reason,
        controller_lines: vec![format!("reconcile stopped ({}): {short}", cfg.repo)],
    }
}

/// Read and pre-validate ALL release state (`public`, `refs/release/cutover/*`, `closing`,
/// `closed`, `HGL_BUILD/release-back.<repo>`, and upstream `main`) on BOTH hosts BEFORE any
/// mutation to either `main`, `public`, or `refs/release/*`.
async fn plan_public_and_release_reconcile(
    sys: &dyn System,
    bus: &Bus,
    git_dir: &Path,
    cfg: &ReconcileRepoConfig<'_>,
    survivor_main: &str,
) -> std::result::Result<ReleasePlan, ReconcileError> {
    let forge_public = git_ref_sha(sys, git_dir, "refs/remotes/forge/public");
    let mirror_public = git_ref_sha(sys, git_dir, "refs/remotes/mirror/public");
    let forge_rel = list_release_refs(sys, git_dir, "refs/remotes/forge-release/")?;
    let mirror_rel = list_release_refs(sys, git_dir, "refs/remotes/mirror-release/")?;

    let rel_key = format!("release-back.{}", repo_key(cfg.repo));
    let (mut record, rev): (ReleaseBackRecord, u64) = match bus.build_get(&rel_key).await? {
        Some(entry) => {
            let parsed = serde_json::from_slice(&entry.value)
                .map_err(|e| other(format!("unreadable HGL_BUILD/{rel_key}: {e}")))?;
            (parsed, entry.revision)
        }
        None => (ReleaseBackRecord::default(), 0),
    };

    let record_empty = record.baseline.is_none()
        && record.initial_public.is_none()
        && record.confirmed.is_none()
        && record.closed_at.is_none()
        && !record.extra.contains_key("closing")
        && !record.extra.contains_key("pending")
        && !record.extra.contains_key("closed_from");

    let has_any = forge_public.is_some()
        || mirror_public.is_some()
        || !forge_rel.cutovers.is_empty()
        || forge_rel.closing.is_some()
        || forge_rel.closed.is_some()
        || !mirror_rel.cutovers.is_empty()
        || mirror_rel.closing.is_some()
        || mirror_rel.closed.is_some()
        || !record_empty;

    if cfg.public_remote_url.is_none() && has_any {
        return Err(release_stopped(
            cfg,
            format!(
                "public_remote_url is required to reconcile public branch / release-back for {}",
                cfg.repo
            ),
            "missing public remote URL for existing public/release-back state".into(),
        ));
    }

    let gh_main = if let Some(pub_url) = cfg.public_remote_url {
        let spec = format!("+refs/heads/{}:refs/remotes/public/main", cfg.main_branch);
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

    // Validate marker uniqueness across both hosts before choosing any action.
    let mut all_cutovers: BTreeMap<String, String> = BTreeMap::new();
    for (g, b) in forge_rel.cutovers.iter().chain(mirror_rel.cutovers.iter()) {
        if check_head(g).is_err() {
            return Err(release_stopped(
                cfg,
                format!("invalid cutover ref name refs/release/cutover/{g}"),
                format!("invalid cutover ref {g}"),
            ));
        }
        if let Some(prev_b) = all_cutovers.get(g)
            && prev_b != b
        {
            return Err(release_stopped(
                cfg,
                format!("conflicting cutover tips {prev_b} vs {b} for {g}"),
                format!("conflicting cutover {g}"),
            ));
        }
        all_cutovers.insert(g.clone(), b.clone());
    }
    if all_cutovers.len() > 1 {
        return Err(release_stopped(
            cfg,
            format!("multiple concurrent cutover refs present for {}", cfg.repo),
            "multiple conflicting cutover refs".into(),
        ));
    }
    let cutover = all_cutovers.into_iter().next();

    let closing = match (&forge_rel.closing, &mirror_rel.closing) {
        (Some(f), Some(m)) if f != m => {
            return Err(release_stopped(
                cfg,
                format!("forge closing {f} disagrees with mirror closing {m}"),
                "conflicting closing refs".into(),
            ));
        }
        (Some(f), _) => Some(f.clone()),
        (None, Some(m)) => Some(m.clone()),
        (None, None) => None,
    };

    let closed = match (&forge_rel.closed, &mirror_rel.closed) {
        (Some(f), Some(m)) if f != m => {
            return Err(release_stopped(
                cfg,
                format!("forge closed {f} disagrees with mirror closed {m}"),
                "conflicting closed refs".into(),
            ));
        }
        (Some(f), _) => Some(f.clone()),
        (None, Some(m)) => Some(m.clone()),
        (None, None) => None,
    };

    let pending_cutover = parse_pending_cutover(&record);
    if let (Some((cg, cb)), Some((pg, pb))) = (&cutover, &pending_cutover)
        && (cg != pg || cb != pb)
    {
        return Err(release_stopped(
            cfg,
            format!("conflicting cutover ref {cg}->{cb} and pending {pg}->{pb}"),
            "conflicting cutover and pending state".into(),
        ));
    }
    let effective_cutover = cutover.or_else(|| {
        pending_cutover.filter(|(pg, _)| {
            cfg.survivor == SurvivingHost::SecondHostLost || closed.as_deref() == Some(pg.as_str())
        })
    });

    if effective_cutover.is_some() && closing.is_some() {
        return Err(release_stopped(
            cfg,
            format!("conflicting cutover and closing markers for {}", cfg.repo),
            "conflicting cutover and closing markers".into(),
        ));
    }

    let survivor_public = match cfg.survivor {
        SurvivingHost::PrimaryLost => mirror_public.as_deref(),
        SurvivingHost::SecondHostLost => forge_public.as_deref(),
    };
    let rebuilt_public = match cfg.survivor {
        SurvivingHost::PrimaryLost => forge_public.as_deref(),
        SurvivingHost::SecondHostLost => mirror_public.as_deref(),
    };

    let mut plan = ReleasePlan {
        target_public: forge_public.clone(),
        forge_expected_public: forge_public.clone(),
        mirror_expected_public: mirror_public.clone(),
        forge_push_public: None,
        mirror_push_public: None,
        forge_push_release: Vec::new(),
        mirror_push_release: Vec::new(),
        forge_delete_release: Vec::new(),
        mirror_delete_release: Vec::new(),
        rel_key,
        rev,
        updated_record: None,
        post_delete_record: None,
    };

    // 1. Repeat cut-over intent (`refs/release/cutover/<G>` at `B` or `SecondHostLost` pending(G, B)): Updates 8, 9 & 11.
    if let Some((g, b)) = effective_cutover {
        if let Some(c) = &closed
            && c != &g
        {
            return Err(release_stopped(
                cfg,
                format!("cutover/{g}->{b} conflicts with closed marker {c}"),
                format!("cutover/{g} conflicts with closed marker {c}"),
            ));
        }
        if !git_is_ancestor(sys, git_dir, &b, survivor_main) {
            return Err(release_stopped(
                cfg,
                format!("cutover target {b} is not an ancestor of survivor main {survivor_main}"),
                format!("cutover target {b} not in main"),
            ));
        }
        if gh_main.as_deref() != Some(b.as_str()) {
            return Err(release_stopped(
                cfg,
                format!("cutover/{g} expects GitHub main {b}, got {:?}", gh_main),
                format!("GitHub main disagrees with cutover target {b}"),
            ));
        }
        for (side, val) in [("forge", &forge_public), ("mirror", &mirror_public)] {
            if let Some(p) = val
                && p != &g
                && p != &b
            {
                return Err(release_stopped(
                    cfg,
                    format!("{side} public {p} is neither cutover source {g} nor target {b}"),
                    format!("{side} public {p} conflicts with cutover {g}->{b}"),
                ));
            }
        }
        if survivor_public.is_none() {
            return Err(release_stopped(
                cfg,
                format!(
                    "surviving host lacks public branch for cutover/{g} in {}",
                    cfg.repo
                ),
                "surviving host missing public for cutover".into(),
            ));
        }
        // Retire any matching old `closed == G` marker BEFORE deleting `cutover/<G>` so a crash never
        // leaves both `public == B` + `closed == G` without cutover intent on a mirror.
        if forge_rel.closed.as_deref() == Some(g.as_str()) {
            plan.forge_delete_release.push("closed".into());
        }
        if mirror_rel.closed.as_deref() == Some(g.as_str()) {
            plan.mirror_delete_release.push("closed".into());
        }
        let mirror_had_cutover =
            mirror_rel.cutovers.get(&g).map(String::as_str) == Some(b.as_str());
        let mirror_needs_public = mirror_public.as_deref() != Some(b.as_str());
        let forge_needs_public = forge_public.as_deref() != Some(b.as_str());
        if mirror_needs_public && !mirror_had_cutover {
            // Update 11: reseed `refs/release/cutover/<G>` on mirror before mutating either `public`.
            plan.mirror_push_release
                .push((format!("cutover/{g}"), b.clone()));
            plan.mirror_delete_release.push(format!("cutover/{g}"));
        } else if mirror_rel.cutovers.contains_key(&g) {
            plan.mirror_delete_release.push(format!("cutover/{g}"));
        }
        if forge_needs_public {
            plan.forge_push_public = Some(b.clone());
        }
        if mirror_needs_public {
            plan.mirror_push_public = Some(b.clone());
        }
        if forge_rel.cutovers.contains_key(&g) {
            plan.forge_delete_release.push(format!("cutover/{g}"));
        }
        record.baseline = Some(b.clone());
        record.initial_public = Some(b.clone());
        record.confirmed = None;
        record.closed_at = None;
        record.extra.remove("closing");
        record.extra.remove("closed_from");
        record
            .extra
            .insert("pending".into(), json!({ "from": g, "to": b }));
        plan.updated_record = Some(record.clone());
        let mut final_rec = record;
        final_rec.extra.remove("pending");
        plan.post_delete_record = Some(final_rec);
        plan.target_public = Some(b);
        return Ok(plan);
    }

    // 2. Completed handoff (`refs/release/closed` at `G`): Update 10 (precedes `closing`).
    if let Some(g) = closed {
        if let Some(cl) = &closing
            && cl != &g
        {
            return Err(release_stopped(
                cfg,
                format!("conflicting closing {cl} and closed {g} markers"),
                "conflicting closing and closed markers".into(),
            ));
        }
        if survivor_public != Some(g.as_str()) {
            return Err(release_stopped(
                cfg,
                format!(
                    "closed marker {g} requires survivor public == {g}, got {:?}",
                    survivor_public
                ),
                format!("survivor public disagrees with closed {g}"),
            ));
        }
        if let Some(rp) = rebuilt_public
            && rp != g
        {
            return Err(release_stopped(
                cfg,
                format!("rebuilt host public {rp} conflicts with closed {g}"),
                format!("rebuilt public {rp} conflicts with closed {g}"),
            ));
        }
        let upstream_ok = gh_main
            .as_deref()
            .is_some_and(|u| u == g || git_is_ancestor(sys, git_dir, &g, u));
        if !upstream_ok {
            return Err(release_stopped(
                cfg,
                format!(
                    "GitHub main {:?} does not contain closed point {g}",
                    gh_main
                ),
                format!("GitHub main disagrees with closed {g}"),
            ));
        }
        if forge_public.as_deref() != Some(g.as_str()) {
            plan.forge_push_public = Some(g.clone());
        }
        if mirror_public.as_deref() != Some(g.as_str()) {
            plan.mirror_push_public = Some(g.clone());
        }
        if forge_rel.closed.as_deref() != Some(g.as_str()) {
            plan.forge_push_release.push(("closed".into(), g.clone()));
        }
        if mirror_rel.closed.as_deref() != Some(g.as_str()) {
            plan.mirror_push_release.push(("closed".into(), g.clone()));
        }
        if forge_rel.closing.is_some() {
            plan.forge_delete_release.push("closing".into());
        }
        if mirror_rel.closing.is_some() {
            plan.mirror_delete_release.push("closing".into());
        }
        if git_is_ancestor(sys, git_dir, &g, survivor_main) {
            record.baseline = Some(g.clone());
            record.initial_public.get_or_insert_with(|| g.clone());
            record.confirmed = None;
        }
        if record.closed_at.is_none() {
            record.closed_at = Some(commit_utc_stamp(sys, git_dir, &g));
        }
        record.extra.remove("closing");
        record.extra.insert("closed_from".into(), json!(g));
        plan.updated_record = Some(record);
        plan.target_public = Some(g);
        return Ok(plan);
    }

    // 3. In-progress handoff (`refs/release/closing` at `G`): Updates 9 & 10.
    if let Some(g) = closing {
        if survivor_public != Some(g.as_str()) {
            return Err(release_stopped(
                cfg,
                format!(
                    "closing marker {g} requires survivor public == {g}, got {:?}",
                    survivor_public
                ),
                format!("survivor public disagrees with closing {g}"),
            ));
        }
        if let Some(rp) = rebuilt_public
            && rp != g
        {
            return Err(release_stopped(
                cfg,
                format!("rebuilt host public {rp} conflicts with closing {g}"),
                format!("rebuilt public {rp} conflicts with closing {g}"),
            ));
        }
        let upstream_ok = gh_main
            .as_deref()
            .is_some_and(|u| u == g || git_is_ancestor(sys, git_dir, &g, u));
        if !upstream_ok {
            return Err(release_stopped(
                cfg,
                format!(
                    "GitHub main {:?} does not contain closing point {g}",
                    gh_main
                ),
                format!("GitHub main disagrees with closing {g}"),
            ));
        }
        let msg = query_git(sys, git_dir, None, &["show", "-s", "--format=%B", &g])?;
        let trailer = parse_fork_commit_trailer(&msg)
            .map_err(|why| release_stopped(cfg, why.clone(), why))?;
        let f_ok = git_is_ancestor(sys, git_dir, survivor_main, &g)
            || trailer
                .as_deref()
                .is_some_and(|m| git_is_ancestor(sys, git_dir, m, survivor_main));
        if !f_ok {
            return Err(release_stopped(
                cfg,
                format!("closing point {g} is inconsistent with survivor main {survivor_main}"),
                format!("closing {g} disagrees with survivor main"),
            ));
        }
        if forge_public.as_deref() != Some(g.as_str()) {
            plan.forge_push_public = Some(g.clone());
        }
        if mirror_public.as_deref() != Some(g.as_str()) {
            plan.mirror_push_public = Some(g.clone());
        }
        if forge_rel.closing.as_deref() != Some(g.as_str()) {
            plan.forge_push_release.push(("closing".into(), g.clone()));
        }
        if mirror_rel.closing.as_deref() != Some(g.as_str()) {
            plan.mirror_push_release.push(("closing".into(), g.clone()));
        }
        if !git_is_ancestor(sys, git_dir, &g, survivor_main)
            && let Some(fork_commit) = trailer
        {
            let (tree, history) =
                validate_release_commit(sys, git_dir, &g, &fork_commit, survivor_main)
                    .map_err(|why| release_stopped(cfg, why.clone(), why))?;
            record.confirmed = Some(ConfirmedRelease {
                release_commit: g.clone(),
                fork_commit,
                tree,
                history: history.to_string(),
                extra: BTreeMap::new(),
            });
        } else if git_is_ancestor(sys, git_dir, &g, survivor_main) {
            record.baseline = Some(g.clone());
            record.initial_public.get_or_insert_with(|| g.clone());
            record.confirmed = None;
        }
        record.closed_at = None;
        record.extra.remove("closed_from");
        record.extra.insert("closing".into(), json!(g));
        plan.updated_record = Some(record);
        plan.target_public = Some(g);
        return Ok(plan);
    }

    // 4a. Provider already switched to GitHub (Updates 8 & 10): preserve an open step-3
    // baseline awaiting step 4 when tips agree at B, and otherwise reconcile to `closed` at `public`.
    if cfg.release_provider == ReleaseProvider::GitHub {
        let Some(p) = survivor_public.map(str::to_string) else {
            return Ok(plan);
        };
        if let Some(rp) = rebuilt_public
            && rp != p
        {
            return Err(release_stopped(
                cfg,
                format!("rebuilt public {rp} disagrees with survivor public {p}"),
                "diverged public branches under github provider".into(),
            ));
        }
        if let Some(u) = &gh_main
            && u != &p
            && !git_is_ancestor(sys, git_dir, &p, u)
        {
            return Err(release_stopped(
                cfg,
                format!("public {p} is not an ancestor of GitHub main {u}"),
                "public diverged from GitHub main".into(),
            ));
        }
        if forge_public.as_deref() != Some(p.as_str()) {
            plan.forge_push_public = Some(p.clone());
        }
        if mirror_public.as_deref() != Some(p.as_str()) {
            plan.mirror_push_public = Some(p.clone());
        }
        let open_step3_baseline = record.baseline.as_deref() == Some(p.as_str())
            && record.confirmed.is_none()
            && record.closed_at.is_none()
            && !record.extra.contains_key("closing")
            && !record.extra.contains_key("closed_from")
            && gh_main.as_deref() == Some(p.as_str())
            && git_is_ancestor(sys, git_dir, &p, survivor_main);
        if !open_step3_baseline {
            if record.closed_at.is_none() {
                record.closed_at = Some(commit_utc_stamp(sys, git_dir, &p));
            }
            record.extra.remove("closing");
            record.extra.insert("closed_from".into(), json!(p));
            plan.updated_record = Some(record);
        }
        plan.target_public = Some(p);
        return Ok(plan);
    }

    // 4b. Active `Forge` provider without intent markers (Updates 7, 10 & 11).
    let target: Option<String> = match (forge_public.as_deref(), mirror_public.as_deref()) {
        (Some(r), Some(p)) if r != p => {
            // Check interrupted §12.6 step 7 pair `(forge = R, second-host = P)` or `PrimaryLost` inverse.
            let (newer, older, mirror_needs) = if git_parents(sys, git_dir, r)
                .map(|ps| ps.first().map(String::as_str) == Some(p))
                .unwrap_or(false)
            {
                (r, p, true)
            } else if cfg.survivor == SurvivingHost::PrimaryLost
                && git_parents(sys, git_dir, p)
                    .map(|ps| ps.first().map(String::as_str) == Some(r))
                    .unwrap_or(false)
            {
                (p, r, false)
            } else {
                return Err(release_stopped(
                    cfg,
                    format!(
                        "forge public {r} and mirror public {p} diverged for {}",
                        cfg.repo
                    ),
                    format!("forge public {r} and mirror public {p} diverged"),
                ));
            };
            if gh_main.as_deref() != Some(newer)
                || git_is_ancestor(sys, git_dir, newer, survivor_main)
            {
                return Err(release_stopped(
                    cfg,
                    format!(
                        "unmatched public pair ({forge_public:?}, {mirror_public:?}) disagrees with GitHub main {gh_main:?}"
                    ),
                    "public branches disagree with GitHub main".into(),
                ));
            }
            let msg = query_git(sys, git_dir, None, &["show", "-s", "--format=%B", newer])?;
            let trailer = parse_fork_commit_trailer(&msg)
                .map_err(|why| release_stopped(cfg, why.clone(), why))?
                .ok_or_else(|| {
                    release_stopped(
                        cfg,
                        format!("release commit {newer} has no Fork-Commit trailer"),
                        format!("release commit {newer} lacks Fork-Commit"),
                    )
                })?;
            validate_release_commit(sys, git_dir, newer, &trailer, survivor_main)
                .map_err(|why| release_stopped(cfg, why.clone(), why))?;
            let _ = older;
            if mirror_needs {
                plan.mirror_push_public = Some(newer.to_string());
            } else {
                plan.forge_push_public = Some(newer.to_string());
            }
            Some(newer.to_string())
        }
        (None, Some(_)) if cfg.survivor == SurvivingHost::SecondHostLost => {
            return Err(release_stopped(
                cfg,
                format!(
                    "surviving forge lacks public branch while mirror holds it for {}",
                    cfg.repo
                ),
                "surviving host missing public".into(),
            ));
        }
        (Some(_), None) if cfg.survivor == SurvivingHost::PrimaryLost => {
            return Err(release_stopped(
                cfg,
                format!(
                    "surviving mirror lacks public branch while forge holds it for {}",
                    cfg.repo
                ),
                "surviving host missing public".into(),
            ));
        }
        (None, None) => {
            if !record_empty || gh_main.is_some() {
                return Err(release_stopped(
                    cfg,
                    format!(
                        "both forge and mirror lack public branch while upstream={gh_main:?} / release record exists for {}",
                        cfg.repo
                    ),
                    "missing public branch on both hosts".into(),
                ));
            }
            None
        }
        (Some(_), _) | (_, Some(_)) => {
            let s = survivor_public.expect("one public side is Some");
            match gh_main.as_deref() {
                None => Some(s.to_string()),
                Some(u) if u == s => Some(s.to_string()),
                Some(u) => {
                    let is_next_release = git_parents(sys, git_dir, u)
                        .map(|ps| ps.first().map(String::as_str) == Some(s))
                        .unwrap_or(false)
                        && !git_is_ancestor(sys, git_dir, u, survivor_main);
                    if !is_next_release {
                        return Err(release_stopped(
                            cfg,
                            format!(
                                "public {s} disagrees with GitHub main {u} for {} without first-parent release",
                                cfg.repo
                            ),
                            format!("public {s} disagrees with GitHub main {u}"),
                        ));
                    }
                    Some(u.to_string())
                }
            }
        }
    };

    let Some(g) = target else {
        return Ok(plan);
    };

    if forge_public.as_deref() != Some(g.as_str()) {
        plan.forge_push_public = Some(g.clone());
    }
    if mirror_public.as_deref() != Some(g.as_str()) {
        plan.mirror_push_public = Some(g.clone());
    }

    // Update 7: `is_ancestor(public, F)` distinguishes a baseline (even with an older cut-over
    // `Fork-Commit` trailer!) from a confirmed release of the current cut-over.
    let is_baseline_in_main = git_is_ancestor(sys, git_dir, &g, survivor_main);
    let mut need_record_write = false;
    if is_baseline_in_main {
        if let Some(u) = &gh_main
            && u != &g
        {
            return Err(release_stopped(
                cfg,
                format!("baseline {g} is not equal to GitHub main {u}"),
                format!("GitHub main {u} diverges from baseline {g}"),
            ));
        }
        if record.baseline.as_deref() != Some(g.as_str())
            || record.confirmed.is_some()
            || record.extra.contains_key("pending")
        {
            record.baseline = Some(g.clone());
            record.initial_public.get_or_insert_with(|| g.clone());
            record.confirmed = None;
            record.extra.remove("pending");
            need_record_write = true;
        }
    } else {
        let msg = query_git(sys, git_dir, None, &["show", "-s", "--format=%B", &g])?;
        let trailer = parse_fork_commit_trailer(&msg)
            .map_err(|why| release_stopped(cfg, why.clone(), why))?
            .ok_or_else(|| {
                release_stopped(
                    cfg,
                    format!("public target {g} is not in main and has no Fork-Commit trailer"),
                    format!("public target {g} has no Fork-Commit trailer"),
                )
            })?;
        let (tree, history) = validate_release_commit(sys, git_dir, &g, &trailer, survivor_main)
            .map_err(|why| release_stopped(cfg, why.clone(), why))?;
        if let Some(prev) = &record.confirmed
            && prev.release_commit != g
            && !git_is_ancestor(sys, git_dir, &prev.release_commit, &g)
        {
            return Err(release_stopped(
                cfg,
                format!(
                    "recorded release {} is not an ancestor of GitHub main {g}",
                    prev.release_commit
                ),
                format!(
                    "recorded release {} disagrees with GitHub main {g}",
                    prev.release_commit
                ),
            ));
        }
        let need_conf = record
            .confirmed
            .as_ref()
            .is_none_or(|c| c.release_commit != g || c.fork_commit != trailer || c.tree != tree);
        if need_conf {
            record.confirmed = Some(ConfirmedRelease {
                release_commit: g.clone(),
                fork_commit: trailer,
                tree,
                history: history.to_string(),
                extra: BTreeMap::new(),
            });
            need_record_write = true;
        }
    }

    if need_record_write {
        plan.updated_record = Some(record);
    }
    plan.target_public = Some(g);
    Ok(plan)
}

async fn apply_release_plan(
    sys: &dyn System,
    bus: &Bus,
    git_dir: &Path,
    cfg: &ReconcileRepoConfig<'_>,
    plan: &ReleasePlan,
) -> Result<Option<String>> {
    // 1. Seed/reseed intent refs BEFORE mutating either `public` branch (Update 11).
    for (rel, sha) in &plan.forge_push_release {
        run_git(
            sys,
            git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &[
                "push",
                "--force",
                cfg.forge_git_url,
                &format!("{sha}:refs/release/{rel}"),
            ],
        )?;
    }
    for (rel, sha) in &plan.mirror_push_release {
        run_git(
            sys,
            git_dir,
            None,
            &[
                "push",
                "--force",
                cfg.mirror_url,
                &format!("{sha}:refs/release/{rel}"),
            ],
        )?;
    }
    // 2. Move/reseed `public` with compare-and-swap `--force-with-lease`.
    if let Some(sha) = &plan.forge_push_public {
        let lease_arg = plan.forge_expected_public.as_deref().map_or_else(
            || "--force-with-lease=refs/heads/public:".to_string(),
            |old| format!("--force-with-lease=refs/heads/public:{old}"),
        );
        run_git(
            sys,
            git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &[
                "push",
                &lease_arg,
                cfg.forge_git_url,
                &format!("{sha}:refs/heads/public"),
            ],
        )?;
    }
    if let Some(sha) = &plan.mirror_push_public {
        let lease_arg = plan.mirror_expected_public.as_deref().map_or_else(
            || "--force-with-lease=refs/heads/public:".to_string(),
            |old| format!("--force-with-lease=refs/heads/public:{old}"),
        );
        run_git(
            sys,
            git_dir,
            None,
            &[
                "push",
                &lease_arg,
                cfg.mirror_url,
                &format!("{sha}:refs/heads/public"),
            ],
        )?;
    }
    // 3. Persist intermediate record (retaining `pending` across marker deletion).
    let mut current_rev = plan.rev;
    if let Some(rec) = &plan.updated_record {
        let bytes = serde_json::to_vec(rec)
            .map_err(|e| other(format!("serializing {}: {e}", plan.rel_key)))?;
        current_rev = bus.build_update(&plan.rel_key, &bytes, current_rev).await?;
    }
    // 4. Delete retired intent/closed markers on both hosts.
    for rel in &plan.forge_delete_release {
        run_git(
            sys,
            git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &["push", cfg.forge_git_url, &format!(":refs/release/{rel}")],
        )?;
    }
    for rel in &plan.mirror_delete_release {
        run_git(
            sys,
            git_dir,
            None,
            &["push", cfg.mirror_url, &format!(":refs/release/{rel}")],
        )?;
    }
    // 5. Clear `pending` ONLY AFTER backup/forge release markers are deleted (Update 11).
    if let Some(rec) = &plan.post_delete_record {
        let bytes = serde_json::to_vec(rec)
            .map_err(|e| other(format!("serializing {}: {e}", plan.rel_key)))?;
        bus.build_update(&plan.rel_key, &bytes, current_rev).await?;
    }
    Ok(plan.target_public.clone())
}

fn protection_state_key(repo: &str) -> String {
    format!("forge.protection.{}", repo_key(repo))
}

fn sanitize_protection_for_create(mut v: Value, main_branch: &str) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("created_at");
        obj.remove("updated_at");
        let empty_or_missing = |key: &str, obj: &serde_json::Map<String, Value>| {
            obj.get(key)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        };
        if empty_or_missing("rule_name", obj) {
            obj.insert("rule_name".into(), json!(main_branch));
        }
        if empty_or_missing("branch_name", obj) {
            obj.insert("branch_name".into(), json!(main_branch));
        }
    }
    v
}

async fn find_main_protection(
    http: &dyn Http,
    owner: &str,
    repo: &str,
    main_branch: &str,
    admin_token: &str,
) -> Result<Option<(String, Value)>> {
    let base = format!("/repos/{owner}/{repo}/branch_protections");
    let direct_path = format!("{base}/{main_branch}");
    let direct = http
        .send(Req::get(&direct_path, admin_token))
        .await
        .map_err(|e| other(format!("GET {direct_path}: {e}")))?;
    if direct.ok() {
        let v = direct
            .json()
            .ok_or_else(|| other(format!("GET {direct_path}: invalid JSON")))?;
        let name = v["rule_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(main_branch)
            .to_string();
        return Ok(Some((name, v)));
    }
    if direct.status != 404 {
        return Err(other(format!(
            "GET {direct_path}: the forge answered {}",
            direct.status
        )));
    }
    let list = http
        .send(Req::get(&base, admin_token))
        .await
        .map_err(|e| other(format!("GET {base}: {e}")))?;
    if list.status == 404 {
        return Ok(None);
    }
    if !list.ok() {
        return Err(other(format!(
            "GET {base}: the forge answered {}",
            list.status
        )));
    }
    let Some(arr) = list.json().and_then(|v| v.as_array().cloned()) else {
        return Ok(None);
    };
    for v in arr {
        let matches_branch = v["branch_name"].as_str() == Some(main_branch)
            || v["rule_name"].as_str() == Some(main_branch);
        if matches_branch {
            let name = v["rule_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(main_branch)
                .to_string();
            return Ok(Some((name, v)));
        }
    }
    Ok(None)
}

fn verify_protection_fields(saved: &Value, actual: &Value) -> std::result::Result<(), String> {
    let Some(saved_obj) = saved.as_object() else {
        return Err("saved protection policy is not a JSON object".to_string());
    };
    let Some(actual_obj) = actual.as_object() else {
        return Err("forge protection response is not a JSON object".to_string());
    };
    for (k, sv) in saved_obj {
        if matches!(k.as_str(), "created_at" | "updated_at") {
            continue;
        }
        match actual_obj.get(k) {
            Some(av) if av == sv => {}
            Some(av) => {
                return Err(format!("field {k} mismatch: expected {sv}, got {av}"));
            }
            None => {
                return Err(format!("field {k} missing from forge response"));
            }
        }
    }
    Ok(())
}

fn protection_fields_match(saved: &Value, actual: &Value) -> bool {
    verify_protection_fields(saved, actual).is_ok()
}

fn forge_bare_repo_dir(
    sys: &dyn System,
    data_dir: &Path,
    owner: &str,
    repo: &str,
) -> Option<std::path::PathBuf> {
    let data_str = data_dir.display().to_string();
    let trimmed = std::path::PathBuf::from(data_str.trim_end_matches('/'));
    let ini_path = trimmed.join("custom/conf/app.ini");
    let root = sys
        .read_to_string(&ini_path)
        .ok()
        .and_then(|text| {
            Ini::parse(&text)
                .get("repository", "ROOT")
                .map(str::to_string)
        })
        .map(|r| {
            let p = std::path::PathBuf::from(r);
            if p.is_absolute() { p } else { trimmed.join(p) }
        })
        .unwrap_or_else(|| trimmed.join("repos"));
    for (o, r) in [
        (owner.to_ascii_lowercase(), repo.to_ascii_lowercase()),
        (owner.to_string(), repo.to_string()),
    ] {
        let candidate = root.join(o).join(format!("{r}.git"));
        if sys.exists(&candidate) {
            return Some(candidate);
        }
    }
    None
}

async fn repo_is_archived(http: &dyn Http, cfg: &ReconcileRepoConfig<'_>) -> Result<bool> {
    let path = format!("/repos/{}/{}", cfg.owner, cfg.repo);
    let r = http
        .send(Req::get(&path, cfg.admin_token))
        .await
        .map_err(|e| other(format!("GET {path}: {e}")))?;
    if !r.ok() {
        return Err(other(format!(
            "GET {path}: the forge answered {}",
            r.status
        )));
    }
    Ok(r.json().and_then(|v| v["archived"].as_bool()) == Some(true))
}

async fn ensure_repo_unarchived(http: &dyn Http, cfg: &ReconcileRepoConfig<'_>) -> Result<()> {
    if repo_is_archived(http, cfg).await? {
        let path = format!("/repos/{}/{}", cfg.owner, cfg.repo);
        let body = json!({ "archived": false }).to_string();
        let patch = http
            .send(Req::with("PATCH", &path, cfg.admin_token, &body))
            .await
            .map_err(|e| other(format!("PATCH {path}: {e}")))?;
        if !patch.ok() {
            return Err(other(format!(
                "PATCH {path} to clear restore archive fence: the forge answered {}",
                patch.status
            )));
        }
        if patch.json().and_then(|v| v["archived"].as_bool()) != Some(false) {
            return Err(other(format!(
                "PATCH {path} did not clear repository archived restore fence"
            )));
        }
    }
    Ok(())
}

async fn restore_saved_protection(
    _sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    cfg: &ReconcileRepoConfig<'_>,
) -> Result<()> {
    let prot_key = protection_state_key(cfg.repo);
    let Some(entry) = bus.state_get(&prot_key).await? else {
        return Ok(());
    };
    let stored: Value = serde_json::from_str(&entry.value)
        .map_err(|e| other(format!("unreadable HGL_STATE/{prot_key}: {e}")))?;
    let saved_raw = stored.get("api").cloned().unwrap_or(stored);
    let saved = sanitize_protection_for_create(saved_raw, cfg.main_branch);
    let rule_name = saved["rule_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg.main_branch);

    let base = format!("/repos/{}/{}/branch_protections", cfg.owner, cfg.repo);
    let rule_path = format!("{base}/{rule_name}");
    let saved_body = saved.to_string();

    let check = http
        .send(Req::get(&rule_path, cfg.admin_token))
        .await
        .map_err(|e| other(format!("GET {rule_path}: {e}")))?;
    let current = if check.status == 404 {
        let post = http
            .send(Req::with("POST", &base, cfg.admin_token, &saved_body))
            .await
            .map_err(|e| other(format!("POST {base}: {e}")))?;
        if !post.ok() {
            return Err(other(format!(
                "POST {base}: the forge answered {} restoring branch protection",
                post.status
            )));
        }
        post.json().unwrap_or(Value::Null)
    } else if check.ok() {
        check.json().unwrap_or(Value::Null)
    } else {
        return Err(other(format!(
            "GET {rule_path}: the forge answered {}",
            check.status
        )));
    };

    let final_state = if protection_fields_match(&saved, &current) {
        current
    } else {
        let patch = http
            .send(Req::with("PATCH", &rule_path, cfg.admin_token, &saved_body))
            .await
            .map_err(|e| other(format!("PATCH {rule_path}: {e}")))?;
        if !patch.ok() {
            return Err(other(format!(
                "PATCH {rule_path}: the forge answered {} restoring branch protection",
                patch.status
            )));
        }
        let verify = http
            .send(Req::get(&rule_path, cfg.admin_token))
            .await
            .map_err(|e| other(format!("GET {rule_path}: {e}")))?;
        if !verify.ok() {
            return Err(other(format!(
                "GET {rule_path} after PATCH: the forge answered {}",
                verify.status
            )));
        }
        verify.json().unwrap_or(Value::Null)
    };

    if let Err(mismatch) = verify_protection_fields(&saved, &final_state) {
        return Err(other(format!(
            "restored branch protection {rule_path} does not match saved policy: {mismatch}"
        )));
    }
    bus.state_del(&prot_key).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn reset_forge_main_to_target(
    sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    lease: &ForgeLease,
    git_dir: &Path,
    cfg: &ReconcileRepoConfig<'_>,
    forge_main: Option<&str>,
    target_main: &str,
) -> std::result::Result<(), ReconcileError> {
    restore_saved_protection(sys, bus, http, cfg).await?;
    if forge_main == Some(target_main) {
        return Ok(());
    }
    let fast_forward = match forge_main {
        None => true,
        Some(f) => git_is_ancestor(sys, git_dir, f, target_main),
    };
    lease.confirm("reset forge main").await?;
    let spec = format!("{target_main}:refs/heads/{}", cfg.main_branch);
    if fast_forward {
        run_git(
            sys,
            git_dir,
            Some((cfg.lander_user, cfg.lander_token)),
            &["push", cfg.forge_git_url, &spec],
        )?;
        return Ok(());
    }

    let existing =
        find_main_protection(http, cfg.owner, cfg.repo, cfg.main_branch, cfg.admin_token).await?;
    if let Some((rule_name, _rule_val)) = &existing {
        let Some(bare_repo) = cfg
            .data_dir
            .and_then(|d| forge_bare_repo_dir(sys, d, cfg.owner, cfg.repo))
        else {
            return Err(release_stopped(
                cfg,
                format!(
                    "cannot roll back protected {} main without dropping protection rule {rule_name}",
                    cfg.repo
                ),
                "protected non-fast-forward rollback requires forge repository path".into(),
            ));
        };
        // Keep the branch protection rule (`enable_push_whitelist`, `merge_whitelist`,
        // `apply_to_admins`, approvals, checks) 100% intact and uninterrupted across rollback by
        // fetching `target_main` into the local bare forge repo and CAS-updating `refs/heads/main`.
        lease.confirm("rollback protected forge main").await?;
        let target_ref = format!("refs/heads/{}", cfg.main_branch);
        run_git(
            sys,
            &bare_repo,
            None,
            &[
                "fetch",
                "--no-tags",
                &git_dir.display().to_string(),
                target_main,
            ],
        )?;
        match forge_main {
            Some(expected_old) => run_git(
                sys,
                &bare_repo,
                None,
                &["update-ref", &target_ref, target_main, expected_old],
            )?,
            None => run_git(
                sys,
                &bare_repo,
                None,
                &["update-ref", &target_ref, target_main],
            )?,
        };
        return Ok(());
    }

    run_git(
        sys,
        git_dir,
        Some((cfg.lander_user, cfg.lander_token)),
        &["push", "--force", cfg.forge_git_url, &spec],
    )?;
    Ok(())
}

fn commit_utc_stamp(sys: &dyn System, git_dir: &Path, sha: &str) -> String {
    if let Ok(out) = query_git(sys, git_dir, None, &["show", "-s", "--format=%ct", sha])
        && let Ok(secs) = out.trim().parse::<i64>()
        && let Some(dt) = DateTime::from_timestamp(secs, 0)
    {
        return dt.format("%Y%m%dT%H%M%SZ").to_string();
    }
    Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

fn landed_log_has(log: &str, repo: &str, pr: u64, merge_sha: &str) -> bool {
    let pr_tag = format!("#{pr}");
    log.lines().any(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        cols.len() >= 4 && cols[1] == repo && cols[2] == pr_tag && cols[3] == merge_sha
    })
}

fn landed_log_pr_for_merge(log: &str, repo: &str, merge_sha: &str) -> Option<u64> {
    log.lines().rev().find_map(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 && cols[1] == repo && cols[3] == merge_sha {
            cols[2].strip_prefix('#')?.parse::<u64>().ok()
        } else {
            None
        }
    })
}

async fn append_landed_log_once(
    bus: &Bus,
    repo: &str,
    pr: u64,
    merge_sha: &str,
    line: &str,
) -> Result<()> {
    for _ in 0..8 {
        match bus.state_get("landed.log").await? {
            Some(entry) => {
                if landed_log_has(&entry.value, repo, pr, merge_sha)
                    || landed_log_pr_for_merge(&entry.value, repo, merge_sha).is_some()
                {
                    return Ok(());
                }
                let mut next = entry.value.clone();
                if !next.is_empty() && !next.ends_with('\n') {
                    next.push('\n');
                }
                next.push_str(line);
                next.push('\n');
                match bus.state_update("landed.log", &next, entry.revision).await {
                    Ok(_) => return Ok(()),
                    Err(hgl_ai_bus::BusError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            None => {
                let mut next = line.to_string();
                next.push('\n');
                match bus.state_create("landed.log", &next).await {
                    Ok(_) => return Ok(()),
                    Err(hgl_ai_bus::BusError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Err(other("conflict updating HGL_STATE/landed.log"))
}

fn match_merged_pr_for_head<'a>(
    change: &str,
    actual_merge: &str,
    head_sha: &str,
    open_prs: &'a [ForgePull],
    closed_prs: &'a [ForgePull],
) -> Option<&'a ForgePull> {
    let rec_branch = recovered_branch(change).ok();
    let merged = closed_prs
        .iter()
        .chain(open_prs.iter())
        .filter(|p| p.merged);
    if let Some(p) = merged
        .clone()
        .find(|p| p.merge_commit_sha.as_deref() == Some(actual_merge))
    {
        return Some(p);
    }
    if let Some(rb) = rec_branch.as_deref()
        && let Some(p) = merged.clone().find(|p| p.head_ref == rb)
    {
        return Some(p);
    }
    let staged_pr = parse_pr_from_change(change);
    merged
        .clone()
        .find(|p| p.head_sha == head_sha && Some(p.number) != staged_pr)
        .or_else(|| {
            merged
                .clone()
                .find(|p| p.head_sha == head_sha && Some(p.number) == staged_pr)
        })
}

async fn resolve_landed_pr_for_merge(
    bus: &Bus,
    repo: &str,
    change: &str,
    actual_merge: &str,
    head_sha: &str,
    open_prs: &[ForgePull],
    closed_prs: &[ForgePull],
) -> Result<Option<u64>> {
    if let Some(entry) = bus.state_get("landed.log").await?
        && let Some(pr) = landed_log_pr_for_merge(&entry.value, repo, actual_merge)
    {
        return Ok(Some(pr));
    }
    if let Some(m) = bus
        .history_find(STREAM_NOTES, "hgl.notes.>", DateTime::UNIX_EPOCH, |m| {
            let Ok(n) = serde_json::from_slice::<Note>(&m.payload) else {
                return false;
            };
            n.kind == Kind::Landed
                && n.repo.as_deref() == Some(repo)
                && n.base.as_deref() == Some(actual_merge)
                && (n.pr.is_some() || n.issue > 0)
        })
        .await?
        && let Ok(n) = serde_json::from_slice::<Note>(&m.payload)
    {
        return Ok(n.pr.or((n.issue > 0).then_some(n.issue)));
    }
    if let Some(p) = match_merged_pr_for_head(change, actual_merge, head_sha, open_prs, closed_prs)
    {
        return Ok(Some(p.number));
    }
    Ok(parse_pr_from_change(change))
}

#[allow(clippy::too_many_arguments)]
async fn ensure_landing_acked(
    sys: &dyn System,
    bus: &Bus,
    git_dir: &Path,
    cfg: &ReconcileRepoConfig<'_>,
    change: &str,
    merge_sha: &str,
    explicit_pr: Option<u64>,
    open_prs: &[ForgePull],
    closed_prs: &[ForgePull],
) -> Result<()> {
    let Some(pr) = explicit_pr.or_else(|| parse_pr_from_change(change)) else {
        return Ok(());
    };
    let stamp = commit_utc_stamp(sys, git_dir, merge_sha);
    let line = format!("{stamp} {} #{pr} {merge_sha}", cfg.repo);
    append_landed_log_once(bus, cfg.repo, pr, merge_sha, &line).await?;

    let rk = repo_key(cfg.repo);
    let mut landing_val: Option<Value> = None;
    for key in [
        format!("landing.{}.{pr}", cfg.repo),
        format!("landing.{rk}.{pr}"),
    ] {
        if let Some(entry) = bus.state_get(&key).await?
            && let Ok(v) = serde_json::from_str::<Value>(&entry.value)
        {
            landing_val = Some(v);
            break;
        }
    }

    let already_noted = bus
        .history_find(STREAM_NOTES, "hgl.notes.>", DateTime::UNIX_EPOCH, |m| {
            let Ok(n) = serde_json::from_slice::<Note>(&m.payload) else {
                return false;
            };
            n.kind == Kind::Landed
                && n.repo.as_deref() == Some(cfg.repo)
                && n.base.as_deref() == Some(merge_sha)
        })
        .await?
        .is_some();
    if already_noted {
        return Ok(());
    }

    let parents = git_parents(sys, git_dir, merge_sha).unwrap_or_default();
    let pr_meta = open_prs
        .iter()
        .chain(closed_prs.iter())
        .find(|p| p.number == pr);
    let head = landing_val
        .as_ref()
        .and_then(|v| v.get("head").and_then(Value::as_str))
        .filter(|h| check_head(h).is_ok())
        .map(str::to_string)
        .or_else(|| parents.get(1).filter(|h| check_head(h).is_ok()).cloned())
        .or_else(|| {
            pr_meta
                .map(|p| p.head_sha.as_str())
                .filter(|h| check_head(h).is_ok())
                .map(str::to_string)
        })
        .unwrap_or_else(|| merge_sha.to_string());
    let branch = landing_val
        .as_ref()
        .and_then(|v| v.get("branch").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| pr_meta.map(|p| p.head_ref.clone()))
        .filter(|b| !b.is_empty() && check_branch(b).is_ok());
    let task = landing_val
        .as_ref()
        .and_then(|v| v.get("task").and_then(Value::as_u64))
        .filter(|&n| n > 0)
        .unwrap_or(pr);
    let created_at = landing_val
        .as_ref()
        .and_then(|v| v.get("notes_at").and_then(Value::as_str))
        .filter(|s| hgl_ai_proto::check_stamp(s).is_ok())
        .map(str::to_string)
        .unwrap_or(stamp);
    let body = landing_val
        .as_ref()
        .and_then(|v| v.get("landed_body").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "Landed {} #{pr} ({merge_sha}) during post-restore reconcile.",
                cfg.repo
            )
        });

    let default_controller = hgl_ai_config::Github::default().controller;
    let sender_name = cfg
        .controller_seat
        .filter(|s| Seat::new((*s).to_string()).is_ok())
        .map(str::to_string)
        .or_else(|| {
            landing_val
                .as_ref()
                .and_then(|v| {
                    v.get("sender")
                        .or_else(|| {
                            v.get("by")
                                .filter(|b| b.as_str() != Some(default_controller.as_str()))
                        })
                        .and_then(Value::as_str)
                })
                .filter(|s| Seat::new((*s).to_string()).is_ok())
                .map(str::to_string)
        })
        .unwrap_or(default_controller);
    let sender = Seat::new(sender_name).map_err(|e| other(e.to_string()))?;
    let mut n = Note::new(sender, Seat::broadcast(), Kind::Landed, body);
    n.created_at = created_at;
    n.repo = Some(cfg.repo.to_string());
    n.issue = task;
    n.pr = Some(pr);
    n.base = Some(merge_sha.to_string());
    if check_head(&head).is_ok() {
        n.head = Some(head);
    }
    n.branch = branch;
    n.validate().map_err(|e| other(e.to_string()))?;
    bus.send(&n).await?;
    Ok(())
}

/// Run the FORGE-15 post-restore reconcile pass for one repository.
///
/// Acquires the repository landing lock, keeps the reconcile fence (and disk restore marker)
/// active until clean completion, confirms the lease before every mutating step, raises/checks
/// issue numbering BEFORE opening anything, reconciles `main` (temporarily lifting branch
/// protection across force-pushes), verifies recorded landings, closes open PRs whose head is in
/// `main`, resumes acknowledgement idempotently before retiring staged refs, reconciles `public`
/// and the release record, takes up staged `refs/landing/*` refs (reconstructing open PR branches,
/// retiring closed unmerged `recovered/` branches, recovering orphans as `recovered/<change>`),
/// and lists missing hub-recorded items for the controller.
pub async fn reconcile_repo(
    sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    numbering: &dyn NumberingProvider,
    cfg: &ReconcileRepoConfig<'_>,
) -> std::result::Result<ReconcileReport, ReconcileError> {
    let lease = ForgeLease::acquire(bus, cfg.repo, "forge-reconcile").await?;
    let res = reconcile_with_lease(sys, bus, http, &lease, numbering, cfg).await;
    if let Err(ReconcileError::Stopped { reason, .. }) = &res {
        let _ = set_reconcile_fence(bus, cfg.repo, reason).await;
    }
    lease.release().await;
    res
}

async fn reconcile_with_lease(
    sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    lease: &ForgeLease,
    numbering: &dyn NumberingProvider,
    cfg: &ReconcileRepoConfig<'_>,
) -> std::result::Result<ReconcileReport, ReconcileError> {
    lease.confirm("set reconcile fence").await?;
    if staging::reconcile_fence(bus, cfg.repo).await?.is_none() {
        set_reconcile_fence(bus, cfg.repo, "reconcile in progress").await?;
    }
    let ra_key = restore_archive_key(cfg.repo);
    if let Some(dir) = cfg.data_dir
        && restore_marker_archived_by_restore(sys, dir, cfg.repo)?
    {
        bus.state_put(&ra_key, "1").await?;
        clear_restore_archive_marker(sys, dir, cfg.repo)?;
    }
    if let Some(entry) = bus.state_get(&ra_key).await? {
        if entry.value.trim() == "attempted" {
            if repo_is_archived(http, cfg).await? {
                return Err(ReconcileError::Stopped {
                    reason: format!(
                        "prior restore-unarchive attempt on {} had an ambiguous outcome and repository is now archived",
                        cfg.repo
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): prior restore-unarchive attempt on {} needs operator confirmation while archived",
                        cfg.repo, cfg.repo
                    )],
                });
            }
            bus.state_del(&ra_key).await?;
        } else if !repo_is_archived(http, cfg).await? {
            bus.state_del(&ra_key).await?;
        } else {
            // Persist `"attempted"` BEFORE the API mutation so any crash/retry never replays unarchive
            // over a subsequent independent operator archive.
            bus.state_put(&ra_key, "attempted").await?;
            ensure_repo_unarchived(http, cfg).await?;
            bus.state_del(&ra_key).await?;
        }
    }
    reconcile_locked(sys, bus, http, lease, numbering, cfg).await
}

fn push_create_only_branch(
    sys: &dyn System,
    git_dir: &Path,
    cfg: &ReconcileRepoConfig<'_>,
    branch: &str,
    sha: &str,
) -> Result<()> {
    let absent_lease = format!("--force-with-lease=refs/heads/{branch}:");
    run_git(
        sys,
        git_dir,
        Some((cfg.lander_user, cfg.lander_token)),
        &[
            "push",
            &absent_lease,
            cfg.forge_git_url,
            &format!("{sha}:refs/heads/{branch}"),
        ],
    )?;
    Ok(())
}

async fn reconcile_locked(
    sys: &dyn System,
    bus: &Bus,
    http: &dyn Http,
    lease: &ForgeLease,
    numbering: &dyn NumberingProvider,
    cfg: &ReconcileRepoConfig<'_>,
) -> std::result::Result<ReconcileReport, ReconcileError> {
    // Restore any interrupted branch protection snapshot FIRST, before numbering/fetch/public checks,
    // so an aborted prior rollback never leaves main unprotected across an early stop.
    lease.confirm("restore saved branch protection").await?;
    restore_saved_protection(sys, bus, http, cfg).await?;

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
    lease.confirm("ensure numbering floor").await?;
    bump_max_number(bus, cfg.repo, max_recorded).await?;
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

    // Fetch BOTH second host mirror (`main`, `refs/landing/*`, `refs/release/*`) and forge refs.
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
            "+refs/release/*:refs/remotes/mirror-release/*",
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
            "+refs/release/*:refs/remotes/forge-release/*",
        ],
    )?;

    let mirror_main_ref = format!("refs/remotes/mirror/{}", cfg.main_branch);
    let forge_main_ref = format!("refs/remotes/forge/{}", cfg.main_branch);
    let mirror_main_opt = git_ref_sha(sys, &git_dir, &mirror_main_ref);
    let forge_main_opt = git_ref_sha(sys, &git_dir, &forge_main_ref);
    let mirror_main = match cfg.survivor {
        SurvivingHost::PrimaryLost => {
            mirror_main_opt
                .clone()
                .ok_or_else(|| ReconcileError::Stopped {
                    reason: format!(
                        "second host mirror has no {} branch for {}",
                        cfg.main_branch, cfg.repo
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): second host mirror lacks {}",
                        cfg.repo, cfg.main_branch
                    )],
                })?
        }
        SurvivingHost::SecondHostLost => {
            forge_main_opt
                .clone()
                .ok_or_else(|| ReconcileError::Stopped {
                    reason: format!(
                        "surviving primary forge has no {} branch for {}",
                        cfg.main_branch, cfg.repo
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): surviving forge lacks {}",
                        cfg.repo, cfg.main_branch
                    )],
                })?
        }
    };

    // Pre-validate ALL release/public state and intents (`cutover`, `closing`, `closed`, and
    // baseline/confirmed pairs) across BOTH hosts BEFORE any write to `main`, `public`, or
    // `refs/release/*`.
    let release_plan =
        plan_public_and_release_reconcile(sys, bus, &git_dir, cfg, &mirror_main).await?;

    let operator_archived = repo_is_archived(http, cfg).await?;
    let check_operator_archive = |action: &str| -> std::result::Result<(), ReconcileError> {
        if operator_archived {
            return Err(ReconcileError::Stopped {
                reason: format!(
                    "repository {}/{} is archived by operator; refusing to {action}",
                    cfg.owner, cfg.repo
                ),
                controller_lines: vec![format!(
                    "reconcile stopped ({}): operator archive prevented {action}",
                    cfg.repo
                )],
            });
        }
        Ok(())
    };

    // 1. Align rebuilt host `main` to survivor `main` (keeping lander protection live during rollback).
    match cfg.survivor {
        SurvivingHost::PrimaryLost => {
            if forge_main_opt.as_deref() != Some(mirror_main.as_str()) {
                check_operator_archive("update main branch")?;
            }
            reset_forge_main_to_target(
                sys,
                bus,
                http,
                lease,
                &git_dir,
                cfg,
                forge_main_opt.as_deref(),
                &mirror_main,
            )
            .await?;
        }
        SurvivingHost::SecondHostLost => {
            if mirror_main_opt.as_deref() != Some(mirror_main.as_str()) {
                lease.confirm("reseed rebuilt mirror main").await?;
                run_git(
                    sys,
                    &git_dir,
                    None,
                    &[
                        "push",
                        "--force",
                        cfg.mirror_url,
                        &format!("{mirror_main}:refs/heads/{}", cfg.main_branch),
                    ],
                )?;
            }
        }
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

    // 3. Close any open PR on the forge whose head is in `main`, resume ack, and delete staged ref.
    let mut open_prs = paginate_pulls(http, cfg.owner, cfg.repo, "open", cfg.admin_token).await?;
    let closed_prs = paginate_pulls(http, cfg.owner, cfg.repo, "closed", cfg.admin_token).await?;
    let mut closed_landed_prs = Vec::new();
    let mut deleted_staged_refs = BTreeSet::new();

    for pr in &open_prs {
        if git_is_ancestor(sys, &git_dir, &pr.head_sha, &mirror_main) {
            check_operator_archive(&format!("mark landed PR #{}", pr.number))?;
            let merge_sha = find_merge_for_head(sys, &git_dir, &pr.head_sha, &mirror_main)?;
            lease.confirm("close landed PR").await?;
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
            for (change, staged_merge) in &staged_refs {
                if parse_pr_from_change(change) == Some(pr.number) {
                    let ack_merge = if git_is_ancestor(sys, &git_dir, staged_merge, &mirror_main) {
                        staged_merge.as_str()
                    } else {
                        merge_sha.as_str()
                    };
                    lease.confirm("ack landed PR").await?;
                    ensure_landing_acked(
                        sys,
                        bus,
                        &git_dir,
                        cfg,
                        change,
                        ack_merge,
                        Some(pr.number),
                        &open_prs,
                        &closed_prs,
                    )
                    .await?;
                    lease.confirm("delete closed PR staged ref").await?;
                    delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
                    deleted_staged_refs.insert(change.clone());
                }
            }
        }
    }
    open_prs.retain(|p| !closed_landed_prs.contains(&p.number));

    // 4. Apply the pre-validated `public`, release intent, and `release-back.<repo>` plan.
    if release_plan.touches_forge() {
        check_operator_archive("update public/release refs")?;
    }
    lease.confirm("reconcile public").await?;
    let public_sha = apply_release_plan(sys, bus, &git_dir, cfg, &release_plan).await?;

    // 5. Take up every `refs/landing/*` on the second host.
    let mut kept_staged_refs = Vec::new();
    let mut recovered_prs = Vec::new();
    let mut controller_lines = Vec::new();

    for (change, merge_sha) in &staged_refs {
        if deleted_staged_refs.contains(change) {
            continue;
        }
        let parents = git_parents(sys, &git_dir, merge_sha)?;
        if git_is_ancestor(sys, &git_dir, merge_sha, &mirror_main) {
            let head_hint = parents.get(1).map(String::as_str).unwrap_or("");
            let landed_pr = resolve_landed_pr_for_merge(
                bus,
                cfg.repo,
                change,
                merge_sha,
                head_hint,
                &open_prs,
                &closed_prs,
            )
            .await?;
            lease.confirm("ack landed staged ref").await?;
            ensure_landing_acked(
                sys,
                bus,
                &git_dir,
                cfg,
                change,
                merge_sha,
                landed_pr,
                &open_prs,
                &closed_prs,
            )
            .await?;
            lease.confirm("delete landed staged ref").await?;
            delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
            deleted_staged_refs.insert(change.clone());
            continue;
        }
        if parents.len() >= 2 && git_is_ancestor(sys, &git_dir, &parents[1], &mirror_main) {
            // The change's head already landed on main (for example via a recovered PR).
            let actual_merge = find_merge_for_head(sys, &git_dir, &parents[1], &mirror_main)?;
            let landed_pr = resolve_landed_pr_for_merge(
                bus,
                cfg.repo,
                change,
                &actual_merge,
                &parents[1],
                &open_prs,
                &closed_prs,
            )
            .await?;
            lease.confirm("ack landed head staged ref").await?;
            ensure_landing_acked(
                sys,
                bus,
                &git_dir,
                cfg,
                change,
                &actual_merge,
                landed_pr,
                &open_prs,
                &closed_prs,
            )
            .await?;
            lease.confirm("delete landed head staged ref").await?;
            delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
            deleted_staged_refs.insert(change.clone());
            continue;
        }
        let staged_pr = parse_pr_from_change(change);
        if let Some(pr_num) = staged_pr {
            if let Some(open_pr) = open_prs.iter().find(|p| p.number == pr_num) {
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
                let staged_head = &parents[1];
                let expected_full = format!("{}/{}", cfg.owner, cfg.repo);
                let label_owner = open_pr.head_label.split_once(':').map(|(owner, _)| owner);
                let same_repo = open_pr.head_repo_full.as_deref() == Some(expected_full.as_str())
                    && label_owner.is_none_or(|o| o == cfg.owner);
                if !same_repo || open_pr.head_ref.is_empty() {
                    return Err(ReconcileError::Stopped {
                        reason: format!(
                            "open PR #{pr_num} has fork or ambiguous source branch {:?} ({:?}) for {}",
                            open_pr.head_label, open_pr.head_repo_full, cfg.repo
                        ),
                        controller_lines: vec![format!(
                            "reconcile stopped ({}): open PR #{pr_num} source repo is missing or a fork",
                            cfg.repo
                        )],
                    });
                }
                if !open_pr.head_sha.is_empty() && open_pr.head_sha != *staged_head {
                    return Err(ReconcileError::Stopped {
                        reason: format!(
                            "open PR #{pr_num} head {} differs from staged head {staged_head}",
                            open_pr.head_sha
                        ),
                        controller_lines: vec![format!(
                            "reconcile stopped ({}): open PR #{pr_num} moved to {} (staged {staged_head})",
                            cfg.repo, open_pr.head_sha
                        )],
                    });
                }
                let remote_head = git_ref_sha(
                    sys,
                    &git_dir,
                    &format!("refs/remotes/forge/{}", open_pr.head_ref),
                );
                match remote_head.as_deref() {
                    Some(existing) if existing == staged_head.as_str() => {}
                    Some(existing) => {
                        return Err(ReconcileError::Stopped {
                            reason: format!(
                                "open PR #{pr_num} branch refs/heads/{} is at {existing} instead of staged head {staged_head}",
                                open_pr.head_ref
                            ),
                            controller_lines: vec![format!(
                                "reconcile stopped ({}): open PR #{pr_num} branch refs/heads/{} has newer/conflicting commit {existing}",
                                cfg.repo, open_pr.head_ref
                            )],
                        });
                    }
                    None => {
                        check_operator_archive(&format!(
                            "reconstruct branch refs/heads/{}",
                            open_pr.head_ref
                        ))?;
                        lease
                            .confirm("reconstruct missing open PR source branch")
                            .await?;
                        push_create_only_branch(
                            sys,
                            &git_dir,
                            cfg,
                            &open_pr.head_ref,
                            staged_head,
                        )?;
                    }
                }
                kept_staged_refs.push(change.clone());
                continue;
            }
            if let Some(closed_pr) = closed_prs.iter().find(|p| p.number == pr_num)
                && !closed_pr.merged
            {
                // Change closed without landing: delete staged ref.
                lease.confirm("delete closed unmerged staged ref").await?;
                delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
                deleted_staged_refs.insert(change.clone());
                continue;
            }
            // If `closed_pr.merged == true`, it was marked merged before `mirror_main` moved:
            // fall through to `recovered/<change>` recovery rather than silently dropping it.
        }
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
        let existing = open_prs.iter().find(|p| p.head_ref == rec_branch);
        if let Some(open_rec) = existing {
            let same_repo = is_same_repo_pr(open_rec, cfg.owner, cfg.repo);
            if !same_repo || open_rec.base_ref != cfg.main_branch {
                return Err(ReconcileError::Stopped {
                    reason: format!(
                        "recovered PR #{} has fork/wrong-base/ambiguous source branch {:?} ({:?} -> {:?}) for {}",
                        open_rec.number,
                        open_rec.head_label,
                        open_rec.head_repo_full,
                        open_rec.base_ref,
                        cfg.repo
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): recovered PR #{} source repo or base {} is unexpected",
                        cfg.repo, open_rec.number, open_rec.base_ref
                    )],
                });
            }
            if !open_rec.head_sha.is_empty() && open_rec.head_sha != head_sha {
                return Err(ReconcileError::Stopped {
                    reason: format!(
                        "recovered PR #{} head {} moved beyond staged head {head_sha}",
                        open_rec.number, open_rec.head_sha
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): recovered PR #{} advanced to {} (staged {head_sha})",
                        cfg.repo, open_rec.number, open_rec.head_sha
                    )],
                });
            }
        } else if closed_prs.iter().any(|p| {
            !p.merged
                && is_same_repo_pr(p, cfg.owner, cfg.repo)
                && p.head_ref == rec_branch
                && p.base_ref == cfg.main_branch
                && p.head_sha == head_sha
        }) {
            // Operator or gate closed the matching recovered PR without landing it: retire staged ref.
            lease.confirm("retire closed recovered staged ref").await?;
            delete_staged_ref(sys, &git_dir, cfg.mirror_url, change)?;
            deleted_staged_refs.insert(change.clone());
            continue;
        }

        let remote_rec_head =
            git_ref_sha(sys, &git_dir, &format!("refs/remotes/forge/{rec_branch}"));
        match remote_rec_head.as_deref() {
            Some(existing_sha) if existing_sha == head_sha.as_str() => {}
            Some(existing_sha) => {
                return Err(ReconcileError::Stopped {
                    reason: format!(
                        "recovered branch refs/heads/{rec_branch} is at {existing_sha} instead of staged head {head_sha}"
                    ),
                    controller_lines: vec![format!(
                        "reconcile stopped ({}): recovered branch refs/heads/{rec_branch} moved to {existing_sha}",
                        cfg.repo
                    )],
                });
            }
            None => {
                check_operator_archive(&format!("push recovered branch {rec_branch}"))?;
                lease.confirm("push missing recovered branch").await?;
                push_create_only_branch(sys, &git_dir, cfg, &rec_branch, &head_sha)?;
            }
        }

        let new_pr_num = if let Some(p) = existing {
            p.number
        } else {
            check_operator_archive(&format!("create recovered PR for {rec_branch}"))?;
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
            lease.confirm("create recovered PR").await?;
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
            max_recorded = max_recorded.max(num);
            bump_max_number(bus, cfg.repo, max_recorded).await?;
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

    // Pass finished cleanly: confirm lease, lift the reconcile fence and restore marker.
    lease.confirm("clear reconcile fence").await?;
    clear_reconcile_fence(bus, cfg.repo).await?;
    if let Some(dir) = cfg.data_dir {
        let marker = restore_marker_path(dir, cfg.repo);
        let _ = sys.remove_file(&marker);
    }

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

    #[test]
    fn durable_bucket_key_parsers_extract_numbers() {
        let rk = repo_key("fleet.app");
        assert_eq!(
            parse_verdict_key_pr("fleet.app", &rk, "verdict.fleet.app.41.linux.abcd"),
            Some(41)
        );
        assert_eq!(
            parse_verdict_key_pr("fleet.app", &rk, &format!("verdict.{rk}.42.linux.abcd")),
            Some(42)
        );
        assert_eq!(
            parse_verdict_key_pr("fleet.app", &rk, "verdict.other.99.linux.abcd"),
            None
        );
        assert_eq!(parse_ended_key_issue("one", "w19.one-53"), Some(53));
        assert_eq!(parse_ended_key_issue("one", "w19.two-99"), None);
        assert_eq!(
            parse_thread_issue("one", &json!({"id": "t1", "issue": "one#61"})),
            Some(61)
        );
        assert_eq!(
            parse_thread_issue("one", &json!({"id": "t2", "issue": "other#62"})),
            None
        );
        assert!(landed_log_has(
            &format!("20261203T100000Z one #7 {} title\n", "a".repeat(40)),
            "one",
            7,
            &"a".repeat(40)
        ));
        assert_eq!(
            landed_log_pr_for_merge(
                &format!("20261203T100000Z one #6 {} title\n", "c".repeat(40)),
                "one",
                &"c".repeat(40)
            ),
            Some(6)
        );
    }

    #[test]
    fn batch_train_build_and_protection_helpers_handle_all_fields() {
        let mut rec = RecordedState::default();
        let batch_val = json!({
            "id": "b1",
            "draft_pr": 101,
            "omitted": [102],
            "members": [{"pr": 103, "head": "h", "task": 104}],
            "dropped": [{"pr": 105, "head": "h2"}],
            "requested": [{"pr": 106, "head": "h3"}],
            "drop_source": {"tip": "t", "members": [{"pr": 107, "task": 108}]}
        });
        collect_batch_numbers(&batch_val, "HGL_STATE/landing.one.batch-b1", &mut rec);
        let train_val = json!({
            "cars": [{"pr": 109}],
            "pending": [{"pr": 110}],
            "left": [{"pr": 111}]
        });
        collect_train_numbers(&train_val, "HGL_STATE/landing.one.t", &mut rec);
        assert!(build_record_matches_repo(
            "intake.one.112",
            "one",
            "one",
            &json!({})
        ));
        collect_build_record_numbers(
            &json!({"forge_number": 112, "pr": 113, "issue": 114}),
            "HGL_BUILD/intake.one.112",
            &mut rec,
        );
        let nums: Vec<u64> = rec.hub_numbers.keys().copied().collect();
        assert_eq!(
            nums,
            vec![
                101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114
            ]
        );

        let saved = json!({
            "branch_name": "main",
            "rule_name": "main",
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": ["hgl-lander"],
            "enable_merge_whitelist": true,
            "merge_whitelist_usernames": ["hgl-lander"],
            "apply_to_admins": true,
            "required_approvals": 2
        });
        let mismatched = json!({
            "branch_name": "main",
            "rule_name": "main",
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": [],
            "enable_merge_whitelist": true,
            "merge_whitelist_usernames": ["hgl-lander"],
            "apply_to_admins": false,
            "required_approvals": 0
        });
        assert!(!protection_fields_match(&saved, &mismatched));
        let matched = json!({
            "branch_name": "main",
            "rule_name": "main",
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": ["hgl-lander"],
            "enable_merge_whitelist": true,
            "merge_whitelist_usernames": ["hgl-lander"],
            "apply_to_admins": true,
            "required_approvals": 2,
            "updated_at": "2026-12-03T12:00:00Z"
        });
        assert!(protection_fields_match(&saved, &matched));
    }

    #[test]
    fn match_merged_pr_prefers_recovered_merge_commit_and_branch() {
        let h1 = "1".repeat(40);
        let m1 = "2".repeat(40);
        let closed = vec![
            ForgePull {
                number: 5,
                head_sha: h1.clone(),
                head_ref: "feat/x".to_string(),
                base_ref: "main".to_string(),
                head_label: "fleet:feat/x".to_string(),
                head_repo_full: Some("fleet/one".to_string()),
                merge_commit_sha: None,
                merged: false,
            },
            ForgePull {
                number: 6,
                head_sha: h1.clone(),
                head_ref: "recovered/5".to_string(),
                base_ref: "main".to_string(),
                head_label: "fleet:recovered/5".to_string(),
                head_repo_full: Some("fleet/one".to_string()),
                merge_commit_sha: Some(m1.clone()),
                merged: true,
            },
        ];
        let matched = match_merged_pr_for_head("5", &m1, &h1, &[], &closed).unwrap();
        assert_eq!(matched.number, 6);
    }

    #[test]
    fn train_order_whitespace_and_authors_ledger_parsers_cover_native_formats() {
        let mut rec = RecordedState::default();
        collect_train_state_value("42040 42041", "HGL_STATE/train.order.one", &mut rec);
        collect_authors_ledger(
            "task 42043\nfamily gpt w19 gpt-5.3\n",
            "HGL_STATE/authors.one.42042",
            &mut rec,
        );
        let nums: Vec<u64> = rec.hub_numbers.keys().copied().collect();
        assert_eq!(nums, vec![42040, 42041, 42043]);
    }

    #[test]
    fn push_create_only_branch_creates_once_and_refuses_concurrent_ancestor() {
        let td = tempfile::tempdir().unwrap();
        let remote = td.path().join("remote.git");
        let work = td.path().join("work");
        let work_root = td.path().join("wr");
        let cfg_file = td.path().join("cfg.toml");
        std::fs::write(&cfg_file, "").unwrap();
        let sys = crate::sys::RealSystem::new(crate::env::Env::from_process(cfg_file).unwrap());
        let g = |dir: &Path, args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@users.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        g(&remote, &["init", "--bare", "--initial-branch=main"]);
        g(&work, &["init", "--initial-branch=main"]);
        std::fs::write(work.join("a"), "1\n").unwrap();
        g(&work, &["add", "a"]);
        g(&work, &["commit", "-m", "c1"]);
        let c1 = g(&work, &["rev-parse", "HEAD"]);
        std::fs::write(work.join("b"), "2\n").unwrap();
        g(&work, &["add", "b"]);
        g(&work, &["commit", "-m", "c2"]);
        let c2 = g(&work, &["rev-parse", "HEAD"]);

        let remote_url = remote.display().to_string();
        let rcfg = ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &remote_url,
            lander_user: "lander",
            lander_token: "tok",
            admin_token: "tok",
            mirror_url: &remote_url,
            public_remote_url: None,
            work_root: &work_root,
            data_dir: None,
            survivor: SurvivingHost::PrimaryLost,
            release_provider: ReleaseProvider::Forge,
            controller_seat: None,
        };
        // Absent branch creates cleanly via `--force-with-lease=refs/heads/feat-race:`.
        push_create_only_branch(&sys, &work, &rcfg, "feat-race", &c2).unwrap();
        assert_eq!(g(&remote, &["rev-parse", "refs/heads/feat-race"]), c2);

        // Concurrently created branch at ancestor `c1` must NOT be fast-forwarded or overwritten.
        g(
            &work,
            &[
                "push",
                &remote_url,
                &format!("{c1}:refs/heads/feat-concurrent"),
            ],
        );
        assert!(push_create_only_branch(&sys, &work, &rcfg, "feat-concurrent", &c2).is_err());
        assert_eq!(g(&remote, &["rev-parse", "refs/heads/feat-concurrent"]), c1);
    }
}
