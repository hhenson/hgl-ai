//! Pre-pass triage preparation (hgl-ai#8826):
//! 1. Fetch open issues and recently closed bundles from the forge copy (`req.forge.find` v2).
//! 2. Perform mechanical cleanup that needs no judgement:
//!    - closed members of an open bundle (comment on the bundle, or close the bundle when every
//!      listed member is closed and no work is active),
//!    - bundles whose change has landed (close open landed bundle; close still-open members when
//!      the PR leaves none out; surface omitted or unclear members for judgement),
//!    - open blocked issues whose structured `Waits for:` dependencies are all closed (remove
//!      `blocked` and post an explanation).
//! 3. Build ready-made prompt material: full text for new/changed issues, one line each for the
//!    rest, and omit unchanged issues previously looked at and left alone.
use super::{
    memory::{CachedBundle, CachedWaits, Memory, WaitsKind},
    parse::{IssueText, OmissionCheck, bundle_members, pr_omissions, waits_for},
};
use crate::{
    prepared::Bridge,
    redact::single_line,
    relay::{self, FIND, WRITE},
    review::{PromptLimit, PromptSize},
    soft_limit::Control,
};
use hgl_ai_kit::{Reply, State, hub::key_token};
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

/// A closed bundle that still has open members requiring human/model judgement against `main`.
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

/// Rendered prompt section plus the exact set of issues whose full text was included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedMaterial {
    pub text: String,
    pub shown_in_full: BTreeSet<u64>,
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
        parse_reply_value(&line)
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
        let mut after: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut summary: Option<IssueSummary> = None;
        let mut texts: Vec<IssueText> = Vec::new();
        let mut carry = false;
        let mut truncated = false;

        for page in 0..MAX_ISSUE_PAGES {
            if self.control.ended().is_some() {
                return Err("the turn ended".into());
            }
            let mut body = json!({"issue": {"repo": repo, "number": number}});
            if let Some(cursor) = &after {
                body["after"] = json!(cursor);
            }
            let value = self.send_find(body).await?;
            let issue = value
                .get("issue")
                .filter(|v| v.is_object())
                .ok_or_else(|| format!("{repo}#{number}: reply has no issue"))?;
            if summary.is_none() {
                summary = Some(parse_summary(issue)?);
            }
            let parts = issue["texts"]
                .as_array()
                .ok_or_else(|| format!("{repo}#{number}: issue has no texts"))?;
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

        let summary = summary.ok_or_else(|| format!("{repo}#{number}: empty issue reply"))?;
        Ok(FullIssue {
            summary,
            texts,
            truncated,
        })
    }

    async fn read_task(&mut self, repo: &str, number: u64) -> Result<Option<TaskState>, String> {
        let token = key_token(repo).map_err(|e| single_line(&e.to_string(), 200))?;
        let asked = json!({"doc": format!("doc.state.task.{token}.{number}")});
        let line = self
            .control
            .step(relay::own(self.bridge, "read", &asked))
            .await?
            .ok_or_else(|| format!("{repo}#{number}: no answer came for task state"))?;
        parse_task_doc(&line)
    }

    async fn write(&mut self, body: Value) -> Result<Value, String> {
        let asked = json!({"kind": WRITE, "body": body});
        let line = self
            .control
            .step(relay::own(self.bridge, "send", &asked))
            .await?
            .ok_or_else(|| "no answer came from req.forge.write".to_owned())?;
        parse_reply_value(&line)
    }

    fn ended(&self) -> bool {
        self.control.ended().is_some()
    }
}

fn parse_reply_value(line: &[u8]) -> Result<Value, String> {
    let reply: Value =
        serde_json::from_slice(line).map_err(|_| "the answer is no JSON".to_owned())?;
    if let Some(why) = reply["error"].as_str() {
        return Err(single_line(why, 300));
    }
    let Some((_, parsed)) = Reply::of(&reply["ok"]) else {
        return Err("the answer is no reply".into());
    };
    if parsed.state == State::Refused {
        let why = parsed.with_reason().reason.unwrap_or_default();
        return Err(single_line(&why, 300));
    }
    if parsed.state != State::Done {
        return Err("the request did not finish".into());
    }
    parsed
        .value
        .ok_or_else(|| "the reply has no value".to_owned())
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

fn parse_task_doc(line: &[u8]) -> Result<Option<TaskState>, String> {
    let reply: Value = serde_json::from_slice(line).map_err(|_| "bad task doc reply".to_owned())?;
    if let Some(why) = reply["error"].as_str() {
        return Err(single_line(why, 300));
    }
    let ok = &reply["ok"];
    if ok["missing"] == true || !ok["value"].is_object() {
        return Ok(None);
    }
    let v = &ok["value"];
    let landed = v.get("landed").is_some_and(Value::is_object);
    let pr = v
        .pointer("/pr/number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    let active = v.get("slot").is_some_and(Value::is_object)
        || v["pending"].as_array().is_some_and(|a| !a.is_empty());
    let closed_at = v["closed_at"].as_str().map(str::to_owned);
    Ok(Some(TaskState {
        landed,
        pr,
        active,
        closed_at,
    }))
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

        // (b-open) Open bundle whose change has already landed -> close bundle itself, then
        // check its open members in step 3.
        if let Some(ref t) = task
            && t.landed
            && t.closed_at.is_none()
        {
            let comment = format!(
                "Closed automatically: bundle change landed{}.",
                pr_suffix(t.pr)
            );
            let write = json!({
                "op": "close_issue",
                "key": format!("triage-auto:landed-bundle-issue:{b}"),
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
        let mut closed_members = BTreeSet::new();
        let mut all_closed = true;
        for &m in &members {
            if open.contains_key(&m) {
                all_closed = false;
                continue;
            }
            if is_closed(backend, repo, m, &mut fetched, &mut state_cache).await {
                closed_members.insert(m);
            } else {
                all_closed = false;
            }
        }
        if closed_members.is_empty() {
            continue;
        }
        let active = task.as_ref().is_some_and(|t| t.active);
        if all_closed && !active {
            let comment = format!(
                "Closed automatically: every listed member ({}) is closed.",
                format_nums(&closed_members)
            );
            let write = json!({
                "op": "close_issue",
                "key": format!("triage-auto:empty-bundle:{b}"),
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
                        members: closed_members,
                    });
                }
                Err(why) => {
                    prep.notes
                        .push(format!("could not close empty bundle #{b}: {why}"));
                }
            }
        } else {
            for m in closed_members {
                if memory.notified_closed_members.contains(&(b, m)) || backend.ended() {
                    continue;
                }
                let write = json!({
                    "op": "post_comment",
                    "key": format!("triage-auto:closed-member:{b}:{m}"),
                    "repo": repo,
                    "number": b,
                    "body": format!("Triage (automatic): member #{m} is closed."),
                });
                match backend.write(write).await {
                    Ok(_) => {
                        memory.notified_closed_members.insert((b, m));
                        prep.auto_touched.insert(b);
                        prep.actions.push(AutoAction::NotedClosedMember {
                            bundle: b,
                            member: m,
                        });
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
        let still_open: Vec<u64> = members
            .iter()
            .copied()
            .filter(|m| open.contains_key(m))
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
                            let check =
                                pr_omissions(repo, &members, &pr_full.texts, &bundle_full.texts);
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
                    let check = pr_omissions(repo, &members, &[], &bundle_full.texts);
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
                let auto_close = match &omissions {
                    OmissionCheck::None => true,
                    OmissionCheck::Specific(omitted) => !omitted.contains(&m),
                    OmissionCheck::Unclear(_) => false,
                };
                if auto_close {
                    let comment = format!(
                        "Closed automatically: bundle #{} landed{}.",
                        bundle.issue,
                        pr_suffix(pr)
                    );
                    let write = json!({
                        "op": "close_issue",
                        "key": format!("triage-auto:landed-bundle:{}:{m}", bundle.issue),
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
            // Bundle closed without a recorded landing: surface its still-open members for
            // judgement so triage decides whether to remove `bundled` or close them.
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
            if !is_closed(backend, dep_repo, *dep_num, &mut fetched, &mut state_cache).await {
                all_closed = false;
                break;
            }
        }
        if !all_closed {
            continue;
        }
        let digest = deps_digest(&deps);
        let remove = json!({
            "op": "remove_label",
            "key": format!("triage-auto:unblock:{id}:{digest}"),
            "repo": repo,
            "number": id,
            "label": "blocked",
        });
        match backend.write(remove).await {
            Ok(_) => {
                let comment = json!({
                    "op": "post_comment",
                    "key": format!("triage-auto:unblock-note:{id}:{digest}"),
                    "repo": repo,
                    "number": id,
                    "body": format!(
                        "Unblocked automatically: dependencies ({}) are closed.",
                        format_deps(&deps)
                    ),
                });
                if let Err(why) = backend.write(comment).await {
                    prep.notes.push(format!(
                        "removed `blocked` from #{id} but comment failed: {why}"
                    ));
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
    //    - `rest`: other unchanged open issues (one line each).
    let warm = memory.last_pass_at.is_some();
    let mut to_review_ids = Vec::new();
    let mut rest = Vec::new();
    let mut omitted_left_alone = 0usize;

    for (&id, summary) in &open {
        // Issues already surfaced inside `landed_needing_review` still appear in the one-line
        // index only if not duplicated in `to_review`.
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
            rest.push(summary.clone());
        }
    }

    // Fetch full text for every issue in `to_review_ids`.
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

async fn is_closed(
    backend: &mut impl Backend,
    repo: &str,
    number: u64,
    fetched: &mut BTreeMap<(String, u64), FullIssue>,
    state_cache: &mut BTreeMap<(String, u64), Option<String>>,
) -> bool {
    let key = (repo.to_owned(), number);
    if let Some(state) = state_cache.get(&key) {
        return state.as_deref() == Some("closed");
    }
    match get_issue(backend, repo, number, fetched, state_cache).await {
        Ok(full) => full.summary.state == "closed",
        Err(_) => {
            state_cache.insert(key, None);
            false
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
    format!(
        "#{} | {} | [{}] | {} | {}",
        summary.issue, title, labels, bundle_col, summary.updated_at
    )
}

/// Format one issue with its body and comments, indented and bounded to `max_bytes`.
fn format_full_issue(issue: &FullIssue, bundle: Option<u64>, max_bytes: usize) -> String {
    let s = &issue.summary;
    let mut out = format!("### {}\n", summary_line(s, bundle));
    if !s.created_at.is_empty() {
        let _ = writeln!(out, "created: {}  updated: {}", s.created_at, s.updated_at);
    }

    let format_piece = |piece: &IssueText| -> String {
        let mut p = String::new();
        let who = piece.by.as_deref().unwrap_or("unknown");
        let at = piece.at.as_deref().unwrap_or("");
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
    let mut body_part = if out.len() + body_block.len() <= max_bytes {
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
    body_part.clear();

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

/// Render the ready-made triage material within `limit`, given `fixed` size already used by
/// the base layers and prompt header.
pub fn render_material(prep: &Prepared, limit: PromptLimit, fixed: PromptSize) -> RenderedMaterial {
    let mut shown_in_full = BTreeSet::new();

    if let Some(why) = &prep.unavailable {
        let text = format!(
            "\nReady-made issue list unavailable ({why}). Fall back to `hgl-ai issues list` and `hgl-ai issues show` for this pass.\n"
        );
        return RenderedMaterial {
            text,
            shown_in_full,
        };
    }

    let mut head = String::new();
    let _ = writeln!(
        head,
        "\nPass snapshot: {} open issues total ({} new or changed with text below, {} other open listed as one line each, {} unchanged previously left alone and omitted).",
        prep.open.len(),
        prep.to_review.len(),
        prep.rest.len(),
        prep.omitted_left_alone
    );
    if prep.filling {
        head.push_str(
            "Note: the forge copy is still filling for the first time, so some issues may be missing.\n",
        );
    }

    if !prep.actions.is_empty() {
        head.push_str("\nAutomatic actions already completed by code (do not repeat):\n");
        for action in &prep.actions {
            let _ = writeln!(head, "- {}", action.line());
        }
    }
    if !prep.notes.is_empty() {
        head.push_str("\nPreparation notes:\n");
        for note in &prep.notes {
            let _ = writeln!(head, "- {}", single_line(note, 240));
        }
    }

    // Section A: landed/closed bundles needing judgement.
    let mut landed_section = String::new();
    if !prep.landed_needing_review.is_empty() {
        landed_section.push_str(
            "\nClosed bundles with open members needing judgement (check against main, close what is corrected and take `bundled` off the rest):\n",
        );
        for item in &prep.landed_needing_review {
            let kind = if item.landed { "landed" } else { "closed" };
            let _ = writeln!(
                landed_section,
                "## Bundle #{} ({kind}{}): {}",
                item.bundle.issue,
                pr_suffix(item.pr),
                single_line(&item.bundle.title, MAX_SUMMARY_TITLE)
            );
            if !item.note.is_empty() {
                let _ = writeln!(landed_section, "Note: {}", single_line(&item.note, 300));
            }
            for member in &item.open_members {
                landed_section.push_str(&format_full_issue(
                    member,
                    Some(item.bundle.issue),
                    MAX_ISSUE_TEXT_BYTES,
                ));
            }
        }
    }

    // Build the one-line summary index (`rest`), reserving room for it so the model always sees
    // open bundles and existing issues for deduplication/bundling.
    let mut rest_items: Vec<&IssueSummary> = prep.rest.iter().collect();
    // Put open bundles first in the summary index so they are never truncated first.
    rest_items.sort_by_key(|s| (!s.has_label("bundle"), s.issue));
    let mut rest_lines: Vec<String> = rest_items
        .iter()
        .map(|s| summary_line(s, prep.bundle_of.get(&s.issue).copied()))
        .collect();

    // Sort `to_review` newest `updated_at` first for budget allocation (so if a cold pass with
    // hundreds of issues overflows a small runtime limit like Kimi 100 KiB, the newest issues
    // get full text and older ones wait for the next pass), then display in issue-number order.
    let mut by_recency: Vec<&FullIssue> = prep.to_review.iter().collect();
    by_recency.sort_by(|a, b| {
        b.summary
            .updated_at
            .cmp(&a.summary.updated_at)
            .then_with(|| a.summary.issue.cmp(&b.summary.issue))
    });

    // Reserve a floor for the summary list (at most 40% of remaining budget, or whatever it
    // actually needs if smaller) so both new issues and the index fit cleanly.
    let static_size = fixed
        .add(PromptSize::of(&head))
        .add(PromptSize::of(&landed_section));
    let avail_bytes = limit.bytes.saturating_sub(static_size.bytes) as usize;
    let avail_chars = limit
        .chars
        .map(|c| c.saturating_sub(static_size.chars) as usize);

    let full_rest_bytes: usize = rest_lines.iter().map(|l| l.len() + 1).sum::<usize>() + 200;
    let rest_reserve = full_rest_bytes.min(avail_bytes * 2 / 5);
    let review_budget_bytes = avail_bytes.saturating_sub(rest_reserve + 512);
    let review_budget_chars = avail_chars.map(|c| c.saturating_sub(rest_reserve + 512));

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

    let mut review_section = String::new();
    if !chosen.is_empty() {
        review_section.push_str(
            "\nNew and changed issues since the last pass (full text below; do not re-fetch with `issues show`):\n",
        );
        for (_, block) in chosen {
            review_section.push_str(&block);
        }
    }
    let deferred = prep.to_review.len().saturating_sub(shown_in_full.len());
    if deferred > 0 {
        let _ = writeln!(
            review_section,
            "\n({deferred} older new/changed issues did not fit in the prompt limit; they are listed below as one line each and will be shown in full in the next pass.)"
        );
    }

    // Now fit `rest_lines` into whatever remains of `limit`.
    let mut out = String::new();
    out.push_str(&head);
    out.push_str(&landed_section);
    out.push_str(&review_section);

    if !rest_lines.is_empty() {
        let header =
            "\nOther open issues (one line each: #number | title | [labels] | bundle | updated):\n";
        let mut rest_section = String::from(header);
        let mut omitted_rest = 0usize;
        let mut current = fixed
            .add(PromptSize::of(&out))
            .add(PromptSize::of(&rest_section));
        let notice_reserve = PromptSize {
            bytes: 160,
            chars: 160,
        };
        for line in &rest_lines {
            let line_size = PromptSize {
                bytes: (line.len() + 1) as u64,
                chars: (line.chars().count() + 1) as u64,
            };
            if limit.accepts(current.add(line_size).add(notice_reserve)) {
                rest_section.push_str(line);
                rest_section.push('\n');
                current = current.add(line_size);
            } else {
                omitted_rest += 1;
            }
        }
        if omitted_rest > 0 {
            let _ = writeln!(
                rest_section,
                "({omitted_rest} more open issues omitted for prompt limit; use `hgl-ai issues find` to search them.)"
            );
        }
        out.push_str(&rest_section);
    }

    if prep.omitted_left_alone > 0 {
        let _ = writeln!(
            out,
            "\n{} unchanged open issues previously looked at and left alone are omitted until they change.",
            prep.omitted_left_alone
        );
    }

    RenderedMaterial {
        text: out,
        shown_in_full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triage::memory::SeenIssue;

    #[derive(Default)]
    struct FakeBackend {
        issues: BTreeMap<(String, u64), FullIssue>,
        tasks: BTreeMap<(String, u64), TaskState>,
        writes: Vec<Value>,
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
                "post_comment" => Ok(json!({
                    "op": "post_comment",
                    "key": body["key"],
                    "outcome": "posted",
                    "created_at": "2027-01-02T09:00:00Z",
                })),
                _ => Ok(json!({"op": op, "key": body["key"]})),
            }
        }
    }

    #[tokio::test]
    async fn mechanical_actions_close_landed_members_note_closed_members_and_unblock_closed_deps() {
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

        // 3. Closed landed bundle #30 with PR #300 leaving out #32, while #31 was included.
        backend.add_issue(
            "demo",
            30,
            "Landed bundle",
            "closed",
            &["bundle"],
            "20270101T000000Z",
            "20270102T050000Z",
            "- #31 — included\n- #32 — harder\n",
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
        for &n in &[10, 12, 20, 31, 32, 40, 50] {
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
        // #32 was left out of PR #300 -> surfaced for judgement, NOT auto-closed.
        assert!(prep.open.contains_key(&32));
        assert!(!prep.open.contains_key(&31));
        assert!(!prep.open.contains_key(&20));
        assert_eq!(prep.landed_needing_review.len(), 1);
        assert_eq!(
            prep.landed_needing_review[0].open_members[0].summary.issue,
            32
        );
        // #40 lost `blocked` and entered `to_review` because it isn't `ready` or `bundled`.
        assert!(!prep.open[&40].has_label("blocked"));
        assert!(prep.to_review.iter().any(|f| f.summary.issue == 40));
        // #50 kept `blocked`.
        assert!(prep.open[&50].has_label("blocked"));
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
        // Material for 350 open issues (12 new + 238 summaries + 100 omitted) stays compact
        // (~30 KB, well under Agy's 160 KiB limit).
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
        let (full_prompt, shown) = crate::prompt::triage(
            &job,
            &crate::limits::Limits::default(),
            &"a".repeat(40),
            &prep,
            limit,
            PromptSize::default(),
        );
        assert_eq!(shown.len(), 12);
        assert!(limit.accepts(PromptSize::of(&full_prompt)));
        assert!(
            full_prompt.len() < 64 * 1024,
            "unexpectedly large full prompt: {} bytes",
            full_prompt.len()
        );
    }
}
