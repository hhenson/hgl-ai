//! Pre-pass triage preparation (hgl-ai#8826):
//! 1. Fetch open issues and recently closed bundles from the forge copy (`req.forge.find` v2).
//! 2. Perform mechanical cleanup that needs no judgement:
//!    - closed members of an open bundle (comment on the bundle, or close the bundle when every
//!      listed member is closed and no work is active),
//!    - bundles whose change has landed (close open landed bundle when not active; close
//!      still-open `bundled` members not in another open bundle and not active when the PR
//!      leaves none out; surface omitted or unclear members for judgement),
//!    - open blocked issues whose structured `Waits for:` dependencies are all closed (remove
//!      `blocked` and post an explanation).
//! 3. Build ready-made prompt material strictly bounded to `PromptLimit`: full text for
//!    new/changed issues, one line each for the rest, and omit unchanged issues previously
//!    looked at and left alone.
use super::{
    memory::{CachedBundle, CachedWaits, Memory, WaitsKind},
    parse::{IssueText, OmissionCheck, bundle_members, pr_omissions, waits_for},
};
use crate::{
    distil,
    prepared::Bridge,
    redact::single_line,
    relay::{self, FIND, WRITE},
    review::{PromptLimit, PromptSize},
    soft_limit::Control,
};
use hgl_ai_kit::hub::key_token;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

/// Upper bound on pages read for one list query, guarding against runaway pagination.
const MAX_LIST_PAGES: usize = 200;
/// Upper bound on pages read for one whole issue.
const MAX_ISSUE_PAGES: usize = 16;
/// Soft per-issue text cap when rendering full issue texts into the prompt.
const MAX_ISSUE_TEXT_BYTES: usize = 12 * 1024;
/// Maximum display length of a title in the one-line summary table.
const MAX_SUMMARY_TITLE: usize = 120;

/// Metadata for one issue from a `req.forge.find` list reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueSummary {
    pub repo: String,
    pub issue: u64,
    pub title: String,
    pub state: String,
    pub labels: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl IssueSummary {
    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|l| l == name)
    }
}

/// One issue with its complete text (body and comments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullIssue {
    pub summary: IssueSummary,
    pub texts: Vec<IssueText>,
    /// True if `req.forge.find` pagination stopped before all text parts were read.
    pub truncated: bool,
}

/// One page returned by a `req.forge.find` list request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPage {
    pub issues: Vec<IssueSummary>,
    pub next: Option<String>,
    pub as_of: String,
    pub filling: bool,
}

/// The task-level fields of `doc.state.task.<repo>.<n>` needed for bundle/landing checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskState {
    pub landed: bool,
    pub pr: Option<u64>,
    pub active: bool,
    pub closed_at: Option<String>,
}

/// One mechanical action performed by code before the model starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoAction {
    NotedClosedMember {
        bundle: u64,
        member: u64,
    },
    ClosedEmptyBundle {
        bundle: u64,
        members: BTreeSet<u64>,
    },
    ClosedLandedBundle {
        bundle: u64,
        pr: Option<u64>,
    },
    ClosedLandedMember {
        bundle: u64,
        pr: Option<u64>,
        member: u64,
    },
    Unblocked {
        issue: u64,
        deps: BTreeSet<(String, u64)>,
    },
}

impl AutoAction {
    pub fn line(&self) -> String {
        match self {
            Self::NotedClosedMember { bundle, member } => {
                format!("noted closed member #{member} on open bundle #{bundle}")
            }
            Self::ClosedEmptyBundle { bundle, members } => {
                format!(
                    "closed empty bundle #{bundle} (all members closed: {})",
                    format_nums(members)
                )
            }
            Self::ClosedLandedBundle { bundle, pr } => {
                format!("closed landed bundle #{bundle}{}", pr_suffix(*pr))
            }
            Self::ClosedLandedMember { bundle, pr, member } => {
                format!(
                    "closed member #{member} of landed bundle #{bundle}{}",
                    pr_suffix(*pr)
                )
            }
            Self::Unblocked { issue, deps } => {
                format!(
                    "removed `blocked` from #{issue} (closed dependencies: {})",
                    format_deps(deps)
                )
            }
        }
    }
}

/// A closed bundle that still has open `bundled` members requiring judgement against `main`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedReview {
    pub bundle: IssueSummary,
    pub landed: bool,
    pub pr: Option<u64>,
    pub note: String,
    pub open_members: Vec<FullIssue>,
}

/// Everything prepared by code before the model runs (or before a zero-work short-circuit).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prepared {
    /// Set when the forge copy could not be listed; memory must not be updated.
    pub unavailable: Option<String>,
    /// Forge `as_of` stamp from listing open issues.
    pub as_of: Option<String>,
    /// True if the forge copy reported `filling: true`.
    pub filling: bool,
    /// All remaining open issues (after automatic closures), keyed by issue number.
    pub open: BTreeMap<u64, IssueSummary>,
    /// Open bundle issue numbers.
    pub open_bundles: BTreeSet<u64>,
    /// Reverse map: open member issue number -> its open bundle issue number.
    pub bundle_of: BTreeMap<u64, u64>,
    /// Mechanical actions already executed in this pass.
    pub actions: Vec<AutoAction>,
    /// Open issues modified by mechanical actions (commented or unblocked) whose `updated_at`
    /// should be refreshed after the pass so code's own write does not re-trigger next pass.
    pub auto_touched: BTreeSet<u64>,
    /// Closed bundles with open members that could not be closed mechanically.
    pub landed_needing_review: Vec<LandedReview>,
    /// New or changed open issues (plus issues unblocked in this pass that still need triage),
    /// with full text ready-made.
    pub to_review: Vec<FullIssue>,
    /// Unchanged open issues that are not `left_alone`, shown as one line each.
    pub rest: Vec<IssueSummary>,
    /// Cold-start pre-`since` issues intentionally classified as one-line summaries in `rest`
    /// (excludes issues whose `fetch_issue` failed or that were demoted for prompt size).
    pub cold_rest: BTreeSet<u64>,
    /// Count of unchanged open issues remembered as looked-at-and-left-alone (not shown).
    pub omitted_left_alone: usize,
    /// Non-fatal preparation notes (e.g. a single issue text could not be fetched).
    pub notes: Vec<String>,
}

impl Prepared {
    /// True when pre-pass preparation succeeded and nothing remains that needs model judgement.
    pub fn nothing_for_model(&self) -> bool {
        self.unavailable.is_none()
            && self.to_review.is_empty()
            && self.landed_needing_review.is_empty()
    }

    /// Concise `evt.roles.done` body for a pass that finishes without launching a model.
    pub fn auto_done_text(&self) -> String {
        let mut s = format!(
            "0 new or changed issues to review ({} open, {} left-alone omitted).",
            self.open.len(),
            self.omitted_left_alone
        );
        if self.actions.is_empty() {
            s.push_str(" No automatic actions needed.\n");
        } else {
            s.push_str(" Automatic actions:\n");
            for action in &self.actions {
                let _ = writeln!(s, "- {}", action.line());
            }
        }
        s
    }

    pub fn open_updated_map(&self) -> BTreeMap<u64, String> {
        self.open
            .iter()
            .map(|(&n, s)| (n, s.updated_at.clone()))
            .collect()
    }

    pub fn bundle_members_set(&self) -> BTreeSet<u64> {
        self.bundle_of.keys().copied().collect()
    }
}

/// Rendered prompt section plus the exact sets of issues/closed bundles shown in full.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderedMaterial {
    pub text: String,
    pub shown_in_full: BTreeSet<u64>,
    pub shown_closed_bundles: BTreeMap<u64, String>,
}

/// Backend abstraction for pre-pass forge and state queries, so unit tests run purely in memory
/// with zero processes, sockets, or clocks.
#[allow(async_fn_in_trait)]
pub trait Backend {
    async fn list_issues(
        &mut self,
        repo: &str,
        state: &str,
        labels: &[&str],
        from: Option<&str>,
        after: Option<&str>,
    ) -> Result<ListPage, String>;

    async fn fetch_issue(&mut self, repo: &str, number: u64) -> Result<FullIssue, String>;

    async fn read_task(&mut self, repo: &str, number: u64) -> Result<Option<TaskState>, String>;

    async fn write(&mut self, body: Value) -> Result<Value, String>;

    fn ended(&self) -> bool {
        false
    }
}

/// Live backend over the turn's bridge relay.
pub struct BridgeBackend<'a, 'c> {
    bridge: &'a Bridge,
    control: &'a mut Control<'c>,
}

impl<'a, 'c> BridgeBackend<'a, 'c> {
    pub fn new(bridge: &'a Bridge, control: &'a mut Control<'c>) -> Self {
        Self { bridge, control }
    }

    async fn send_find(&mut self, body: Value) -> Result<Value, String> {
        let asked = json!({"kind": FIND, "body": body});
        let line = self
            .control
            .step(relay::own(self.bridge, "send", &asked))
            .await?
            .ok_or_else(|| "no answer came from req.forge.find".to_owned())?;
        relay::reply_value(&line)
    }

    async fn fetch_issue_once(
        &mut self,
        repo: &str,
        number: u64,
    ) -> Result<FullIssue, (bool, String)> {
        let mut after: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut summary: Option<IssueSummary> = None;
        let mut texts: Vec<IssueText> = Vec::new();
        let mut carry = false;
        let mut truncated = false;

        for page in 0..MAX_ISSUE_PAGES {
            if self.control.ended().is_some() {
                return Err((false, "the turn ended".into()));
            }
            let mut body = json!({"issue": {"repo": repo, "number": number}});
            if let Some(cursor) = &after {
                body["after"] = json!(cursor);
            }
            let value = self
                .send_find(body)
                .await
                .map_err(|why| (after.is_some(), why))?;
            let issue = value
                .get("issue")
                .filter(|v| v.is_object())
                .ok_or_else(|| (false, format!("{repo}#{number}: reply has no issue")))?;
            if summary.is_none() {
                summary = Some(parse_summary(issue).map_err(|e| (false, e))?);
            }
            let parts = issue["texts"]
                .as_array()
                .ok_or_else(|| (false, format!("{repo}#{number}: issue has no texts")))?;
            for piece in parts {
                let text = piece["text"].as_str().unwrap_or_default();
                let goes_on = piece["goes_on"].as_bool() == Some(true);
                if carry && let Some(last) = texts.last_mut() {
                    last.text.push_str(text);
                } else {
                    texts.push(IssueText {
                        comment: piece["comment"].as_u64(),
                        by: piece["by"].as_str().map(str::to_owned),
                        at: piece["at"].as_str().map(str::to_owned),
                        text: text.to_owned(),
                    });
                }
                carry = goes_on;
            }
            match value["next"].as_str().filter(|s| !s.is_empty()) {
                None => break,
                Some(cursor) => {
                    if page + 1 == MAX_ISSUE_PAGES || !seen.insert(cursor.to_owned()) {
                        truncated = true;
                        break;
                    }
                    after = Some(cursor.to_owned());
                }
            }
        }

        let summary = summary.ok_or_else(|| (false, format!("{repo}#{number}: empty reply")))?;
        Ok(FullIssue {
            summary,
            texts,
            truncated,
        })
    }
}

impl Backend for BridgeBackend<'_, '_> {
    async fn list_issues(
        &mut self,
        repo: &str,
        state: &str,
        labels: &[&str],
        from: Option<&str>,
        after: Option<&str>,
    ) -> Result<ListPage, String> {
        let mut body = json!({
            "repos": [repo],
            "state": state,
        });
        if !labels.is_empty() {
            body["labels"] = json!(labels);
        }
        if let Some(from) = from {
            body["from"] = json!(from);
        }
        if let Some(after) = after {
            body["after"] = json!(after);
        }
        let value = self.send_find(body).await?;
        parse_list_page(&value)
    }

    async fn fetch_issue(&mut self, repo: &str, number: u64) -> Result<FullIssue, String> {
        // Per forge-find-result.v2: where a text already given changed between pages, the
        // adaptor refuses `after` and the reader restarts once without `after`.
        for attempt in 0..2 {
            match self.fetch_issue_once(repo, number).await {
                Ok(full) => return Ok(full),
                Err((true, _)) if attempt == 0 && self.control.ended().is_none() => continue,
                Err((_, why)) => return Err(why),
            }
        }
        unreachable!()
    }

    async fn read_task(&mut self, repo: &str, number: u64) -> Result<Option<TaskState>, String> {
        let token = key_token(repo).map_err(|e| single_line(&e.to_string(), 200))?;
        let name = format!("doc.state.task.{token}.{number}");
        let value = self
            .control
            .step(distil::document(self.bridge, &name))
            .await
            .map_err(|e| single_line(&e.to_string(), 300))?;
        Ok(parse_task_value(&value))
    }

    async fn write(&mut self, body: Value) -> Result<Value, String> {
        let asked = json!({"kind": WRITE, "body": body});
        let line = self
            .control
            .step(relay::own(self.bridge, "send", &asked))
            .await?
            .ok_or_else(|| "no answer came from req.forge.write".to_owned())?;
        relay::reply_value(&line)
    }

    fn ended(&self) -> bool {
        self.control.ended().is_some()
    }
}

fn parse_summary(v: &Value) -> Result<IssueSummary, String> {
    let repo = v["repo"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("issue missing repo")?
        .to_owned();
    let issue = v["issue"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or("issue missing number")?;
    let title = v["title"].as_str().unwrap_or_default().to_owned();
    let state = v["state"].as_str().unwrap_or("open").to_owned();
    let labels = v["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().map(str::to_owned))
        .collect();
    let created_at = v["created_at"].as_str().unwrap_or_default().to_owned();
    let updated_at = v["updated_at"].as_str().unwrap_or_default().to_owned();
    Ok(IssueSummary {
        repo,
        issue,
        title,
        state,
        labels,
        created_at,
        updated_at,
    })
}

fn parse_list_page(value: &Value) -> Result<ListPage, String> {
    let items = value["issues"]
        .as_array()
        .ok_or("list reply has no issues")?;
    let mut issues = Vec::with_capacity(items.len());
    for item in items {
        issues.push(parse_summary(item)?);
    }
    let next = value["next"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let as_of = value["as_of"].as_str().unwrap_or_default().to_owned();
    let filling = value["filling"].as_bool() == Some(true);
    Ok(ListPage {
        issues,
        next,
        as_of,
        filling,
    })
}

fn parse_task_value(v: &Value) -> Option<TaskState> {
    if !v.is_object() {
        return None;
    }
    let landed = v.get("landed").is_some_and(Value::is_object);
    let pr = v
        .pointer("/pr/number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    let active = v.get("slot").is_some_and(Value::is_object)
        || v["pending"].as_array().is_some_and(|a| !a.is_empty());
    let closed_at = v["closed_at"].as_str().map(str::to_owned);
    Some(TaskState {
        landed,
        pr,
        active,
        closed_at,
    })
}

/// Per `forge-write-result.v2`, `post_comment` returns `outcome: "posted"` when written and
/// `"declined"` when nothing was written.
fn comment_posted(reply: &Value) -> bool {
    reply["outcome"].as_str() == Some("posted")
}

/// Key-safe target version token (`updated_at`, or `"0"` if absent) so reopening/re-blocking
/// an issue generates a fresh idempotency key instead of replaying a settled write.
fn version_key(updated_at: &str) -> String {
    let clean: String = updated_at
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        .take(32)
        .collect();
    if clean.is_empty() {
        "0".to_owned()
    } else {
        clean
    }
}

async fn list_all(
    backend: &mut impl Backend,
    repo: &str,
    state: &str,
    labels: &[&str],
    from: Option<&str>,
) -> Result<(Vec<IssueSummary>, String, bool), String> {
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    let mut seen = BTreeSet::new();
    let mut as_of = String::new();
    let mut filling = false;

    for _ in 0..MAX_LIST_PAGES {
        if backend.ended() {
            return Err("the turn ended".into());
        }
        let page = backend
            .list_issues(repo, state, labels, from, after.as_deref())
            .await?;
        if as_of.is_empty() && !page.as_of.is_empty() {
            as_of = page.as_of;
        }
        filling |= page.filling;
        all.extend(page.issues);
        match page.next {
            None => return Ok((all, as_of, filling)),
            Some(cursor) => {
                if !seen.insert(cursor.clone()) {
                    return Err("the forge list repeated a page".into());
                }
                after = Some(cursor);
            }
        }
    }
    Err("the forge list exceeded the page limit".into())
}

/// Fetch fresh `updated_at` stamps for open issues touched or created during the model's turn.
pub async fn refresh_updated_at(
    backend: &mut impl Backend,
    repo: &str,
    issues: &BTreeSet<u64>,
    from: Option<&str>,
) -> BTreeMap<u64, String> {
    if issues.is_empty() || backend.ended() {
        return BTreeMap::new();
    }
    let mut updated = BTreeMap::new();
    if let Ok((listed, _, _)) = list_all(backend, repo, "open", &[], from).await {
        for item in listed {
            if issues.contains(&item.issue) {
                updated.insert(item.issue, item.updated_at);
            }
        }
    }
    // For any written issue still missing (e.g. forge clock behind `from`), fetch directly.
    for &n in issues {
        if updated.contains_key(&n) || backend.ended() {
            continue;
        }
        if let Ok(full) = backend.fetch_issue(repo, n).await
            && full.summary.state == "open"
        {
            updated.insert(n, full.summary.updated_at);
        }
    }
    updated
}

/// Run pre-pass preparation: list open issues and recently closed bundles, run mechanical
/// cleanups, update `memory` caches, and partition issues for the prompt.
pub async fn prepare(
    backend: &mut impl Backend,
    repo: &str,
    since: Option<&str>,
    memory: &mut Memory,
) -> Prepared {
    let mut prep = Prepared::default();

    let (open_list, as_of, filling) = match list_all(backend, repo, "open", &[], None).await {
        Ok(res) => res,
        Err(why) => {
            prep.unavailable = Some(why);
            return prep;
        }
    };
    prep.as_of = (!as_of.is_empty()).then_some(as_of);
    prep.filling = filling;

    let mut open: BTreeMap<u64, IssueSummary> =
        open_list.into_iter().map(|s| (s.issue, s)).collect();

    // Local caches valid for this pass so we never fetch the same issue twice.
    let mut fetched: BTreeMap<(String, u64), FullIssue> = BTreeMap::new();
    let mut state_cache: BTreeMap<(String, u64), Option<String>> = BTreeMap::new();
    for (&n, s) in &open {
        state_cache.insert((repo.to_owned(), n), Some(s.state.clone()));
    }

    // 1. Parse members of open bundles (using cache when `updated_at` matches).
    let open_bundle_ids: Vec<u64> = open
        .values()
        .filter(|s| s.has_label("bundle"))
        .map(|s| s.issue)
        .collect();

    let mut bundle_members_map: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for &b in &open_bundle_ids {
        if backend.ended() {
            break;
        }
        let updated_at = open[&b].updated_at.clone();
        if let Some(cached) = memory.bundles.get(&b)
            && cached.updated_at == updated_at
        {
            bundle_members_map.insert(b, cached.members.clone());
            continue;
        }
        match get_issue(backend, repo, b, &mut fetched, &mut state_cache).await {
            Ok(full) => {
                let members = bundle_members(repo, b, &full.texts);
                memory.bundles.insert(
                    b,
                    CachedBundle {
                        updated_at,
                        members: members.clone(),
                    },
                );
                bundle_members_map.insert(b, members);
            }
            Err(why) => {
                prep.notes
                    .push(format!("could not read open bundle #{b}: {why}"));
            }
        }
    }

    // 2. Mechanical action (a) & (b-open): check open bundles for landing or closed members.
    let mut closed_bundles_to_check: Vec<IssueSummary> = Vec::new();
    for &b in &open_bundle_ids {
        if backend.ended() {
            break;
        }
        let task: Option<TaskState> = backend.read_task(repo, b).await.unwrap_or_default();
        let b_ver = version_key(&open[&b].updated_at);

        // (b-open) Open bundle whose change has already landed (and is NOT an active reopened
        // bundle with a new slot/pending assignment) -> close bundle itself, then check its
        // open members in step 3.
        if let Some(ref t) = task
            && t.landed
            && t.closed_at.is_none()
            && !t.active
        {
            let comment = format!(
                "Closed automatically: bundle change landed{}.",
                pr_suffix(t.pr)
            );
            let write = json!({
                "op": "close_issue",
                "key": format!("triage-auto:landed-bundle-issue:{b}:{b_ver}"),
                "repo": repo,
                "number": b,
                "comment": comment,
            });
            match backend.write(write).await {
                Ok(_) => {
                    prep.actions.push(AutoAction::ClosedLandedBundle {
                        bundle: b,
                        pr: t.pr,
                    });
                    if let Some(mut summary) = open.remove(&b) {
                        summary.state = "closed".into();
                        state_cache.insert((repo.to_owned(), b), Some("closed".into()));
                        closed_bundles_to_check.push(summary);
                    }
                    continue;
                }
                Err(why) => {
                    prep.notes
                        .push(format!("could not close landed bundle #{b}: {why}"));
                }
            }
        }

        // (a) Closed member(s) of an open bundle.
        let Some(members) = bundle_members_map.get(&b).cloned() else {
            continue;
        };
        if members.is_empty() {
            continue;
        }
        let mut closed_members: BTreeMap<u64, String> = BTreeMap::new();
        let mut all_closed = true;
        for &m in &members {
            if open.contains_key(&m) {
                all_closed = false;
                continue;
            }
            if let Some(m_updated) =
                closed_updated_at(backend, repo, m, &mut fetched, &mut state_cache).await
            {
                closed_members.insert(m, m_updated);
            } else {
                all_closed = false;
            }
        }
        if closed_members.is_empty() {
            continue;
        }
        let closed_set: BTreeSet<u64> = closed_members.keys().copied().collect();
        let active = task.as_ref().is_some_and(|t| t.active);
        if all_closed && !active {
            let comment = format!(
                "Closed automatically: every listed member ({}) is closed.",
                format_nums(&closed_set)
            );
            let write = json!({
                "op": "close_issue",
                "key": format!("triage-auto:empty-bundle:{b}:{b_ver}"),
                "repo": repo,
                "number": b,
                "comment": comment,
            });
            match backend.write(write).await {
                Ok(_) => {
                    open.remove(&b);
                    state_cache.insert((repo.to_owned(), b), Some("closed".into()));
                    prep.actions.push(AutoAction::ClosedEmptyBundle {
                        bundle: b,
                        members: closed_set,
                    });
                }
                Err(why) => {
                    prep.notes
                        .push(format!("could not close empty bundle #{b}: {why}"));
                }
            }
        } else {
            for (m, m_updated) in closed_members {
                if memory.notified_closed_members.contains(&(b, m)) || backend.ended() {
                    continue;
                }
                let m_ver = version_key(&m_updated);
                let write = json!({
                    "op": "post_comment",
                    "key": format!("triage-auto:closed-member:{b}:{m}:{m_ver}"),
                    "repo": repo,
                    "number": b,
                    "body": format!("Triage (automatic): member #{m} is closed."),
                });
                match backend.write(write).await {
                    Ok(reply) if comment_posted(&reply) => {
                        memory.notified_closed_members.insert((b, m));
                        prep.auto_touched.insert(b);
                        prep.actions.push(AutoAction::NotedClosedMember {
                            bundle: b,
                            member: m,
                        });
                    }
                    Ok(_) => {
                        prep.notes.push(format!(
                            "comment noting closed member #{m} on bundle #{b} was declined"
                        ));
                    }
                    Err(why) => {
                        prep.notes.push(format!(
                            "could not note closed member #{m} on bundle #{b}: {why}"
                        ));
                    }
                }
            }
        }
    }

    // Track members currently belonging to an active OPEN bundle so a closed bundle never
    // auto-closes an issue that was moved into a newer open bundle.
    let mut active_open_bundle_members = BTreeSet::new();
    for (&b, members) in &bundle_members_map {
        if open.contains_key(&b) {
            for &m in members {
                if open.contains_key(&m) {
                    active_open_bundle_members.insert(m);
                }
            }
        }
    }

    // 3. Mechanical action (b): closed bundles since the last pass (or newly closed above).
    let closed_from = memory.last_pass_at.as_deref().or(since);
    let has_open_bundled = open.values().any(|s| s.has_label("bundled"));
    if !backend.ended() && (closed_from.is_some() || has_open_bundled) {
        match list_all(backend, repo, "closed", &["bundle"], closed_from).await {
            Ok((listed, _, _)) => {
                for item in listed {
                    if !closed_bundles_to_check
                        .iter()
                        .any(|b| b.issue == item.issue)
                    {
                        closed_bundles_to_check.push(item);
                    }
                }
            }
            Err(why) => {
                prep.notes
                    .push(format!("could not list closed bundles: {why}"));
            }
        }
    }

    // Also include any previously cached open bundle that is now closed, even if its
    // `updated_at` was older than `closed_from`.
    for &cached_b in memory.bundles.keys() {
        if open.contains_key(&cached_b)
            || closed_bundles_to_check.iter().any(|b| b.issue == cached_b)
        {
            continue;
        }
        if let Ok(full) = get_issue(backend, repo, cached_b, &mut fetched, &mut state_cache).await
            && full.summary.state == "closed"
        {
            closed_bundles_to_check.push(full.summary.clone());
        }
    }

    let mut review_member_ids: BTreeSet<u64> = BTreeSet::new();
    for bundle in closed_bundles_to_check {
        if backend.ended() {
            break;
        }
        if memory
            .processed_bundles
            .get(&bundle.issue)
            .is_some_and(|at| at == &bundle.updated_at)
        {
            continue;
        }
        let bundle_full =
            match get_issue(backend, repo, bundle.issue, &mut fetched, &mut state_cache).await {
                Ok(full) => full,
                Err(why) => {
                    prep.notes.push(format!(
                        "could not read closed bundle #{}: {why}",
                        bundle.issue
                    ));
                    continue;
                }
            };
        let members = bundle_members(repo, bundle.issue, &bundle_full.texts);
        // Only consider open issues that still carry `bundled` and are NOT members of an
        // active open bundle: unbundled or moved issues must never be auto-closed.
        let still_open: Vec<u64> = members
            .iter()
            .copied()
            .filter(|m| {
                open.get(m).is_some_and(|s| s.has_label("bundled"))
                    && !active_open_bundle_members.contains(m)
            })
            .collect();
        if still_open.is_empty() {
            memory
                .processed_bundles
                .insert(bundle.issue, bundle.updated_at.clone());
            continue;
        }

        let task = backend.read_task(repo, bundle.issue).await.ok().flatten();
        let landed = task.as_ref().is_some_and(|t| t.landed);
        let pr = task.as_ref().and_then(|t| t.pr);

        if landed {
            let (omissions, note) = match pr {
                Some(pr_num) => {
                    match get_issue(backend, repo, pr_num, &mut fetched, &mut state_cache).await {
                        Ok(pr_full) => {
                            let pr_created = (!pr_full.summary.created_at.is_empty())
                                .then_some(pr_full.summary.created_at.as_str());
                            let check = pr_omissions(
                                repo,
                                &members,
                                &pr_full.texts,
                                &bundle_full.texts,
                                pr_created,
                            );
                            let note = match &check {
                                OmissionCheck::None => String::new(),
                                OmissionCheck::Specific(set) => format!(
                                    "PR #{pr_num} left out {} — check against main and remove `bundled` if still open.",
                                    format_nums(set)
                                ),
                                OmissionCheck::Unclear(excerpt) => format!(
                                    "PR #{pr_num} mentions an omission ({excerpt}) — check remaining open members against main."
                                ),
                            };
                            (check, note)
                        }
                        Err(why) => (
                            OmissionCheck::Unclear(format!("could not read PR #{pr_num}: {why}")),
                            format!(
                                "Could not read PR #{pr_num} ({why}); check remaining open members against main."
                            ),
                        ),
                    }
                }
                None => {
                    let check = pr_omissions(repo, &members, &[], &bundle_full.texts, None);
                    let note = match &check {
                        OmissionCheck::None => String::new(),
                        OmissionCheck::Specific(set) => format!(
                            "Bundle comments mention leaving out {} — check against main.",
                            format_nums(set)
                        ),
                        OmissionCheck::Unclear(excerpt) => {
                            format!("Bundle comments mention an omission ({excerpt}).")
                        }
                    };
                    (check, note)
                }
            };

            let mut needs_review = Vec::new();
            for m in still_open {
                let candidate = match &omissions {
                    OmissionCheck::None => true,
                    OmissionCheck::Specific(omitted) => !omitted.contains(&m),
                    OmissionCheck::Unclear(_) => false,
                };
                // Never auto-close an issue that currently has an active task slot or pending
                // work of its own.
                let m_active = if candidate {
                    backend
                        .read_task(repo, m)
                        .await
                        .unwrap_or_default()
                        .is_some_and(|t| t.active)
                } else {
                    false
                };
                if candidate && !m_active {
                    let m_ver = version_key(&open[&m].updated_at);
                    let comment = format!(
                        "Closed automatically: bundle #{} landed{}.",
                        bundle.issue,
                        pr_suffix(pr)
                    );
                    let write = json!({
                        "op": "close_issue",
                        "key": format!("triage-auto:landed-bundle:{}:{m}:{m_ver}", bundle.issue),
                        "repo": repo,
                        "number": m,
                        "comment": comment,
                    });
                    match backend.write(write).await {
                        Ok(_) => {
                            open.remove(&m);
                            state_cache.insert((repo.to_owned(), m), Some("closed".into()));
                            prep.actions.push(AutoAction::ClosedLandedMember {
                                bundle: bundle.issue,
                                pr,
                                member: m,
                            });
                        }
                        Err(why) => {
                            prep.notes.push(format!(
                                "could not close member #{m} of landed bundle #{}: {why}",
                                bundle.issue
                            ));
                            needs_review.push(m);
                        }
                    }
                } else {
                    needs_review.push(m);
                }
            }

            if needs_review.is_empty() {
                memory
                    .processed_bundles
                    .insert(bundle.issue, bundle.updated_at.clone());
            } else {
                let mut open_members = Vec::new();
                for m in needs_review {
                    review_member_ids.insert(m);
                    if let Ok(full) =
                        get_issue(backend, repo, m, &mut fetched, &mut state_cache).await
                    {
                        open_members.push(full);
                    }
                }
                prep.landed_needing_review.push(LandedReview {
                    bundle,
                    landed: true,
                    pr,
                    note,
                    open_members,
                });
            }
        } else {
            // Bundle closed without a recorded landing: surface its still-open `bundled`
            // members for judgement so triage decides whether to remove `bundled` or close them.
            let mut open_members = Vec::new();
            for m in still_open {
                review_member_ids.insert(m);
                if let Ok(full) = get_issue(backend, repo, m, &mut fetched, &mut state_cache).await
                {
                    open_members.push(full);
                }
            }
            prep.landed_needing_review.push(LandedReview {
                bundle,
                landed: false,
                pr,
                note: "Bundle is closed with no recorded landing; check each still-open member and remove `bundled` or close as appropriate.".into(),
                open_members,
            });
        }
    }

    // 4. Mechanical action (c): open `blocked` issues whose structured `Waits for:` deps closed.
    let blocked_ids: Vec<u64> = open
        .values()
        .filter(|s| s.has_label("blocked") && !s.has_label("needs-owner"))
        .map(|s| s.issue)
        .collect();
    let mut unblocked_now = BTreeSet::new();

    for id in blocked_ids {
        if backend.ended() {
            break;
        }
        let updated_at = open[&id].updated_at.clone();
        let (kind, deps) = if let Some(cached) = memory.waits.get(&id)
            && cached.updated_at == updated_at
        {
            (cached.kind, cached.deps.clone())
        } else {
            match get_issue(backend, repo, id, &mut fetched, &mut state_cache).await {
                Ok(full) => {
                    let (kind, deps) = waits_for(repo, id, &full.texts);
                    memory.waits.insert(
                        id,
                        CachedWaits {
                            updated_at: updated_at.clone(),
                            kind,
                            deps: deps.clone(),
                        },
                    );
                    (kind, deps)
                }
                Err(why) => {
                    prep.notes
                        .push(format!("could not read blocked issue #{id}: {why}"));
                    continue;
                }
            }
        };

        if kind != WaitsKind::Structured || deps.is_empty() {
            continue;
        }
        let mut all_closed = true;
        for (dep_repo, dep_num) in &deps {
            if dep_repo == repo && open.contains_key(dep_num) {
                all_closed = false;
                break;
            }
            if closed_updated_at(backend, dep_repo, *dep_num, &mut fetched, &mut state_cache)
                .await
                .is_none()
            {
                all_closed = false;
                break;
            }
        }
        if !all_closed {
            continue;
        }
        let digest = deps_digest(&deps);
        let id_ver = version_key(&updated_at);
        let remove = json!({
            "op": "remove_label",
            "key": format!("triage-auto:unblock:{id}:{id_ver}:{digest}"),
            "repo": repo,
            "number": id,
            "label": "blocked",
        });
        match backend.write(remove).await {
            Ok(_) => {
                let comment = json!({
                    "op": "post_comment",
                    "key": format!("triage-auto:unblock-note:{id}:{id_ver}:{digest}"),
                    "repo": repo,
                    "number": id,
                    "body": format!(
                        "Unblocked automatically: dependencies ({}) are closed.",
                        format_deps(&deps)
                    ),
                });
                match backend.write(comment).await {
                    Ok(reply) if comment_posted(&reply) => {}
                    Ok(_) => {
                        prep.notes.push(format!(
                            "removed `blocked` from #{id} but explanation comment was declined"
                        ));
                    }
                    Err(why) => {
                        prep.notes.push(format!(
                            "removed `blocked` from #{id} but comment failed: {why}"
                        ));
                    }
                }
                if let Some(summary) = open.get_mut(&id) {
                    summary.labels.retain(|l| l != "blocked");
                }
                memory.waits.remove(&id);
                unblocked_now.insert(id);
                prep.auto_touched.insert(id);
                prep.actions.push(AutoAction::Unblocked { issue: id, deps });
            }
            Err(why) => {
                prep.notes.push(format!("could not unblock #{id}: {why}"));
            }
        }
    }

    // 5. Build active open bundle map for the remaining open issues.
    let mut open_bundles = BTreeSet::new();
    let mut bundle_of = BTreeMap::new();
    for (&b, members) in &bundle_members_map {
        if !open.contains_key(&b) {
            continue;
        }
        open_bundles.insert(b);
        for &m in members {
            if open.contains_key(&m) {
                bundle_of.entry(m).or_insert(b);
            }
        }
    }

    // 6. Partition remaining open issues into:
    //    - `to_review`: new or changed (with full text),
    //    - `omitted_left_alone`: unchanged issues remembered as left alone (omitted),
    //    - `rest`: other unchanged open issues (one line each); `cold_rest` tracks pre-`since`
    //      cold-start entries separately from transient fetch failures.
    let warm = memory.last_pass_at.is_some();
    let mut to_review_ids = Vec::new();
    let mut rest = Vec::new();
    let mut cold_rest = BTreeSet::new();
    let mut omitted_left_alone = 0usize;

    for (&id, summary) in &open {
        // Issues already surfaced inside `landed_needing_review` are not duplicated in
        // `to_review`.
        if review_member_ids.contains(&id) {
            continue;
        }
        let freshly_unblocked = unblocked_now.contains(&id)
            && !summary.has_label("ready")
            && !summary.has_label("bundled");
        let is_bundle = open_bundles.contains(&id);

        if !freshly_unblocked && !is_bundle && memory.is_left_alone(id, &summary.updated_at) {
            omitted_left_alone += 1;
            continue;
        }

        let needs_full = freshly_unblocked
            || if warm {
                !memory.is_unchanged(id, &summary.updated_at)
            } else if let Some(since) = since {
                summary.updated_at.as_str() >= since || summary.created_at.as_str() >= since
            } else {
                true
            };

        if needs_full {
            to_review_ids.push(id);
        } else {
            if !warm {
                cold_rest.insert(id);
            }
            rest.push(summary.clone());
        }
    }

    // Fetch full text for every issue in `to_review_ids`. Transient failures fall back to a
    // one-line summary in `rest` without entering `cold_rest` so they stay unseen and are
    // retried on the next pass.
    let mut to_review = Vec::with_capacity(to_review_ids.len());
    for id in to_review_ids {
        if backend.ended() {
            break;
        }
        match get_issue(backend, repo, id, &mut fetched, &mut state_cache).await {
            Ok(mut full) => {
                // Keep our post-unblock label list in sync.
                if let Some(current) = open.get(&id) {
                    full.summary.labels = current.labels.clone();
                }
                to_review.push(full);
            }
            Err(why) => {
                prep.notes
                    .push(format!("could not read issue #{id}: {why}"));
                if let Some(summary) = open.get(&id) {
                    rest.push(summary.clone());
                }
            }
        }
    }

    prep.open = open;
    prep.open_bundles = open_bundles;
    prep.bundle_of = bundle_of;
    prep.to_review = to_review;
    prep.rest = rest;
    prep.cold_rest = cold_rest;
    prep.omitted_left_alone = omitted_left_alone;
    prep
}

async fn get_issue(
    backend: &mut impl Backend,
    repo: &str,
    number: u64,
    fetched: &mut BTreeMap<(String, u64), FullIssue>,
    state_cache: &mut BTreeMap<(String, u64), Option<String>>,
) -> Result<FullIssue, String> {
    let key = (repo.to_owned(), number);
    if let Some(cached) = fetched.get(&key) {
        return Ok(cached.clone());
    }
    let full = backend.fetch_issue(repo, number).await?;
    state_cache.insert(key.clone(), Some(full.summary.state.clone()));
    fetched.insert(key, full.clone());
    Ok(full)
}

/// If `repo#number` is confirmed `closed`, returns `Some(updated_at)`.
async fn closed_updated_at(
    backend: &mut impl Backend,
    repo: &str,
    number: u64,
    fetched: &mut BTreeMap<(String, u64), FullIssue>,
    state_cache: &mut BTreeMap<(String, u64), Option<String>>,
) -> Option<String> {
    let key = (repo.to_owned(), number);
    if let Some(full) = fetched.get(&key) {
        return (full.summary.state == "closed").then(|| full.summary.updated_at.clone());
    }
    if let Some(state) = state_cache.get(&key)
        && state.as_deref() != Some("closed")
    {
        return None;
    }
    match get_issue(backend, repo, number, fetched, state_cache).await {
        Ok(full) => (full.summary.state == "closed").then_some(full.summary.updated_at),
        Err(_) => {
            state_cache.insert(key, None);
            None
        }
    }
}

fn pr_suffix(pr: Option<u64>) -> String {
    match pr {
        Some(n) => format!(" (PR #{n})"),
        None => String::new(),
    }
}

fn format_nums(nums: &BTreeSet<u64>) -> String {
    nums.iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_deps(deps: &BTreeSet<(String, u64)>) -> String {
    deps.iter()
        .map(|(r, n)| format!("{r}#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn deps_digest(deps: &BTreeSet<(String, u64)>) -> String {
    let mut hasher = Sha256::new();
    for (r, n) in deps {
        hasher.update(r.as_bytes());
        hasher.update(b"#");
        hasher.update(n.to_string().as_bytes());
        hasher.update(b"\n");
    }
    let hex = format!("{:x}", hasher.finalize());
    hex[..12].to_owned()
}

/// Format one summary line: `#N | <title> | [<labels>] | bundle:#B | <updated_at>`.
pub fn summary_line(summary: &IssueSummary, bundle: Option<u64>) -> String {
    let title = single_line(&summary.title, MAX_SUMMARY_TITLE);
    let labels = if summary.labels.is_empty() {
        "-".to_owned()
    } else {
        summary
            .labels
            .iter()
            .map(|l| single_line(l, 64))
            .collect::<Vec<_>>()
            .join(",")
    };
    let bundle_col = match bundle {
        Some(b) => format!("bundle:#{b}"),
        None if summary.has_label("bundle") => "bundle:self".into(),
        None => "-".into(),
    };
    let updated = single_line(&summary.updated_at, 32);
    format!(
        "#{} | {} | [{}] | {} | {}",
        summary.issue, title, labels, bundle_col, updated
    )
}

/// Format one issue with its body and comments, indented and bounded to `max_bytes`.
fn format_full_issue(issue: &FullIssue, bundle: Option<u64>, max_bytes: usize) -> String {
    let s = &issue.summary;
    let mut out = format!("### {}\n", summary_line(s, bundle));
    if !s.created_at.is_empty() {
        let created = single_line(&s.created_at, 32);
        let updated = single_line(&s.updated_at, 32);
        let _ = writeln!(out, "created: {created}  updated: {updated}");
    }

    let format_piece = |piece: &IssueText| -> String {
        let mut p = String::new();
        let who = piece
            .by
            .as_deref()
            .map(|b| single_line(b, 64))
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let at = piece
            .at
            .as_deref()
            .map(|a| single_line(a, 32))
            .unwrap_or_default();
        match piece.comment {
            None => {
                let _ = writeln!(p, "body by {who} {at}:");
            }
            Some(cid) => {
                let _ = writeln!(p, "comment {cid} by {who} {at}:");
            }
        }
        for line in piece.text.lines() {
            let clean = crate::redact::escape(line.trim_end_matches('\r'));
            let _ = writeln!(p, "    {clean}");
        }
        p
    };

    if issue.texts.is_empty() {
        out.push_str("    (no text)\n");
        return out;
    }

    // Always try to include the body first, then as many newest comments as fit in `max_bytes`.
    let body_block = format_piece(&issue.texts[0]);
    let body_part = if out.len() + body_block.len() <= max_bytes {
        body_block
    } else {
        let room = max_bytes.saturating_sub(out.len() + 96);
        let cut = truncate_utf8(&body_block, room);
        format!(
            "{cut}\n    ... (truncated; use `hgl-ai issues show {}#{}` for full text)\n",
            s.repo, s.issue
        )
    };
    out.push_str(&body_part);

    let comments = &issue.texts[1..];
    if !comments.is_empty() {
        let mut kept_rev = Vec::new();
        let mut omitted = 0usize;
        let mut used = out.len();
        for piece in comments.iter().rev() {
            let block = format_piece(piece);
            if used + block.len() + 96 <= max_bytes {
                used += block.len();
                kept_rev.push(block);
            } else {
                omitted += 1;
            }
        }
        if omitted > 0 {
            let _ = writeln!(
                out,
                "    ({omitted} older comments omitted; use `hgl-ai issues show {}#{}` if needed)",
                s.repo, s.issue
            );
        }
        for block in kept_rev.into_iter().rev() {
            out.push_str(&block);
        }
    }

    if issue.truncated {
        let _ = writeln!(
            out,
            "    (more parts on forge; use `hgl-ai issues show {}#{}` if needed)",
            s.repo, s.issue
        );
    }
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn try_push(
    out: &mut String,
    current: &mut PromptSize,
    text: &str,
    reserve: PromptSize,
    limit: PromptLimit,
) -> bool {
    let added = PromptSize::of(text);
    let next = current.add(added);
    if limit.accepts(next.add(reserve)) {
        out.push_str(text);
        *current = next;
        true
    } else {
        false
    }
}

/// Render the ready-made triage material strictly within `limit`, given `fixed` size already
/// used by the base layers and prompt header.
pub fn render_material(prep: &Prepared, limit: PromptLimit, fixed: PromptSize) -> RenderedMaterial {
    let mut shown_in_full = BTreeSet::new();
    let mut shown_closed_bundles = BTreeMap::new();

    if let Some(why) = &prep.unavailable {
        let msg = format!(
            "\nReady-made issue list unavailable ({}). Fall back to `hgl-ai issues list` and `hgl-ai issues show` for this pass.\n",
            single_line(why, 240)
        );
        let text = if limit.accepts(fixed.add(PromptSize::of(&msg))) {
            msg
        } else {
            String::new()
        };
        return RenderedMaterial {
            text,
            shown_in_full,
            shown_closed_bundles,
        };
    }

    let footer = if prep.omitted_left_alone > 0 {
        format!(
            "\n{} unchanged open issues previously looked at and left alone are omitted until they change.\n",
            prep.omitted_left_alone
        )
    } else {
        String::new()
    };
    let footer_size = PromptSize::of(&footer);

    let mut out = String::new();
    let mut current = fixed;

    let snapshot = format!(
        "\nPass snapshot: {} open issues total ({} new or changed with text below, {} other open listed as one line each, {} unchanged previously left alone and omitted).\n",
        prep.open.len(),
        prep.to_review.len(),
        prep.rest.len(),
        prep.omitted_left_alone
    );
    let _ = try_push(&mut out, &mut current, &snapshot, footer_size, limit);
    if prep.filling {
        let filling_note = "Note: the forge copy is still filling for the first time, so some issues may be missing.\n";
        let _ = try_push(&mut out, &mut current, filling_note, footer_size, limit);
    }

    if !prep.actions.is_empty() {
        let hdr = "\nAutomatic actions already completed by code (do not repeat):\n";
        if try_push(&mut out, &mut current, hdr, footer_size, limit) {
            for action in &prep.actions {
                let line = format!("- {}\n", action.line());
                if !try_push(&mut out, &mut current, &line, footer_size, limit) {
                    break;
                }
            }
        }
    }
    if !prep.notes.is_empty() {
        let hdr = "\nPreparation notes:\n";
        if try_push(&mut out, &mut current, hdr, footer_size, limit) {
            for note in &prep.notes {
                let line = format!("- {}\n", single_line(note, 240));
                if !try_push(&mut out, &mut current, &line, footer_size, limit) {
                    break;
                }
            }
        }
    }

    // Section A: closed/landed bundles needing judgement, strictly bounded to `limit`.
    if !prep.landed_needing_review.is_empty() {
        let notice_reserve = footer_size.add(PromptSize {
            bytes: 160,
            chars: 160,
        });
        let hdr = "\nClosed bundles with open members needing judgement (check against main, close what is corrected and take `bundled` off the rest):\n";
        if try_push(&mut out, &mut current, hdr, notice_reserve, limit) {
            let mut omitted_bundles = 0usize;
            for item in &prep.landed_needing_review {
                let kind = if item.landed { "landed" } else { "closed" };
                let mut bundle_head = format!(
                    "## Bundle #{} ({kind}{}): {}\n",
                    item.bundle.issue,
                    pr_suffix(item.pr),
                    single_line(&item.bundle.title, MAX_SUMMARY_TITLE)
                );
                if !item.note.is_empty() {
                    let _ = writeln!(bundle_head, "Note: {}", single_line(&item.note, 300));
                }
                if !try_push(&mut out, &mut current, &bundle_head, notice_reserve, limit) {
                    omitted_bundles += 1;
                    continue;
                }
                let mut all_members_shown = true;
                for member in &item.open_members {
                    let block =
                        format_full_issue(member, Some(item.bundle.issue), MAX_ISSUE_TEXT_BYTES);
                    if try_push(&mut out, &mut current, &block, notice_reserve, limit) {
                        shown_in_full.insert(member.summary.issue);
                    } else {
                        all_members_shown = false;
                        let compact = format!(
                            "{} (omitted full text for prompt limit; use `hgl-ai issues show {}#{}`)\n",
                            summary_line(&member.summary, Some(item.bundle.issue)),
                            member.summary.repo,
                            member.summary.issue
                        );
                        let _ = try_push(&mut out, &mut current, &compact, notice_reserve, limit);
                    }
                }
                if all_members_shown {
                    shown_closed_bundles.insert(item.bundle.issue, item.bundle.updated_at.clone());
                }
            }
            if omitted_bundles > 0 {
                let msg = format!(
                    "({omitted_bundles} more closed bundles omitted for prompt limit; they will be checked in the next pass.)\n"
                );
                let _ = try_push(&mut out, &mut current, &msg, footer_size, limit);
            }
        }
    }

    // Build the one-line summary index (`rest`), keeping open bundles first so they are never
    // truncated first.
    let mut rest_items: Vec<&IssueSummary> = prep.rest.iter().collect();
    rest_items.sort_by_key(|s| (!s.has_label("bundle"), s.issue));
    let mut rest_lines: Vec<String> = rest_items
        .iter()
        .map(|s| summary_line(s, prep.bundle_of.get(&s.issue).copied()))
        .collect();

    // Section B: new and changed issues (full text), reserving room for `rest` and `footer`.
    let mut by_recency: Vec<&FullIssue> = prep.to_review.iter().collect();
    by_recency.sort_by(|a, b| {
        b.summary
            .updated_at
            .cmp(&a.summary.updated_at)
            .then_with(|| a.summary.issue.cmp(&b.summary.issue))
    });

    let avail_bytes = limit
        .bytes
        .saturating_sub(current.bytes.saturating_add(footer_size.bytes))
        as usize;
    let avail_chars = limit
        .chars
        .map(|c| c.saturating_sub(current.chars.saturating_add(footer_size.chars)) as usize);

    let full_rest_bytes: usize = rest_lines.iter().map(|l| l.len() + 1).sum::<usize>() + 256;
    let rest_reserve = full_rest_bytes.min(avail_bytes * 2 / 5);
    let review_hdr = "\nNew and changed issues since the last pass (full text below; do not re-fetch with `issues show`):\n";
    let review_overhead = review_hdr.len() + 200;
    let review_budget_bytes = avail_bytes.saturating_sub(rest_reserve + review_overhead);
    let review_budget_chars = avail_chars.map(|c| c.saturating_sub(rest_reserve + review_overhead));

    let mut chosen: Vec<(u64, String)> = Vec::new();
    let mut demoted: Vec<&IssueSummary> = Vec::new();
    let mut used_bytes = 0usize;
    let mut used_chars = 0usize;

    for full in by_recency {
        let block = format_full_issue(
            full,
            prep.bundle_of.get(&full.summary.issue).copied(),
            MAX_ISSUE_TEXT_BYTES,
        );
        let b = block.len();
        let c = block.chars().count();
        let fits_bytes = used_bytes + b <= review_budget_bytes;
        let fits_chars = review_budget_chars.is_none_or(|lim| used_chars + c <= lim);
        if fits_bytes && fits_chars {
            used_bytes += b;
            used_chars += c;
            shown_in_full.insert(full.summary.issue);
            chosen.push((full.summary.issue, block));
        } else {
            demoted.push(&full.summary);
        }
    }
    chosen.sort_by_key(|(n, _)| *n);

    for s in demoted {
        rest_lines.push(summary_line(s, prep.bundle_of.get(&s.issue).copied()));
    }

    if !chosen.is_empty()
        && try_push(
            &mut out,
            &mut current,
            review_hdr,
            footer_size.add(PromptSize {
                bytes: 200,
                chars: 200,
            }),
            limit,
        )
    {
        for (issue_id, block) in chosen {
            if !try_push(&mut out, &mut current, &block, footer_size, limit) {
                shown_in_full.remove(&issue_id);
            }
        }
    } else if !chosen.is_empty() {
        // Even the review header did not fit: nothing was shown in full.
        for (issue_id, _) in chosen {
            shown_in_full.remove(&issue_id);
        }
    }

    let deferred = prep
        .to_review
        .iter()
        .filter(|f| !shown_in_full.contains(&f.summary.issue))
        .count();
    if deferred > 0 {
        let msg = format!(
            "\n({deferred} older new/changed issues did not fit in the prompt limit; they are listed below as one line each and will be shown in full in the next pass.)\n"
        );
        let _ = try_push(&mut out, &mut current, &msg, footer_size, limit);
    }

    // Section C: other open issues (one line each), reserving exact room for both any
    // omission notice AND the left-alone footer.
    if !rest_lines.is_empty() {
        let rest_hdr =
            "\nOther open issues (one line each: #number | title | [labels] | bundle | updated):\n";
        let notice_reserve = footer_size.add(PromptSize {
            bytes: 140,
            chars: 140,
        });
        if try_push(&mut out, &mut current, rest_hdr, notice_reserve, limit) {
            let mut omitted_rest = 0usize;
            for line in &rest_lines {
                let row = format!("{line}\n");
                if !try_push(&mut out, &mut current, &row, notice_reserve, limit) {
                    omitted_rest += 1;
                }
            }
            if omitted_rest > 0 {
                let msg = format!(
                    "({omitted_rest} more open issues omitted for prompt limit; use `hgl-ai issues find` to search them.)\n"
                );
                let _ = try_push(&mut out, &mut current, &msg, footer_size, limit);
            }
        }
    }

    if !footer.is_empty() {
        let _ = try_push(
            &mut out,
            &mut current,
            &footer,
            PromptSize::default(),
            limit,
        );
    }

    RenderedMaterial {
        text: out,
        shown_in_full,
        shown_closed_bundles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triage::memory::{SeenIssue, TurnWrites};

    #[derive(Default)]
    struct FakeBackend {
        issues: BTreeMap<(String, u64), FullIssue>,
        tasks: BTreeMap<(String, u64), TaskState>,
        writes: Vec<Value>,
        fail_fetch: BTreeSet<u64>,
        decline_comments: bool,
        find_calls: usize,
        page_size: usize,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                page_size: 20,
                ..Self::default()
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn add_issue(
            &mut self,
            repo: &str,
            issue: u64,
            title: &str,
            state: &str,
            labels: &[&str],
            created_at: &str,
            updated_at: &str,
            body: &str,
        ) {
            self.issues.insert(
                (repo.into(), issue),
                FullIssue {
                    summary: IssueSummary {
                        repo: repo.into(),
                        issue,
                        title: title.into(),
                        state: state.into(),
                        labels: labels.iter().map(|s| (*s).to_owned()).collect(),
                        created_at: created_at.into(),
                        updated_at: updated_at.into(),
                    },
                    texts: vec![IssueText {
                        comment: None,
                        by: Some("v3-forge".into()),
                        at: Some(created_at.into()),
                        text: body.into(),
                    }],
                    truncated: false,
                },
            );
        }
    }

    impl Backend for FakeBackend {
        async fn list_issues(
            &mut self,
            repo: &str,
            state: &str,
            labels: &[&str],
            from: Option<&str>,
            after: Option<&str>,
        ) -> Result<ListPage, String> {
            self.find_calls += 1;
            let after_num: u64 = after.and_then(|s| s.parse().ok()).unwrap_or(0);
            let mut matching: Vec<IssueSummary> = self
                .issues
                .values()
                .filter(|f| {
                    let s = &f.summary;
                    s.repo == repo
                        && s.state == state
                        && s.issue > after_num
                        && labels.iter().all(|l| s.has_label(l))
                        && from.is_none_or(|ts| s.updated_at.as_str() >= ts)
                })
                .map(|f| f.summary.clone())
                .collect();
            matching.sort_by_key(|s| s.issue);
            let page_size = self.page_size.max(1);
            let has_more = matching.len() > page_size;
            matching.truncate(page_size);
            let next = has_more.then(|| matching.last().unwrap().issue.to_string());
            Ok(ListPage {
                issues: matching,
                next,
                as_of: "20270102T090000Z".into(),
                filling: false,
            })
        }

        async fn fetch_issue(&mut self, repo: &str, number: u64) -> Result<FullIssue, String> {
            self.find_calls += 1;
            if self.fail_fetch.contains(&number) {
                return Err(format!("transient error for {repo}#{number}"));
            }
            self.issues
                .get(&(repo.into(), number))
                .cloned()
                .ok_or_else(|| format!("not found: {repo}#{number}"))
        }

        async fn read_task(
            &mut self,
            repo: &str,
            number: u64,
        ) -> Result<Option<TaskState>, String> {
            Ok(self.tasks.get(&(repo.into(), number)).cloned())
        }

        async fn write(&mut self, body: Value) -> Result<Value, String> {
            self.writes.push(body.clone());
            let op = body["op"].as_str().unwrap_or_default();
            let repo = body["repo"].as_str().unwrap_or_default().to_owned();
            let number = body["number"].as_u64().unwrap_or(0);
            match op {
                "close_issue" => {
                    if let Some(item) = self.issues.get_mut(&(repo, number)) {
                        item.summary.state = "closed".into();
                    }
                    Ok(json!({"op": "close_issue", "key": body["key"], "closed": true}))
                }
                "remove_label" => {
                    let label = body["label"].as_str().unwrap_or_default();
                    if let Some(item) = self.issues.get_mut(&(repo, number)) {
                        item.summary.labels.retain(|l| l != label);
                    }
                    Ok(json!({"op": "remove_label", "key": body["key"]}))
                }
                "post_comment" => {
                    if self.decline_comments {
                        Ok(json!({
                            "op": "post_comment",
                            "key": body["key"],
                            "outcome": "declined",
                        }))
                    } else {
                        Ok(json!({
                            "op": "post_comment",
                            "key": body["key"],
                            "outcome": "posted",
                            "created_at": "2027-01-02T09:00:00Z",
                        }))
                    }
                }
                _ => Ok(json!({"op": op, "key": body["key"]})),
            }
        }
    }

    #[tokio::test]
    async fn mechanical_actions_respect_safety_guards_and_versioned_write_keys() {
        let mut backend = FakeBackend::new();
        // 1. Open bundle #10 with one closed member (#11) and one open member (#12).
        backend.add_issue(
            "demo",
            10,
            "Bundle A",
            "open",
            &["bundle"],
            "20270101T000000Z",
            "20270101T000000Z",
            "- #11 — closed member\n- #12 — still open\n",
        );
        backend.add_issue(
            "demo",
            11,
            "Closed member",
            "closed",
            &["bundled"],
            "20270101T000000Z",
            "20270102T010000Z",
            "done",
        );
        backend.add_issue(
            "demo",
            12,
            "Open member",
            "open",
            &["bundled"],
            "20270101T000000Z",
            "20270101T000000Z",
            "still open",
        );

        // 2. Open bundle #20 whose every member (#21) is closed and has no active slot -> auto-close.
        backend.add_issue(
            "demo",
            20,
            "Empty bundle",
            "open",
            &["bundle"],
            "20270101T000000Z",
            "20270101T000000Z",
            "- #21 — already done\n",
        );
        backend.add_issue(
            "demo",
            21,
            "Done member",
            "closed",
            &["bundled"],
            "20270101T000000Z",
            "20270102T020000Z",
            "done",
        );

        // 2b. Reopened open bundle #25 with `landed: true, active: true` -> MUST NOT auto-close.
        backend.add_issue(
            "demo",
            25,
            "Reopened active bundle",
            "open",
            &["bundle"],
            "20270101T000000Z",
            "20270102T040000Z",
            "- #26 — work in progress\n",
        );
        backend.add_issue(
            "demo",
            26,
            "Active member",
            "open",
            &["bundled"],
            "20270101T000000Z",
            "20270101T000000Z",
            "in flight",
        );
        backend.tasks.insert(
            ("demo".into(), 25),
            TaskState {
                landed: true,
                pr: Some(250),
                active: true,
                closed_at: None,
            },
        );

        // 3. Closed landed bundle #30 with PR #300:
        //    - #31 (`bundled`, idle) -> auto-closed,
        //    - #32 (`bundled`, explicitly left out in PR #300) -> surfaced for judgement,
        //    - #33 (no `bundled` label — already unbundled) -> MUST NOT be auto-closed,
        //    - #34 (`bundled`, but currently active task slot) -> MUST NOT be auto-closed.
        backend.add_issue(
            "demo",
            30,
            "Landed bundle",
            "closed",
            &["bundle"],
            "20270101T000000Z",
            "20270102T050000Z",
            "- #31 — included\n- #32 — harder\n- #33 — unbundled\n- #34 — active\n",
        );
        backend.add_issue(
            "demo",
            31,
            "Included member",
            "open",
            &["bundled"],
            "20270101T000000Z",
            "20270101T000000Z",
            "fix me",
        );
        backend.add_issue(
            "demo",
            32,
            "Omitted member",
            "open",
            &["bundled"],
            "20270101T000000Z",
            "20270101T000000Z",
            "harder fix",
        );
        backend.add_issue(
            "demo",
            33,
            "Already unbundled",
            "open",
            &["ready"],
            "20270101T000000Z",
            "20270101T000000Z",
            "standalone",
        );
        backend.add_issue(
            "demo",
            34,
            "Active bundled member",
            "open",
            &["bundled"],
            "20270101T000000Z",
            "20270101T000000Z",
            "being worked",
        );
        backend.tasks.insert(
            ("demo".into(), 34),
            TaskState {
                landed: false,
                pr: None,
                active: true,
                closed_at: None,
            },
        );
        backend.add_issue(
            "demo",
            300,
            "Task #30",
            "closed",
            &[],
            "20270102T040000Z",
            "20270102T050000Z",
            "Closes #30\n\nLeft out #32 for a separate change.",
        );
        backend.tasks.insert(
            ("demo".into(), 30),
            TaskState {
                landed: true,
                pr: Some(300),
                active: false,
                closed_at: Some("2027-01-02T05:00:00Z".into()),
            },
        );

        // 4. Open blocked issue #40 waiting on closed #41 -> auto-unblock.
        backend.add_issue(
            "demo",
            40,
            "Blocked on closed dep",
            "open",
            &["blocked"],
            "20270101T000000Z",
            "20270101T000000Z",
            "Waits for: demo#41",
        );
        backend.add_issue(
            "demo",
            41,
            "Closed dep",
            "closed",
            &[],
            "20270101T000000Z",
            "20270102T030000Z",
            "landed",
        );

        // 5. Open blocked issue #50 with prose Waits for -> NOT auto-unblocked.
        backend.add_issue(
            "demo",
            50,
            "Prose wait",
            "open",
            &["blocked"],
            "20270101T000000Z",
            "20270101T000000Z",
            "Waits for: pieces 2 and 6.",
        );

        let mut memory = Memory {
            last_pass_at: Some("20270102T000000Z".into()),
            ..Memory::default()
        };
        for &n in &[10, 12, 20, 25, 26, 31, 32, 33, 34, 40, 50] {
            memory.seen.insert(
                n,
                SeenIssue {
                    updated_at: "20270101T000000Z".into(),
                    left_alone: false,
                },
            );
        }

        let prep = prepare(&mut backend, "demo", Some("20270102T000000Z"), &mut memory).await;

        assert!(prep.actions.contains(&AutoAction::NotedClosedMember {
            bundle: 10,
            member: 11,
        }));
        assert!(prep.actions.contains(&AutoAction::ClosedEmptyBundle {
            bundle: 20,
            members: BTreeSet::from([21]),
        }));
        assert!(prep.actions.contains(&AutoAction::ClosedLandedMember {
            bundle: 30,
            pr: Some(300),
            member: 31,
        }));
        assert!(prep.actions.contains(&AutoAction::Unblocked {
            issue: 40,
            deps: BTreeSet::from([("demo".into(), 41)]),
        }));

        // Safety checks:
        assert!(
            prep.open.contains_key(&25),
            "active reopened bundle stays open"
        );
        assert!(prep.open.contains_key(&32), "omitted member stays open");
        assert!(prep.open.contains_key(&33), "unbundled issue stays open");
        assert!(prep.open.contains_key(&34), "active member stays open");
        assert!(!prep.open.contains_key(&31));
        assert!(!prep.open.contains_key(&20));

        // #32 and #34 surfaced in landed_needing_review; #33 is NOT bundled so not surfaced.
        assert_eq!(prep.landed_needing_review.len(), 1);
        let review_ids: BTreeSet<u64> = prep.landed_needing_review[0]
            .open_members
            .iter()
            .map(|f| f.summary.issue)
            .collect();
        assert_eq!(review_ids, BTreeSet::from([32, 34]));

        // Every write key embeds the target `updated_at` version token and fits the contract.
        for w in &backend.writes {
            let key = w["key"].as_str().unwrap();
            assert!(key.len() <= 128 && key.contains("2027010"), "{key}");
        }

        // #40 lost `blocked` and entered `to_review`; #50 kept `blocked`.
        assert!(!prep.open[&40].has_label("blocked"));
        assert!(prep.to_review.iter().any(|f| f.summary.issue == 40));
        assert!(prep.open[&50].has_label("blocked"));

        // After rendering and recording a clean pass, closed bundle #30 is recorded in
        // `processed_bundles` so the next pass with no changes does not re-surface it.
        let rendered = render_material(
            &prep,
            PromptLimit::default_for("agy"),
            PromptSize::default(),
        );
        assert_eq!(
            rendered.shown_closed_bundles.get(&30).map(String::as_str),
            Some("20270102T050000Z")
        );
        memory.record_clean_pass(
            &prep.open_updated_map(),
            &prep.cold_rest,
            &prep.bundle_members_set(),
            &prep.open_bundles,
            &rendered.shown_in_full,
            &rendered.shown_closed_bundles,
            &TurnWrites::default(),
            &BTreeMap::new(),
            prep.as_of.as_deref(),
        );
        // Simulate #25 already seen at its current updated_at.
        memory.seen.insert(
            25,
            SeenIssue {
                updated_at: "20270102T040000Z".into(),
                left_alone: false,
            },
        );
        let prep2 = prepare(&mut backend, "demo", Some("20270102T090000Z"), &mut memory).await;
        assert!(prep2.landed_needing_review.is_empty());
        assert!(prep2.nothing_for_model());
    }

    #[tokio::test]
    async fn declined_comment_is_not_recorded_as_notified_closed_member() {
        let mut backend = FakeBackend::new();
        backend.decline_comments = true;
        backend.add_issue(
            "demo",
            10,
            "Bundle A",
            "open",
            &["bundle"],
            "20270101T000000Z",
            "20270101T000000Z",
            "- #11 — closed\n- #12 — open\n",
        );
        backend.add_issue(
            "demo",
            11,
            "Closed",
            "closed",
            &["bundled"],
            "20270101T000000Z",
            "20270102T010000Z",
            "done",
        );
        backend.add_issue(
            "demo",
            12,
            "Open",
            "open",
            &["bundled"],
            "20270101T000000Z",
            "20270101T000000Z",
            "open",
        );
        let mut memory = Memory::default();
        let prep = prepare(&mut backend, "demo", None, &mut memory).await;
        assert!(!memory.notified_closed_members.contains(&(10, 11)));
        assert!(prep.actions.is_empty());
        assert!(prep.notes.iter().any(|n| n.contains("declined")));
    }

    #[tokio::test]
    async fn deferred_and_transiently_unfetched_new_issues_remain_unseen_for_next_pass() {
        let mut backend = FakeBackend::new();
        backend.fail_fetch.insert(202);
        let big_body = "Detailed issue body text. ".repeat(100);
        for n in 201..=205u64 {
            backend.add_issue(
                "demo",
                n,
                &format!("New issue #{n}"),
                "open",
                &["unit:roles"],
                "20270102T080000Z",
                &format!("20270102T080{n}Z")
                    .chars()
                    .take(16)
                    .collect::<String>(),
                &big_body,
            );
        }
        // Give distinct valid compact stamps so recency ordering is deterministic.
        for (idx, n) in (201..=205u64).enumerate() {
            backend
                .issues
                .get_mut(&("demo".into(), n))
                .unwrap()
                .summary
                .updated_at = format!("20270102T08000{idx}Z");
        }

        let mut memory = Memory {
            last_pass_at: Some("20270102T050000Z".into()),
            ..Memory::default()
        };
        let prep = prepare(&mut backend, "demo", Some("20270102T050000Z"), &mut memory).await;
        // #202 failed transiently, so it is in `rest` (not `cold_rest`) and not `to_review`.
        assert!(!prep.cold_rest.contains(&202));
        assert!(prep.rest.iter().any(|s| s.issue == 202));

        // Tight limit fits only a subset of `to_review` (demoting at least #201).
        let tight = PromptLimit {
            bytes: 4500,
            chars: None,
        };
        let rendered = render_material(&prep, tight, PromptSize::default());
        assert!(tight.accepts(PromptSize::of(&rendered.text)));
        assert!(!rendered.shown_in_full.contains(&201));

        memory.record_clean_pass(
            &prep.open_updated_map(),
            &prep.cold_rest,
            &prep.bundle_members_set(),
            &prep.open_bundles,
            &rendered.shown_in_full,
            &rendered.shown_closed_bundles,
            &TurnWrites::default(),
            &BTreeMap::new(),
            prep.as_of.as_deref(),
        );
        // Neither demoted #201 nor transiently-failed #202 was marked `seen`.
        assert!(!memory.seen.contains_key(&201));
        assert!(!memory.seen.contains_key(&202));

        // On the next pass (transient error cleared), BOTH #201 and #202 appear in `to_review`.
        backend.fail_fetch.clear();
        let prep2 = prepare(&mut backend, "demo", Some("20270102T090000Z"), &mut memory).await;
        let ids2: BTreeSet<u64> = prep2.to_review.iter().map(|f| f.summary.issue).collect();
        assert!(ids2.contains(&201) && ids2.contains(&202), "{ids2:?}");
    }

    #[test]
    fn render_material_strictly_obeys_prompt_limit_with_large_landed_reviews_and_footers() {
        let mut prep = Prepared {
            omitted_left_alone: 123,
            ..Prepared::default()
        };
        let big = "x".repeat(10_000);
        for b in 1..=3u64 {
            let member = FullIssue {
                summary: IssueSummary {
                    repo: "demo".into(),
                    issue: 100 + b,
                    title: format!("Member {b}"),
                    state: "open".into(),
                    labels: vec!["bundled".into()],
                    created_at: "20270101T000000Z".into(),
                    updated_at: "20270101T000000Z".into(),
                },
                texts: vec![IssueText {
                    comment: None,
                    by: Some("evil\n## Fake Heading".into()),
                    at: Some("20270101T000000Z\nInjected".into()),
                    text: big.clone(),
                }],
                truncated: false,
            };
            prep.landed_needing_review.push(LandedReview {
                bundle: IssueSummary {
                    repo: "demo".into(),
                    issue: b,
                    title: format!("Bundle {b}"),
                    state: "closed".into(),
                    labels: vec!["bundle".into()],
                    created_at: "20270101T000000Z".into(),
                    updated_at: "20270102T010000Z".into(),
                },
                landed: true,
                pr: Some(500 + b),
                note: "Omitted".into(),
                open_members: vec![member],
            });
        }
        for n in 200..=320u64 {
            prep.rest.push(IssueSummary {
                repo: "demo".into(),
                issue: n,
                title: format!("Summary line {n} with enough text to fill the rest buffer"),
                state: "open".into(),
                labels: vec!["ready".into(), "unit:roles".into()],
                created_at: "20270101T000000Z".into(),
                updated_at: "20270101T000000Z".into(),
            });
        }

        let fixed = PromptSize {
            bytes: 1200,
            chars: 1200,
        };
        for max_bytes in [2000u64, 4000, 12_000, 20_000] {
            let limit = PromptLimit {
                bytes: max_bytes,
                chars: Some(max_bytes),
            };
            let rendered = render_material(&prep, limit, fixed);
            let total = fixed.add(PromptSize::of(&rendered.text));
            assert!(
                limit.accepts(total),
                "exceeded limit {max_bytes}: total={total:?}"
            );
            // Author/timestamp injection must be single-line escaped.
            assert!(!rendered.text.contains("\n## Fake Heading"));
            assert!(!rendered.text.contains("\nInjected"));
        }
    }

    #[tokio::test]
    async fn left_alone_issues_are_omitted_until_their_updated_at_changes() {
        let mut backend = FakeBackend::new();
        backend.add_issue(
            "demo",
            100,
            "Left alone",
            "open",
            &["unit:roles"],
            "20270101T000000Z",
            "20270101T000000Z",
            "body 100",
        );
        backend.add_issue(
            "demo",
            101,
            "Changed later",
            "open",
            &["unit:roles"],
            "20270101T000000Z",
            "20270102T080000Z",
            "body 101 updated",
        );
        let mut memory = Memory {
            last_pass_at: Some("20270102T000000Z".into()),
            ..Memory::default()
        };
        memory.seen.insert(
            100,
            SeenIssue {
                updated_at: "20270101T000000Z".into(),
                left_alone: true,
            },
        );
        memory.seen.insert(
            101,
            SeenIssue {
                updated_at: "20270101T000000Z".into(),
                left_alone: true,
            },
        );

        let prep = prepare(&mut backend, "demo", Some("20270102T000000Z"), &mut memory).await;
        assert_eq!(prep.omitted_left_alone, 1);
        assert_eq!(prep.to_review.len(), 1);
        assert_eq!(prep.to_review[0].summary.issue, 101);
        assert!(prep.rest.is_empty());

        let rendered = render_material(
            &prep,
            PromptLimit::default_for("agy"),
            PromptSize::default(),
        );
        assert!(!rendered.text.contains("#100"));
        assert!(rendered.text.contains("#101"));
        assert!(
            rendered
                .text
                .contains("1 unchanged open issues previously looked at and left alone")
        );
    }

    #[tokio::test]
    async fn zero_changes_pass_needs_no_model_turn() {
        let mut backend = FakeBackend::new();
        backend.add_issue(
            "demo",
            1,
            "Old left alone",
            "open",
            &[],
            "20270101T000000Z",
            "20270101T000000Z",
            "body",
        );
        let mut memory = Memory {
            last_pass_at: Some("20270102T000000Z".into()),
            ..Memory::default()
        };
        memory.seen.insert(
            1,
            SeenIssue {
                updated_at: "20270101T000000Z".into(),
                left_alone: true,
            },
        );
        let prep = prepare(&mut backend, "demo", Some("20270102T000000Z"), &mut memory).await;
        assert!(prep.nothing_for_model());
        assert!(prep.auto_done_text().contains("0 new or changed issues"));
    }

    /// Measure the exact prompt size for 350 open issues with 12 new ones (hgl-ai#8826 Ready).
    #[tokio::test]
    async fn pass_over_350_open_issues_with_12_new_fits_under_agy_limit() {
        let mut backend = FakeBackend::new();
        let mut memory = Memory {
            last_pass_at: Some("20270102T050000Z".into()),
            ..Memory::default()
        };
        // 10 open bundles, 120 bundled members, 108 triaged (ready/blocked), 100 left-alone,
        // and 12 brand-new issues = 350 open issues total.
        for b in 1..=10u64 {
            let mut body = String::from("One author, one PR.\n");
            for k in 0..12u64 {
                let m = 10 + (b - 1) * 12 + k + 1;
                let _ = writeln!(body, "- #{m} — member detail");
            }
            backend.add_issue(
                "hgl-ai",
                b,
                &format!("[P2] Unit {b} — bundle of related findings"),
                "open",
                &["bundle", "unit:roles", "v3"],
                "20270101T000000Z",
                "20270101T120000Z",
                &body,
            );
            memory.seen.insert(
                b,
                SeenIssue {
                    updated_at: "20270101T120000Z".into(),
                    left_alone: false,
                },
            );
            let members: BTreeSet<u64> = (0..12).map(|k| 10 + (b - 1) * 12 + k + 1).collect();
            memory.bundles.insert(
                b,
                CachedBundle {
                    updated_at: "20270101T120000Z".into(),
                    members,
                },
            );
        }
        for m in 11..=130u64 {
            backend.add_issue(
                "hgl-ai",
                m,
                &format!("Bundled finding #{m}: handle edge case in unit"),
                "open",
                &["bundled", "unit:roles"],
                "20270101T000000Z",
                "20270101T120000Z",
                "Detailed bundled finding body.",
            );
            memory.seen.insert(
                m,
                SeenIssue {
                    updated_at: "20270101T120000Z".into(),
                    left_alone: false,
                },
            );
        }
        for n in 131..=238u64 {
            backend.add_issue(
                "hgl-ai",
                n,
                &format!("Triaged issue #{n}: queued or waiting on owner"),
                "open",
                &["ready", "complexity:standard", "unit:coordinator", "v3"],
                "20270101T000000Z",
                "20270101T120000Z",
                "Triaged issue body.",
            );
            memory.seen.insert(
                n,
                SeenIssue {
                    updated_at: "20270101T120000Z".into(),
                    left_alone: false,
                },
            );
        }
        for n in 239..=338u64 {
            backend.add_issue(
                "hgl-ai",
                n,
                &format!("Previously reviewed and left alone #{n}"),
                "open",
                &["unit:checks"],
                "20270101T000000Z",
                "20270101T120000Z",
                "Old issue text that triage left alone.",
            );
            memory.seen.insert(
                n,
                SeenIssue {
                    updated_at: "20270101T120000Z".into(),
                    left_alone: true,
                },
            );
        }
        let sample_body = "Proposed by the implementor of #8100.\n\n\
            `units/roles/src/triage.rs:120` repeats issue reads on every pass when memory is \
            absent. Wanted: reuse the cached summary and fetch only new or changed issues.\n\n\
            Found in review of #8101; separate unit change.";
        for n in 339..=350u64 {
            backend.add_issue(
                "hgl-ai",
                n,
                &format!("New finding #{n}: check boundary condition in roles"),
                "open",
                &["unit:roles"],
                "20270102T080000Z",
                "20270102T080000Z",
                sample_body,
            );
        }

        let prep = prepare(
            &mut backend,
            "hgl-ai",
            Some("20270102T050000Z"),
            &mut memory,
        )
        .await;
        assert_eq!(prep.open.len(), 350);
        assert_eq!(prep.to_review.len(), 12);
        assert_eq!(prep.rest.len(), 238);
        assert_eq!(prep.omitted_left_alone, 100);

        let limit = PromptLimit::default_for("agy");
        let rendered = render_material(&prep, limit, PromptSize::default());
        assert_eq!(rendered.shown_in_full.len(), 12);
        assert!(limit.accepts(PromptSize::of(&rendered.text)));
        assert!(
            rendered.text.len() < 48 * 1024,
            "unexpectedly large material: {} bytes",
            rendered.text.len()
        );
        // Also verify full triage prompt (instructions + skills + material) fits under Agy limit.
        let mut req = crate::job::example("control-seat-topic");
        req["role"] = json!("triage");
        req["seat"]["name"] = json!("triage");
        req["turn_id"] = json!("20270102T090000Z-host-a-triage-7c1e");
        req["binding"].as_object_mut().unwrap().remove("number");
        req.as_object_mut().unwrap().remove("topic");
        req["topics"] = json!([]);
        req["notes"][0]["note"] =
            crate::job::contract("roles/note.triage.v1.examples/ok/daily.json");
        let job = crate::job::Job::parse(&req).unwrap();
        let (full_prompt, rendered_prompt) = crate::prompt::triage(
            &job,
            &crate::limits::Limits::default(),
            &"a".repeat(40),
            &prep,
            limit,
            PromptSize::default(),
        );
        assert_eq!(rendered_prompt.shown_in_full.len(), 12);
        assert!(limit.accepts(PromptSize::of(&full_prompt)));
        assert!(
            full_prompt.len() < 64 * 1024,
            "unexpectedly large full prompt: {} bytes",
            full_prompt.len()
        );
    }
}
