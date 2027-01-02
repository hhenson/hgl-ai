//! Pre-pass triage preparation (hgl-ai#8826): read-only gathering of ready-made prompt
//! material from `req.forge.find` v2, bounded to `PromptLimit`.
//!
//! - New and changed open issues are fetched with their text.
//! - Other unchanged open issues are rendered as one line each (`number, title, labels,
//!   bundle, last change`).
//! - Unchanged issues remembered as looked-at-and-left-alone are omitted until they change.
//! - Bundles closed since the last pass are listed as one line each so the model checks their
//!   open members against `main`.
use super::memory::{CachedBundle, Memory};
use crate::{
    prepared::Bridge,
    redact::single_line,
    relay::{self, FIND},
    review::{PromptLimit, PromptSize},
    soft_limit::Control,
};
use hgl_ai_kit::clock::{Time, parse_stamp, utc_stamp};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    sync::OnceLock,
};

const MAX_LIST_PAGES: usize = 200;
const MAX_ISSUE_PAGES: usize = 16;
const MAX_ISSUE_TEXT_BYTES: usize = 12 * 1024;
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

/// One piece of text on an issue (its body or a comment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueText {
    pub comment: Option<u64>,
    pub by: Option<String>,
    pub at: Option<String>,
    pub text: String,
}

/// One issue with its complete text (body and comments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullIssue {
    pub summary: IssueSummary,
    pub texts: Vec<IssueText>,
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

/// Everything prepared read-only before the model runs (or before a zero-work short-circuit).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prepared {
    /// Set when the forge copy could not be listed; memory must not be updated.
    pub unavailable: Option<String>,
    /// Forge `as_of` stamp from listing open issues.
    pub as_of: Option<String>,
    /// True if the forge copy reported `filling: true`.
    pub filling: bool,
    /// All open issues, keyed by issue number.
    pub open: BTreeMap<u64, IssueSummary>,
    /// Open bundle issue numbers.
    pub open_bundles: BTreeSet<u64>,
    /// Reverse map: open member issue number -> its open bundle issue number.
    pub bundle_of: BTreeMap<u64, u64>,
    /// Bundles closed since the last pass (one line each so the model checks their members).
    pub closed_bundles: Vec<IssueSummary>,
    /// Candidate closed bundle numbers whose `fetch_issue` failed transiently, kept pending.
    pub unfetched_closed_bundles: BTreeSet<u64>,
    /// New or changed open issues with full text ready-made.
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
    /// True when preparation succeeded and nothing changed since the last pass.
    pub fn nothing_for_model(&self) -> bool {
        self.unavailable.is_none() && self.to_review.is_empty() && self.closed_bundles.is_empty()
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

    /// Closed bundles discovered in this pass (or transiently unfetched) that were not shown
    /// to the model and must stay pending for the next pass.
    pub fn pending_closed(&self, shown: &BTreeSet<u64>) -> BTreeSet<u64> {
        let mut pending = self.unfetched_closed_bundles.clone();
        for b in &self.closed_bundles {
            if !shown.contains(&b.issue) {
                pending.insert(b.issue);
            }
        }
        pending
    }
}

/// Rendered prompt section plus the exact sets of issues and closed bundles that fitted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderedMaterial {
    pub text: String,
    pub shown_in_full: BTreeSet<u64>,
    pub shown_closed_bundles: BTreeSet<u64>,
}

/// Read-only backend abstraction for `req.forge.find` v2 queries so unit tests run in memory
/// with zero sockets, processes, or wall-clock reads.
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

    fn ended(&self) -> bool {
        false
    }
}

/// Live read-only backend over the turn's bridge relay.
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
        let mut body = json!({"repos": [repo], "state": state});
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
        // Per forge-find-result.v2: restart once without `after` if a concurrent edit
        // invalidates a pagination cursor.
        for attempt in 0..2 {
            match self.fetch_issue_once(repo, number).await {
                Ok(full) => return Ok(full),
                Err((true, _)) if attempt == 0 && self.control.ended().is_none() => continue,
                Err((_, why)) => return Err(why),
            }
        }
        unreachable!()
    }

    fn ended(&self) -> bool {
        self.control.ended().is_some()
    }
}

/// Convert an RFC 3339 or compact UTC timestamp into a validated compact stamp.
pub fn compact_stamp(raw: &str) -> Option<String> {
    if let Some(t) = parse_stamp(raw) {
        return Some(utc_stamp(t));
    }
    let t: Time = raw.parse().ok()?;
    Some(utc_stamp(t))
}

/// Extract member issue numbers listed in an open bundle's body/comments for the one-line
/// summary's `bundle` column (`- #N`, `### #N`, or leading `Add(ed) [member] #N`).
pub fn bundle_members(repo: &str, bundle_number: u64, texts: &[IssueText]) -> BTreeSet<u64> {
    static BULLET: OnceLock<Regex> = OnceLock::new();
    static HEADING: OnceLock<Regex> = OnceLock::new();
    static ADD_MEMBER: OnceLock<Regex> = OnceLock::new();
    let bullet = BULLET.get_or_init(|| {
        Regex::new(
            r"^\s*[-*•]\s+(?:\*\*)?(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)(?:\*\*)?(?:\s|$|[—–\-·:,)])",
        )
        .unwrap()
    });
    let heading = HEADING.get_or_init(|| {
        Regex::new(
            r"^\s*#{2,4}\s+(?:\*\*)?(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)(?:\*\*)?(?:\s|$|[—–\-·:,)])",
        )
        .unwrap()
    });
    let add_member = ADD_MEMBER.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*add(?:ed)?\s+(?:member\s*:?\s*)?(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)(?:\s|$|[—–\-·:,.)])",
        )
        .unwrap()
    });

    let mut members = BTreeSet::new();
    let mut push = |found_repo: Option<&str>, num: &str| {
        if found_repo.is_some_and(|r| r != repo) {
            return;
        }
        if let Ok(n) = num.parse::<u64>()
            && n != bundle_number
        {
            members.insert(n);
        }
    };

    for piece in texts {
        for raw in piece.text.lines() {
            let line = raw.trim_end_matches('\r');
            if let Some(caps) = bullet.captures(line).or_else(|| heading.captures(line)) {
                push(caps.get(1).map(|m| m.as_str()), &caps[2]);
                continue;
            }
            let lower = line.trim_start().to_ascii_lowercase();
            if lower.contains("member")
                && !lower.contains("no additional member")
                && !lower.contains("no new member")
                && let Some(caps) = add_member.captures(line)
            {
                push(caps.get(1).map(|m| m.as_str()), &caps[2]);
            }
        }
    }
    members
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
    Ok(IssueSummary {
        repo,
        issue,
        title: v["title"].as_str().unwrap_or_default().to_owned(),
        state: v["state"].as_str().unwrap_or("open").to_owned(),
        labels: v["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l.as_str().map(str::to_owned))
            .collect(),
        created_at: v["created_at"].as_str().unwrap_or_default().to_owned(),
        updated_at: v["updated_at"].as_str().unwrap_or_default().to_owned(),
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
    Ok(ListPage {
        issues,
        next: value["next"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        as_of: value["as_of"].as_str().unwrap_or_default().to_owned(),
        filling: value["filling"].as_bool() == Some(true),
    })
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

/// Step 1: resolve which open bundle each open member belongs to, caching parsed member lists
/// by `updated_at` in `memory.bundles`.
async fn resolve_open_bundles(
    backend: &mut impl Backend,
    repo: &str,
    open: &BTreeMap<u64, IssueSummary>,
    memory: &mut Memory,
    fetched: &mut BTreeMap<u64, FullIssue>,
    notes: &mut Vec<String>,
) -> (BTreeSet<u64>, BTreeMap<u64, u64>) {
    let open_bundles: BTreeSet<u64> = open
        .values()
        .filter(|s| s.has_label("bundle"))
        .map(|s| s.issue)
        .collect();
    let mut bundle_of = BTreeMap::new();

    for &b in &open_bundles {
        if backend.ended() {
            break;
        }
        let updated_at = &open[&b].updated_at;
        let members = if let Some(cached) = memory.bundles.get(&b)
            && !cached.updated_at.is_empty()
            && &cached.updated_at == updated_at
        {
            cached.members.clone()
        } else {
            match backend.fetch_issue(repo, b).await {
                Ok(full) => {
                    let members = bundle_members(repo, b, &full.texts);
                    memory.bundles.insert(
                        b,
                        CachedBundle {
                            updated_at: updated_at.clone(),
                            members: members.clone(),
                        },
                    );
                    fetched.insert(b, full);
                    members
                }
                Err(why) => {
                    // Record a placeholder so an open-to-closed transition is still detected
                    // on the next pass even if this fetch failed.
                    memory.bundles.entry(b).or_insert_with(|| CachedBundle {
                        updated_at: String::new(),
                        members: BTreeSet::new(),
                    });
                    notes.push(format!("could not read open bundle #{b}: {why}"));
                    continue;
                }
            }
        };
        for m in members {
            if open.contains_key(&m) {
                bundle_of.entry(m).or_insert(b);
            }
        }
    }
    (open_bundles, bundle_of)
}

/// Step 2: collect closed bundles not yet shown to the model — from `list_all` since the
/// last pass (inclusive), from previously open bundles in `memory.bundles` that vanished from
/// `open` (catching same-second or webhook-lagged closes at `<= last_pass_at`), and from
/// `memory.pending_closed_bundles` deferred by `PromptLimit` or transient errors.
async fn load_closed_bundles(
    backend: &mut impl Backend,
    repo: &str,
    open: &BTreeMap<u64, IssueSummary>,
    memory: &Memory,
    since: Option<&str>,
    has_open_bundled: bool,
    notes: &mut Vec<String>,
) -> (Vec<IssueSummary>, BTreeSet<u64>) {
    let mut by_id = BTreeMap::new();
    let mut unfetched = BTreeSet::new();
    let from = memory.last_pass_at.as_deref().or(since);

    if !backend.ended() && (from.is_some() || has_open_bundled) {
        match list_all(backend, repo, "closed", &["bundle"], from).await {
            Ok((listed, _, _)) => {
                for item in listed {
                    if !memory.processed_bundles.contains(&item.issue) {
                        by_id.insert(item.issue, item);
                    }
                }
            }
            Err(why) => {
                notes.push(format!("could not list closed bundles: {why}"));
            }
        }
    }

    let candidates: BTreeSet<u64> = memory
        .bundles
        .keys()
        .chain(memory.pending_closed_bundles.iter())
        .copied()
        .filter(|b| {
            !open.contains_key(b) && !by_id.contains_key(b) && !memory.processed_bundles.contains(b)
        })
        .collect();

    for b in candidates {
        if backend.ended() {
            unfetched.insert(b);
            continue;
        }
        match backend.fetch_issue(repo, b).await {
            Ok(full) => {
                if full.summary.state == "closed" && full.summary.has_label("bundle") {
                    by_id.insert(b, full.summary);
                }
            }
            Err(why) => {
                notes.push(format!("could not read closed bundle #{b}: {why}"));
                unfetched.insert(b);
            }
        }
    }

    (by_id.into_values().collect(), unfetched)
}

struct Partition {
    to_review_ids: Vec<u64>,
    rest: Vec<IssueSummary>,
    cold_rest: BTreeSet<u64>,
    omitted_left_alone: usize,
}

/// Step 3: partition open issues into new/changed, unchanged summaries, and omitted left-alone.
fn partition_open_issues(
    open: &BTreeMap<u64, IssueSummary>,
    open_bundles: &BTreeSet<u64>,
    memory: &Memory,
    since: Option<&str>,
) -> Partition {
    let warm = memory.last_pass_at.is_some();
    let mut part = Partition {
        to_review_ids: Vec::new(),
        rest: Vec::new(),
        cold_rest: BTreeSet::new(),
        omitted_left_alone: 0,
    };

    for (&id, summary) in open {
        let is_bundle = open_bundles.contains(&id);
        if !is_bundle && memory.is_left_alone(id, &summary.updated_at) {
            part.omitted_left_alone += 1;
            continue;
        }
        let needs_full = if warm {
            !memory.is_unchanged(id, &summary.updated_at)
        } else if let Some(since) = since {
            summary.updated_at.as_str() >= since || summary.created_at.as_str() >= since
        } else {
            true
        };
        if needs_full {
            part.to_review_ids.push(id);
        } else {
            if !warm {
                part.cold_rest.insert(id);
            }
            part.rest.push(summary.clone());
        }
    }
    part
}

/// Step 4: fetch full text for new/changed issues; transient failures stay out of `cold_rest`
/// so they remain unseen and are retried on the next pass.
async fn fetch_review_issues(
    backend: &mut impl Backend,
    repo: &str,
    ids: Vec<u64>,
    open: &BTreeMap<u64, IssueSummary>,
    fetched: &mut BTreeMap<u64, FullIssue>,
    rest: &mut Vec<IssueSummary>,
    notes: &mut Vec<String>,
) -> Vec<FullIssue> {
    let mut to_review = Vec::with_capacity(ids.len());
    for id in ids {
        if backend.ended() {
            break;
        }
        if let Some(full) = fetched.get(&id) {
            to_review.push(full.clone());
            continue;
        }
        match backend.fetch_issue(repo, id).await {
            Ok(full) => to_review.push(full),
            Err(why) => {
                notes.push(format!("could not read issue #{id}: {why}"));
                if let Some(summary) = open.get(&id) {
                    rest.push(summary.clone());
                }
            }
        }
    }
    to_review
}

/// Run read-only pre-pass preparation: list open issues and recently closed bundles, resolve
/// open bundle memberships, and fetch full text for new/changed issues.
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
    let open: BTreeMap<u64, IssueSummary> = open_list.into_iter().map(|s| (s.issue, s)).collect();

    let mut fetched = BTreeMap::new();
    let (open_bundles, bundle_of) =
        resolve_open_bundles(backend, repo, &open, memory, &mut fetched, &mut prep.notes).await;
    let has_open_bundled = open.values().any(|s| s.has_label("bundled"));
    let (closed_bundles, unfetched_closed_bundles) = load_closed_bundles(
        backend,
        repo,
        &open,
        memory,
        since,
        has_open_bundled,
        &mut prep.notes,
    )
    .await;
    prep.closed_bundles = closed_bundles;
    prep.unfetched_closed_bundles = unfetched_closed_bundles;

    let mut part = partition_open_issues(&open, &open_bundles, memory, since);
    prep.to_review = fetch_review_issues(
        backend,
        repo,
        part.to_review_ids,
        &open,
        &mut fetched,
        &mut part.rest,
        &mut prep.notes,
    )
    .await;

    prep.open = open;
    prep.open_bundles = open_bundles;
    prep.bundle_of = bundle_of;
    prep.rest = part.rest;
    prep.cold_rest = part.cold_rest;
    prep.omitted_left_alone = part.omitted_left_alone;
    prep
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

    let body_block = format_piece(&issue.texts[0]);
    if out.len() + body_block.len() <= max_bytes {
        out.push_str(&body_block);
    } else {
        let room = max_bytes.saturating_sub(out.len() + 96);
        let cut = truncate_utf8(&body_block, room);
        let _ = writeln!(
            out,
            "{cut}\n    ... (truncated; use `hgl-ai issues show {}#{}` for full text)",
            s.repo, s.issue
        );
    }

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
    let next = current.add(PromptSize::of(text));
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
    let mut shown_closed_bundles = BTreeSet::new();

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
        let msg = "Note: the forge copy is still filling for the first time, so some issues may be missing.\n";
        let _ = try_push(&mut out, &mut current, msg, footer_size, limit);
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

    if !prep.closed_bundles.is_empty() {
        let hdr = "\nBundles closed since the last pass (use `hgl-ai issues show` to inspect members and check still-open ones against main):\n";
        let notice_reserve = footer_size.add(PromptSize {
            bytes: 120,
            chars: 120,
        });
        if try_push(&mut out, &mut current, hdr, notice_reserve, limit) {
            let mut omitted_closed = 0usize;
            for bundle in &prep.closed_bundles {
                let line = format!("{}\n", summary_line(bundle, None));
                if try_push(&mut out, &mut current, &line, notice_reserve, limit) {
                    shown_closed_bundles.insert(bundle.issue);
                } else {
                    omitted_closed += 1;
                }
            }
            if omitted_closed > 0 {
                let msg = format!(
                    "({omitted_closed} more closed bundles did not fit in the prompt limit and will be shown in the next pass.)\n"
                );
                let _ = try_push(&mut out, &mut current, &msg, footer_size, limit);
            }
        }
    }

    let mut rest_items: Vec<&IssueSummary> = prep.rest.iter().collect();
    rest_items.sort_by_key(|s| (!s.has_label("bundle"), s.issue));
    let mut rest_lines: Vec<String> = rest_items
        .iter()
        .map(|s| summary_line(s, prep.bundle_of.get(&s.issue).copied()))
        .collect();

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
    } else {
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
        fail_fetch: BTreeSet<u64>,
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
            if self.fail_fetch.contains(&number) {
                return Err(format!("transient error for {repo}#{number}"));
            }
            self.issues
                .get(&(repo.into(), number))
                .cloned()
                .ok_or_else(|| format!("not found: {repo}#{number}"))
        }
    }

    #[test]
    fn bundle_members_extracts_listed_members_without_incidental_citations() {
        let piece = |comment, text: &str| IssueText {
            comment,
            by: Some("v3-forge".into()),
            at: Some("20270102T010000Z".into()),
            text: text.into(),
        };
        let texts = vec![
            piece(
                None,
                "- #8367 — README\n- hgl-ai#8624 — run-build\n- other#9999 — foreign\n### #6121 · design\n- #8655 — self\n",
            ),
            piece(
                Some(1),
                "Add #8529 as a P3 documentation member. Use 1,000 after #8548 (dfa37e145409).",
            ),
            piece(Some(2), "No additional member or dependency. See PR #8663."),
        ];
        assert_eq!(
            bundle_members("hgl-ai", 8655, &texts),
            BTreeSet::from([6121, 8367, 8529, 8624])
        );
    }

    #[test]
    fn compact_stamp_validates_calendar_dates() {
        assert_eq!(
            compact_stamp("2027-01-02T05:19:02Z").as_deref(),
            Some("20270102T051902Z")
        );
        assert_eq!(
            compact_stamp("2027-01-02T05:19:02.123456Z").as_deref(),
            Some("20270102T051902Z")
        );
        assert_eq!(
            compact_stamp("20270102T051902Z").as_deref(),
            Some("20270102T051902Z")
        );
        assert_eq!(compact_stamp("2027-02-30T00:00:00Z"), None);
    }

    fn record_clean(memory: &mut Memory, prep: &Prepared, rendered: &RenderedMaterial) {
        let pending = prep.pending_closed(&rendered.shown_closed_bundles);
        memory.record_clean_pass(
            &prep.open_updated_map(),
            &prep.cold_rest,
            &prep.bundle_members_set(),
            &prep.open_bundles,
            &rendered.shown_in_full,
            &rendered.shown_closed_bundles,
            &pending,
            &TurnWrites::default(),
            &BTreeMap::new(),
            prep.as_of.as_deref(),
        );
    }

    #[tokio::test]
    async fn closed_bundles_at_or_before_as_of_and_prompt_truncated_ones_are_not_lost() {
        let mut backend = FakeBackend::new();
        // Pass 1 sees open bundle #10 (closed later at < as_of due to webhook lag) and #11
        // (closed later at == as_of).
        for b in [10u64, 11] {
            backend.add_issue(
                "demo",
                b,
                &format!("Bundle {b}"),
                "open",
                &["bundle"],
                "20270101T000000Z",
                "20270101T000000Z",
                &format!("- #{} — member\n", b + 100),
            );
        }
        let mut memory = Memory::default();
        let prep1 = prepare(&mut backend, "demo", None, &mut memory).await;
        let rendered1 = render_material(
            &prep1,
            PromptLimit::default_for("agy"),
            PromptSize::default(),
        );
        record_clean(&mut memory, &prep1, &rendered1);
        assert_eq!(memory.last_pass_at.as_deref(), Some("20270102T090000Z"));

        // Both bundles close with updated_at <= last_pass_at (webhook lag + same-second).
        backend.add_issue(
            "demo",
            10,
            "Bundle 10",
            "closed",
            &["bundle"],
            "20270101T000000Z",
            "20270102T085958Z",
            "- #110 — member\n",
        );
        backend.add_issue(
            "demo",
            11,
            "Bundle 11",
            "closed",
            &["bundle"],
            "20270101T000000Z",
            "20270102T090000Z",
            "- #111 — member\n",
        );

        let prep2 = prepare(&mut backend, "demo", None, &mut memory).await;
        assert!(!prep2.nothing_for_model());
        let closed_ids: BTreeSet<u64> = prep2.closed_bundles.iter().map(|b| b.issue).collect();
        assert_eq!(closed_ids, BTreeSet::from([10, 11]));

        // Tight limit fits only #10 and defers #11 with an omission notice.
        let tight = PromptLimit {
            bytes: 500,
            chars: None,
        };
        let rendered2 = render_material(&prep2, tight, PromptSize::default());
        assert!(tight.accepts(PromptSize::of(&rendered2.text)));
        assert_eq!(rendered2.shown_closed_bundles, BTreeSet::from([10]));
        assert!(rendered2.text.contains("1 more closed bundles did not fit"));

        record_clean(&mut memory, &prep2, &rendered2);
        assert!(memory.processed_bundles.contains(&10));
        assert!(memory.pending_closed_bundles.contains(&11));

        // Even if #10 gets a new comment while closed, #10 is not re-shown; #11 IS shown.
        backend.add_issue(
            "demo",
            10,
            "Bundle 10",
            "closed",
            &["bundle"],
            "20270101T000000Z",
            "20270102T091000Z",
            "- #110 — member\n",
        );
        let prep3 = prepare(&mut backend, "demo", None, &mut memory).await;
        let closed_ids3: BTreeSet<u64> = prep3.closed_bundles.iter().map(|b| b.issue).collect();
        assert_eq!(closed_ids3, BTreeSet::from([11]));

        let rendered3 = render_material(
            &prep3,
            PromptLimit::default_for("agy"),
            PromptSize::default(),
        );
        assert_eq!(rendered3.shown_closed_bundles, BTreeSet::from([11]));
        record_clean(&mut memory, &prep3, &rendered3);
        assert!(memory.pending_closed_bundles.is_empty());

        // Pass 4 short-circuits cleanly.
        let prep4 = prepare(&mut backend, "demo", None, &mut memory).await;
        assert!(prep4.nothing_for_model());
    }

    #[tokio::test]
    async fn left_alone_issues_are_omitted_until_updated_at_changes_and_zero_changes_short_circuits()
     {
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
        assert!(!prep.nothing_for_model());

        let rendered = render_material(
            &prep,
            PromptLimit::default_for("agy"),
            PromptSize::default(),
        );
        assert!(!rendered.text.contains("#100"));
        assert!(rendered.text.contains("#101"));

        // After clean pass leaves #101 alone too, the next pass has nothing for the model.
        record_clean(&mut memory, &prep, &rendered);
        let prep2 = prepare(&mut backend, "demo", Some("20270102T090000Z"), &mut memory).await;
        assert!(prep2.nothing_for_model());
    }

    #[tokio::test]
    async fn deferred_and_transiently_unfetched_new_issues_remain_unseen_for_next_pass() {
        let mut backend = FakeBackend::new();
        backend.fail_fetch.insert(202);
        let big_body = "Detailed issue body text. ".repeat(100);
        for (idx, n) in (201..=205u64).enumerate() {
            backend.add_issue(
                "demo",
                n,
                &format!("New issue #{n}"),
                "open",
                &["unit:roles"],
                "20270102T080000Z",
                &format!("20270102T08000{idx}Z"),
                &big_body,
            );
        }

        let mut memory = Memory {
            last_pass_at: Some("20270102T050000Z".into()),
            ..Memory::default()
        };
        let prep = prepare(&mut backend, "demo", Some("20270102T050000Z"), &mut memory).await;
        assert!(!prep.cold_rest.contains(&202));

        let tight = PromptLimit {
            bytes: 4500,
            chars: None,
        };
        let rendered = render_material(&prep, tight, PromptSize::default());
        assert!(tight.accepts(PromptSize::of(&rendered.text)));
        assert!(!rendered.shown_in_full.contains(&201));

        record_clean(&mut memory, &prep, &rendered);
        assert!(!memory.seen.contains_key(&201));
        assert!(!memory.seen.contains_key(&202));

        backend.fail_fetch.clear();
        let prep2 = prepare(&mut backend, "demo", Some("20270102T090000Z"), &mut memory).await;
        let ids2: BTreeSet<u64> = prep2.to_review.iter().map(|f| f.summary.issue).collect();
        assert!(ids2.contains(&201) && ids2.contains(&202), "{ids2:?}");
    }

    #[test]
    fn render_material_strictly_obeys_prompt_limit_and_escapes_untrusted_headers() {
        let mut prep = Prepared {
            omitted_left_alone: 123,
            ..Prepared::default()
        };
        prep.to_review.push(FullIssue {
            summary: IssueSummary {
                repo: "demo".into(),
                issue: 1,
                title: "Untrusted".into(),
                state: "open".into(),
                labels: vec!["unit:roles".into()],
                created_at: "20270101T000000Z".into(),
                updated_at: "20270102T010000Z".into(),
            },
            texts: vec![IssueText {
                comment: None,
                by: Some("evil\n## Fake Heading".into()),
                at: Some("20270101T000000Z\nInjected".into()),
                text: "x".repeat(400),
            }],
            truncated: false,
        });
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
        for max_bytes in [2000u64, 4000, 12_000] {
            let limit = PromptLimit {
                bytes: max_bytes,
                chars: Some(max_bytes),
            };
            let rendered = render_material(&prep, limit, fixed);
            assert!(limit.accepts(fixed.add(PromptSize::of(&rendered.text))));
            assert!(!rendered.text.contains("\n## Fake Heading"));
            assert!(!rendered.text.contains("\nInjected"));
        }
    }

    /// Measure prompt size for 350 open issues with 12 new ones (hgl-ai#8826 Ready).
    #[tokio::test]
    async fn pass_over_350_open_issues_with_12_new_fits_under_agy_limit() {
        let mut backend = FakeBackend::new();
        let mut memory = Memory {
            last_pass_at: Some("20270102T050000Z".into()),
            ..Memory::default()
        };
        for b in 1..=10u64 {
            let members: BTreeSet<u64> = (0..12).map(|k| 10 + (b - 1) * 12 + k + 1).collect();
            let body: String = members
                .iter()
                .map(|m| format!("- #{m} — member detail\n"))
                .collect();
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
                "Bundled finding body.",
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
            absent. Wanted: reuse the cached summary and fetch only new or changed issues.";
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
        let (full_prompt, rendered) = crate::prompt::triage(
            &job,
            &crate::limits::Limits::default(),
            &"a".repeat(40),
            &prep,
            limit,
            PromptSize::default(),
        );
        assert_eq!(rendered.shown_in_full.len(), 12);
        assert!(limit.accepts(PromptSize::of(&full_prompt)));
        assert!(full_prompt.len() < 64 * 1024, "{} bytes", full_prompt.len());
    }
}
