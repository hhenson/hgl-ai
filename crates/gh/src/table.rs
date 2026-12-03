//! `HGL_STATE/prs` (docs/protocol.md §8): one batched GraphQL read of every open pull request
//! of the configured repositories, rendered as
//!
//! ```text
//! # read <UTC>
//! # cost <n> remaining <n> resetAt <ISO>
//! REPO<TAB>NUMBER<TAB>HEAD<TAB>draft|open<TAB>BOT<TAB>UNRESOLVED<TAB>CHECKS<TAB>UPDATED
//! # pr<TAB>REPO<TAB>NUMBER<TAB>PASSED<TAB>TOTAL
//! # taskpr<TAB>REPO<TAB>ISSUE<TAB>PR
//! ```
//!
//! UPDATED is the UTC time of the reading, in the compact form of a note's `created_at`.
//! The `# pr` line after a row gives its checks passed and in all, for the console's page;
//! a row without a rollup has none. A reader of the rows alone skips it, and a reader of it
//! skips fields after TOTAL. A `# taskpr` line names the same-repository open PR on a task's current branch.
//! Also here: `hold` from the GraphQL allowance, and the alerts a round raises.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use hgl_ai_proto::Family;
use regex::Regex;
use serde_json::Value;

use crate::bot::{
    BotState, BotView, Comment, NoteState, Review, by_note_authors, note_state, ready_mark_across,
};
use hgl_ai_proto::TreeRecord;

use crate::{Error, Result, short, state};

/// `CHECKS` of a row: the head commit's status check rollup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    Pass,
    Fail,
    Pending,
    None,
}

impl Checks {
    pub fn as_str(self) -> &'static str {
        match self {
            Checks::Pass => "pass",
            Checks::Fail => "fail",
            Checks::Pending => "pending",
            Checks::None => "none",
        }
    }
    pub fn parse(s: &str) -> Option<Checks> {
        Some(match s {
            "pass" => Checks::Pass,
            "fail" => Checks::Fail,
            "pending" => Checks::Pending,
            "none" => Checks::None,
            _ => return None,
        })
    }
    /// From GraphQL's `StatusCheckRollup.state`; no rollup is `none`.
    pub fn from_rollup(state: Option<&str>) -> Checks {
        match state {
            None => Checks::None,
            Some("SUCCESS") => Checks::Pass,
            Some("FAILURE") | Some("ERROR") => Checks::Fail,
            Some(_) => Checks::Pending,
        }
    }
}

/// One row of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub repo: String,
    pub number: u64,
    pub head: String,
    pub draft: bool,
    pub bot: BotState,
    pub unresolved: u64,
    pub checks: Checks,
    pub updated: String,
    /// The `# pr` line: the head's checks passed and in all.
    pub detail: PrDetail,
}

/// What the `# pr` line after a row adds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrDetail {
    /// Check runs and status contexts passed (success, neutral, skipped) and in all.
    pub counts: Option<(u64, u64)>,
}

/// The note signature a Ready's first line starts with: `[runtime]` and an optional `(seat)`.
static READY_SIGNATURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*\[[a-z0-9_.-]+\](?:\s*\([^)]*\))?").unwrap());
/// Field separators: punctuation, a spaced slash or dash, and a sentence end.
static READY_FIELD_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[,;()·]|\s+/\s+|\s+[—–]\s+|[.!?](?:\s|$)").unwrap());
/// `family gpt`, `Family: gpt`, `Model family GPT`, `Family/model: gpt`.
static READY_FAMILY_FIRST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:model|author)\s*:\s*)?(?:model\s+)?family(?:/model)?(?:\s*[:=]\s*|\s+)(\S+)$",
    )
    .unwrap()
});
/// `claude family`, `Model: claude family`, `Author: GPT family`.
static READY_FAMILY_LAST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:(?:model|author)\s*:\s*)?(\S+)\s+family$").unwrap());
/// A lone family beside its model: `(w4, claude, claude-opus-5-5)`, `Model: kimi / kimi-code/..`.
static READY_FAMILY_ALONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:model|author)\s*:\s*|model\s+)?([`*]*[a-z][a-z0-9-]*[`*]*)$").unwrap()
});
/// A family and its model in one field: `claude claude-sonnet-5-5`, `gpt/gpt-6.1-terra`.
static READY_FAMILY_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:model|author)\s*:\s*|model\s+)?([`*]*[a-z][a-z0-9-]*[`*]*)(?:\s+|/)(\S+)$",
    )
    .unwrap()
});
static READY_MODEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:(?:model|author)\s*:\s*|model\s+)?(\S+)$").unwrap());

/// A label word in its own matched emphasis or code: `**Family:**`, `*Model*:`, `` `Author:` ``.
static READY_LABEL_MARKUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|\s)(\*\*|__|\*|_|`)((?:model\s+family|family/model|model|author|family)(?:\s*[:=])?)(\*\*|__|\*|_|`)(\s|[:=]|$)",
    )
    .unwrap()
});

/// What a trusted Ready comment declares about its author's model family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadyFamily {
    None,
    Declared(Family),
    /// A declaration whose whole value is not a family name as written: nothing is recorded
    /// from the comment, and no other field of it stands in.
    Invalid,
}

/// Text without its outer Markdown, and whether that was a code span, whose contents are
/// literal.
#[derive(Debug, Clone, Copy)]
struct Unwrapped<'a> {
    text: &'a str,
    code: bool,
}

/// `text` without matched Markdown emphasis (`**x**`, `*x*`) and then one matched code span
/// (`` `x` ``) around it. A wrapper counts only when its inner text holds no marker of its
/// own kind, so `**a** **b**` and `` `a` `b` `` are two spans each and stay as they are.
fn unwrapped(mut text: &str) -> Unwrapped<'_> {
    while let Some(inner) = ["**", "*"].iter().find_map(|w| {
        text.strip_prefix(w)
            .and_then(|t| t.strip_suffix(w))
            .filter(|t| !t.is_empty() && !t.contains(w))
    }) {
        text = inner;
    }
    match text
        .strip_prefix('`')
        .and_then(|t| t.strip_suffix('`'))
        .filter(|t| !t.is_empty() && !t.contains('`'))
    {
        Some(inner) => Unwrapped {
            text: inner,
            code: true,
        },
        None => Unwrapped { text, code: false },
    }
}

/// `field` with each label word's own matched markup removed (`**Family:** x` reads as
/// `Family: x`), so a marked label is checked like a plain one. Values keep their markup.
fn unmarked_labels(field: &str) -> String {
    let mut text = field.to_owned();
    loop {
        let next = READY_LABEL_MARKUP
            .replace_all(&text, |c: &regex::Captures| {
                if c[2] == c[4] {
                    format!("{}{}{}", &c[1], &c[3], &c[5])
                } else {
                    c[0].to_owned()
                }
            })
            .into_owned();
        // Each pass only shortens the text, so this ends.
        if next == text {
            return text;
        }
        text = next;
    }
}

/// One field of a Ready comment: its text without outer markup or label markup.
struct Field {
    text: String,
    /// The whole field was a code span: nothing inside it is markup but a label's.
    code: bool,
}

impl Field {
    fn new(raw: &str) -> Field {
        let outer = unwrapped(raw.trim());
        Field {
            text: unmarked_labels(outer.text),
            code: outer.code,
        }
    }

    /// A value captured from this field, as written: literal inside a code span, else
    /// without its own matched markup.
    fn value<'a>(&self, raw: &'a str) -> &'a str {
        if self.code { raw } else { unwrapped(raw).text }
    }

    /// The model `text` of this field (an optional `Model:` label, then one word) names.
    fn model<'a>(&self, text: &'a str) -> Option<&'a str> {
        READY_MODEL
            .captures(text)
            .and_then(|m| m.get(1))
            .map(|m| self.value(m.as_str()))
    }
}

/// Whether `model` is a model of `family` (`<family>-...`).
fn is_model_of(model: &str, family: &str) -> bool {
    model
        .get(..family.len() + 1)
        .is_some_and(|p| p.eq_ignore_ascii_case(&format!("{family}-")))
}

/// The family a Ready comment declares. A comment is split into fields at punctuation, and
/// only a whole field counts, so prose around a declaration never supplies the value:
/// first the fields with the word `family` (plain or in its own markup) beside one value,
/// where each whole value must be a valid family name or the comment is `Invalid`; else a
/// lone name whose model (`<family>-...`) is a field of the same line or the same field,
/// and which must then be a family name as written or the comment is `Invalid`. A code
/// span's contents are literal in both. A model alone declares nothing.
pub(crate) fn ready_family(body: &str) -> ReadyFamily {
    let lines: Vec<Vec<Field>> = body
        .lines()
        .enumerate()
        .map(|(i, line)| {
            let line = if i == 0 {
                READY_SIGNATURE
                    .find(line)
                    .map_or(line, |m| &line[m.end()..])
            } else {
                line
            };
            READY_FIELD_SPLIT.split(line).map(Field::new).collect()
        })
        .collect();
    // Every explicit field is checked: one invalid value rejects the comment in either order.
    let explicit: Vec<Option<Family>> = lines
        .iter()
        .flatten()
        .filter_map(|f| {
            let Some(m) = READY_FAMILY_FIRST
                .captures(&f.text)
                .or_else(|| READY_FAMILY_LAST.captures(&f.text))
            else {
                // Markup this parser does not read (`` `Family: ``x``` ``, `**Family:* x`)
                // still makes a declaration, and fails closed rather than being skipped.
                let bare: String = f.text.chars().filter(|c| !"*_`".contains(*c)).collect();
                let declares =
                    READY_FAMILY_FIRST.is_match(&bare) || READY_FAMILY_LAST.is_match(&bare);
                return declares.then_some(None);
            };
            Some(
                f.value(m.get(1)?.as_str())
                    .to_ascii_lowercase()
                    .parse()
                    .ok(),
            )
        })
        .collect();
    if let Some(first) = explicit.first() {
        return match first {
            Some(family) if explicit.iter().all(Option::is_some) => ReadyFamily::Declared(*family),
            _ => ReadyFamily::Invalid,
        };
    }
    for line in &lines {
        for (i, field) in line.iter().enumerate() {
            let (name, own_model) = if let Some(m) = READY_FAMILY_ALONE.captures(&field.text) {
                (m.get(1), None)
            } else if let Some(m) = READY_FAMILY_PAIR.captures(&field.text) {
                (m.get(1), m.get(2))
            } else {
                continue;
            };
            let Some(name) = name.map(|n| n.as_str()) else {
                continue;
            };
            // The model is matched against the name without markup, so a marked name beside
            // its model is still seen; it must then be a family name as written.
            let bare = name.trim_matches(['*', '`']);
            let paired = match own_model {
                Some(model) => field
                    .model(model.as_str())
                    .is_some_and(|m| is_model_of(m, bare)),
                None => line.iter().enumerate().any(|(j, other)| {
                    j != i
                        && other
                            .model(&other.text)
                            .is_some_and(|m| is_model_of(m, bare))
                }),
            };
            if paired {
                return match field.value(name).to_ascii_lowercase().parse() {
                    Ok(family) => ReadyFamily::Declared(family),
                    Err(_) => ReadyFamily::Invalid,
                };
            }
        }
    }
    ReadyFamily::None
}

/// GraphQL's own `rateLimit` (the REST figure for GraphQL is not reliable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    pub limit: u64,
    pub cost: u64,
    pub remaining: u64,
    pub reset_at: String,
}

impl RateLimit {
    pub(crate) fn before_next_page(&self, floor: u64) -> Result<()> {
        if self.low(floor) {
            return Err(Error::GraphqlReserve(self.clone()));
        }
        Ok(())
    }

    pub(crate) fn low(&self, floor: u64) -> bool {
        self.remaining <= floor.max(self.limit / 5)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Table {
    pub read: String,
    pub rate: Option<RateLimit>,
    pub rows: Vec<Row>,
    /// Conflicting and checked PRs against each repository's main in this poll.
    pub conflicts: Option<(usize, usize)>,
}

impl Table {
    pub fn render(&self) -> String {
        let mut s = format!("# read {}\n", self.read);
        if let Some(r) = &self.rate {
            s.push_str(&format!(
                "# cost {} remaining {} resetAt {}\n",
                r.cost, r.remaining, r.reset_at
            ));
            if r.limit != 5000 {
                s.push_str(&format!("# limit {}\n", r.limit));
            }
        }
        if let Some((conflicts, checked)) = self.conflicts {
            s.push_str(&format!("# conflicts {conflicts} checked {checked}\n"));
        }
        for r in &self.rows {
            s.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                r.repo,
                r.number,
                r.head,
                if r.draft { "draft" } else { "open" },
                r.bot.as_str(),
                r.unresolved,
                r.checks.as_str(),
                r.updated
            ));
            if let Some((p, n)) = r.detail.counts {
                s.push_str(&format!("# pr\t{}\t{}\t{p}\t{n}\n", r.repo, r.number));
            }
        }
        s
    }

    /// Parse a table written earlier; lines that do not parse are skipped.
    pub fn parse(text: &str) -> Table {
        let mut t = Table::default();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# conflicts ") {
                t.conflicts = rest
                    .split_once(" checked ")
                    .and_then(|(conflicts, checked)| {
                        Some((conflicts.parse().ok()?, checked.parse().ok()?))
                    });
                continue;
            }
            if let Some(rest) = line.strip_prefix("# pr\t") {
                if let [repo, num, p, n, ..] = rest.split('\t').collect::<Vec<_>>()[..]
                    && let (Ok(p), Ok(n)) = (p.trim().parse(), n.trim().parse())
                    && let Some(r) = t
                        .rows
                        .iter_mut()
                        .rev()
                        .find(|r| r.repo == repo && num.parse() == Ok(r.number))
                {
                    r.detail.counts = Some((p, n));
                }
            } else if let Some(rest) = line.strip_prefix("# read ") {
                t.read = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("# cost ") {
                let w: Vec<&str> = rest.split_whitespace().collect();
                if let [cost, "remaining", rem, "resetAt", reset] = w[..]
                    && let (Ok(cost), Ok(remaining)) = (cost.parse(), rem.parse())
                {
                    t.rate = Some(RateLimit {
                        limit: 5000,
                        cost,
                        remaining,
                        reset_at: reset.to_string(),
                    });
                }
            } else if let Some(limit) = line.strip_prefix("# limit ") {
                if let (Some(rate), Ok(limit)) = (t.rate.as_mut(), limit.parse()) {
                    rate.limit = limit;
                }
            } else if let [repo, num, head, kind, bot, unres, checks, updated] =
                line.split('\t').collect::<Vec<_>>()[..]
            {
                if !matches!(kind, "open" | "draft") {
                    continue;
                }
                let (Ok(number), Ok(unresolved), Some(bot), Some(checks)) = (
                    num.parse(),
                    unres.parse(),
                    BotState::parse(bot),
                    Checks::parse(checks),
                ) else {
                    continue;
                };
                t.rows.push(Row {
                    repo: repo.into(),
                    number,
                    head: head.into(),
                    draft: kind == "draft",
                    bot,
                    unresolved,
                    checks,
                    updated: updated.into(),
                    detail: PrDetail::default(),
                });
            }
        }
        t
    }
}

/// One open pull request as a round reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrInfo {
    pub row: Row,
    /// Route to the controller if risk-high is present or the label page is incomplete.
    pub risk_high: bool,
    /// The pull request's labels, when the read asked for them (the coordinator's batch
    /// and the train's); empty otherwise.
    pub labels: Vec<String>,
    pub branch: String,
    /// Whether the head branch belongs to a fork rather than this repository.
    pub cross_repository: bool,
    pub base: String,
    pub note: Option<NoteState>,
    /// Families from every trusted Ready in either comment window, at any head.
    pub ready_families: Vec<Family>,
    /// `created_at` of the `Ready` comment at this head that still stands
    /// ([`crate::bot::ready_mark`]): its place in Ready order (WORK-6).
    pub ready_at: Option<String>,
    /// `created_at` of the latest note comment that cleared Ready at this head.
    pub ready_cleared: Option<String>,
    /// A Ready in the observed window whose later approvals name its source or the built head.
    pub(crate) carried_ready_at: Option<String>,
    pub(crate) train_merge: Option<TrainMerge>,
    /// Ready order on a verified train merge, allowing the author's own head.
    pub(crate) train_ready_at: Option<String>,
    pub(crate) comment_gap: bool,
    pub url: String,
    pub review_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainMerge {
    pub own: String,
    pub parent: String,
}

const TRAIN_MERGE_FIELDS: &str = "oid messageHeadline author { user { login } }
    signature { isValid wasSignedByGitHub } parents(first: 1) { totalCount nodes { oid } }";

impl TrainMerge {
    fn from_commit(commit: &Value, pr: u64, head: &str, authors: &[String]) -> Option<Self> {
        if commit["oid"].as_str()? != head
            || commit.pointer("/parents/totalCount")?.as_u64()? != 2
            || !commit.pointer("/signature/isValid")?.as_bool()?
            || !commit.pointer("/signature/wasSignedByGitHub")?.as_bool()?
            || !crate::bot::is_note_author(commit.pointer("/author/user/login")?.as_str()?, authors)
        {
            return None;
        }
        let own = commit["messageHeadline"]
            .as_str()?
            .strip_prefix(&format!("Train merge for #{pr} (own "))?
            .strip_suffix(')')?;
        let parent = commit.pointer("/parents/nodes/0/oid")?.as_str()?;
        hgl_ai_proto::check_head(own).ok()?;
        hgl_ai_proto::check_head(parent).ok()?;
        Some(Self {
            own: own.into(),
            parent: parent.into(),
        })
    }

    pub(crate) async fn read(
        gh: &impl crate::exec::Gh,
        settings: &crate::Settings,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> Result<Option<Self>> {
        let query = format!(
            "query TrainMergeParent($owner: String!, $name: String!, $oid: GitObjectID!) {{
              repository(owner: $owner, name: $name) {{
                object(oid: $oid) {{ ... on Commit {{ {TRAIN_MERGE_FIELDS} }} }}
              }}
            }}"
        );
        let pages = crate::exec::graphql(
            gh,
            &query,
            &[
                ("owner", settings.owner.clone()),
                ("name", repo.into()),
                ("oid", head.into()),
            ],
            false,
        )
        .await
        .map_err(crate::redacted_gh_error(
            "checking the train merge's first parent",
        ))?;
        Ok(pages
            .first()
            .and_then(|page| page.pointer("/data/repository/object"))
            .and_then(|commit| Self::from_commit(commit, pr, head, &settings.note_authors)))
    }
}

/// The coordinator's query: one request for every repository (aliases `r0`, `r1`, ...).
/// Comments are read from both ends, so the bot's early summary comment and its latest
/// word are both seen on a long pull request.
pub fn batch_query(n_repos: usize) -> String {
    let vars: String = (0..n_repos).map(|i| format!(", $r{i}: String!")).collect();
    let repos: String = (0..n_repos)
        .map(|i| format!("  r{i}: repository(owner: $owner, name: $r{i}) {{ ...R }}\n"))
        .collect();
    format!(
        "query CoordinatorScan($owner: String!{vars}, $endCursor: String) {{
  rateLimit {{ cost remaining resetAt limit }}
{repos}}}
fragment R on Repository {{
  name
  main: ref(qualifiedName: \"refs/heads/main\") {{ target {{ oid }} }}
  pullRequests(states: OPEN, first: 50, after: $endCursor, orderBy: {{field: CREATED_AT, direction: ASC}}) {{
    totalCount
    pageInfo {{ hasNextPage endCursor }}
    nodes {{
      number isDraft headRefOid headRefName isCrossRepository baseRefName updatedAt url
      labels(first: 100) {{ nodes {{ name }} pageInfo {{ hasNextPage }} }}
      reviewThreads(first: 100) {{ totalCount nodes {{ isResolved }} }}
      early: comments(first: {EARLY}) {{ totalCount nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
      late: comments(last: {LATE}) {{ nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
      reviews(last: 30) {{ nodes {{ author {{ login }} commit {{ oid }} state url }} }}
      commits(last: 1) {{ nodes {{ commit {{ {TRAIN_MERGE_FIELDS} statusCheckRollup {{ state contexts(first: 0) {{
        checkRunCount checkRunCountsByState {{ state count }}
        statusContextCount statusContextCountsByState {{ state count }}
      }} }} }} }} }}
    }}
  }}
}}"
    )
}

/// Train discovery needs only the selected repository's heads and authenticated note windows.
pub(crate) fn train_query() -> String {
    format!(
        "query TrainReady($owner: String!, $r0: String!, $endCursor: String) {{
  rateLimit {{ cost remaining resetAt limit }}
  r0: repository(owner: $owner, name: $r0) {{
    pullRequests(states: OPEN, first: 50, after: $endCursor, orderBy: {{field: CREATED_AT, direction: ASC}}) {{
      pageInfo {{ hasNextPage endCursor }}
      nodes {{
        number isDraft headRefOid headRefName baseRefName url
        labels(first: 100) {{ nodes {{ name }} pageInfo {{ hasNextPage }} }}
        commits(last: 1) {{ nodes {{ commit {{ {TRAIN_MERGE_FIELDS} }} }} }}
        early: comments(first: {EARLY}) {{ totalCount nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
        late: comments(last: {LATE}) {{ nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
      }}
    }}
  }}
}}"
    )
}

/// The `nodes` of the connection at `path`; none when absent.
pub(crate) fn nodes<'a>(v: &'a Value, path: &[&str]) -> &'a [Value] {
    let mut v = v;
    for p in path {
        match v.get(p) {
            Some(x) => v = x,
            None => return &[],
        }
    }
    v.get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn resp(msg: impl Into<String>) -> Error {
    Error::Response {
        what: "graphql batch".into(),
        msg: msg.into(),
    }
}

/// Rows of one batched response, in the order of `repos` then by number, the rate limit,
/// and the repositories the response had nothing for.
pub fn parse_batch(
    v: &Value,
    repos: &[String],
    bot: &str,
    note_authors: &[String],
    owner: &str,
    read: &str,
) -> Result<(Vec<PrInfo>, RateLimit, Vec<String>)> {
    let data = v.get("data").ok_or_else(|| resp("no data"))?;
    let rate = parse_rate(data)?;
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for (i, repo) in repos.iter().enumerate() {
        let Some(r) = data.get(format!("r{i}")).filter(|r| !r.is_null()) else {
            missing.push(repo.clone());
            continue;
        };
        let mut infos: Vec<PrInfo> = nodes(r, &["pullRequests"])
            .iter()
            .filter_map(|p| pr_info(repo, p, bot, note_authors, owner, read))
            .collect();
        infos.sort_by_key(|i| i.row.number);
        out.extend(infos);
    }
    Ok((out, rate, missing))
}

/// The `rateLimit` of a batched response's `data`.
pub fn parse_rate(data: &Value) -> Result<RateLimit> {
    let rl = data.get("rateLimit").ok_or_else(|| resp("no rateLimit"))?;
    Ok(RateLimit {
        limit: rl["limit"].as_u64().unwrap_or(5000),
        cost: rl.get("cost").and_then(Value::as_u64).unwrap_or(0),
        remaining: rl
            .get("remaining")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("no rateLimit.remaining"))?,
        reset_at: rl
            .get("resetAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

/// Comments read from each end of a pull request (`early`, `late` in [`batch_query`]).
const EARLY: usize = 10;
const LATE: usize = 30;

/// When the comments read from both ends do not meet, the `createdAt` of the first `late`
/// comment: the comments before it back to the `early` ones were not read. Without
/// `totalCount`, both full windows count as a gap. A gap with no `late` time to give is
/// `now` (fail closed: nothing before it is known).
fn unread_gap(p: &Value, read: usize, now: &str) -> Option<String> {
    let (early, late) = (nodes(p, &["early"]), nodes(p, &["late"]));
    let total = p
        .get("early")
        .and_then(|e| e.get("totalCount"))
        .and_then(Value::as_u64);
    let gap = match total {
        Some(t) => t > read as u64,
        None => early.len() >= EARLY && late.len() >= LATE,
    };
    if !gap {
        return None;
    }
    let first = late
        .iter()
        .filter_map(|c| c.get("createdAt").and_then(Value::as_str))
        .min();
    Some(first.unwrap_or(now).to_string())
}

fn pr_info(
    repo: &str,
    p: &Value,
    bot: &str,
    note_authors: &[String],
    owner: &str,
    read: &str,
) -> Option<PrInfo> {
    let number = p.get("number")?.as_u64()?;
    let head = p.get("headRefOid")?.as_str()?.to_string();
    let unresolved = nodes(p, &["reviewThreads"])
        .iter()
        .filter(|t| t.get("isResolved").and_then(Value::as_bool) == Some(false))
        .count() as u64;
    let mut seen = HashSet::new();
    let comments: Vec<Comment> = nodes(p, &["early"])
        .iter()
        .chain(nodes(p, &["late"]))
        .filter(|c| match c.get("databaseId").and_then(Value::as_u64) {
            Some(id) => seen.insert(id),
            None => true,
        })
        .map(Comment::from_graphql)
        .collect();
    let reviews: Vec<Review> = nodes(p, &["reviews"])
        .iter()
        .map(Review::from_graphql)
        .collect();
    let view = BotView::of(bot, &comments, &reviews);
    // Across an unread run only the late comments count: the run may hold a later note.
    let gap = unread_gap(p, comments.len(), read);
    let late: Vec<Comment>;
    let read_notes = match gap {
        Some(_) => {
            late = nodes(p, &["late"])
                .iter()
                .map(Comment::from_graphql)
                .collect();
            &late
        }
        None => &comments,
    };
    // Only the fleet's own comments change a note state (anyone can comment).
    let notes = by_note_authors(read_notes, note_authors);
    let carried_ready_at = crate::bot::carried_ready_at(&notes, &head).map(str::to_owned);
    let mark = ready_mark_across(&notes, &head, gap.as_deref());
    let commit = nodes(p, &["commits"])
        .first()
        .and_then(|c| c.get("commit"))
        .filter(|c| c.get("oid").and_then(Value::as_str) == Some(head.as_str()));
    let train_merge = commit.and_then(|c| TrainMerge::from_commit(c, number, &head, note_authors));
    let train_ready_at = train_merge
        .as_ref()
        .filter(|m| m.parent == m.own)
        .and_then(|m| {
            crate::bot::ready_mark_for_train(&notes, &head, Some(&m.own), gap.as_deref()).at
        });
    let rollup = commit.and_then(|c| c.get("statusCheckRollup"));
    let state = rollup.and_then(|r| r.get("state")).and_then(Value::as_str);
    let mut ready_families: Vec<Family> = comments
        .iter()
        .filter(|comment| crate::bot::is_note_author(&comment.author, note_authors))
        .filter_map(|comment| {
            let first = comment.body.lines().next()?.trim();
            let (state, head) = crate::bot::note_header(first)?;
            if state != NoteState::Ready || head.is_none() {
                return None;
            }
            match ready_family(&comment.body) {
                ReadyFamily::Declared(family) => Some(family),
                ReadyFamily::None => None,
                ReadyFamily::Invalid => {
                    tracing::warn!("{repo}#{number}: a Ready comment declares an invalid family; nothing recorded from it");
                    None
                }
            }
        })
        .collect();
    ready_families.sort();
    ready_families.dedup();
    let labels: Vec<String> = nodes(p, &["labels"])
        .iter()
        .filter_map(|label| label["name"].as_str().map(String::from))
        .collect();
    Some(PrInfo {
        risk_high: p
            .pointer("/labels/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            == Some(true)
            || labels
                .iter()
                .any(|name| name.eq_ignore_ascii_case("risk-high")),
        labels,
        row: Row {
            repo: repo.to_string(),
            number,
            draft: p.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
            bot: match view.state_at(&head) {
                BotState::None
                    if !bot.is_empty()
                        && crate::bot_request::requested(&comments, owner, &head) =>
                {
                    BotState::Requested
                }
                state => state,
            },
            unresolved,
            checks: Checks::from_rollup(state),
            updated: read.to_string(),
            head: head.clone(),
            detail: PrDetail {
                counts: rollup.and_then(check_counts),
            },
        },
        branch: p
            .get("headRefName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        cross_repository: p
            .get("isCrossRepository")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        base: p
            .get("baseRefName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        note: note_state(&notes),
        ready_families,
        ready_at: mark.at,
        ready_cleared: mark.cleared,
        carried_ready_at,
        train_merge,
        train_ready_at,
        comment_gap: gap.is_some(),
        url: p
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        review_url: view.review_url(&head).map(String::from),
    })
}

/// Checks passed and in all of a `statusCheckRollup`: check runs that succeeded, were
/// neutral or skipped, and status contexts that succeeded.
fn check_counts(rollup: &Value) -> Option<(u64, u64)> {
    let c = rollup.get("contexts")?;
    let n = |k: &str| c.get(k).and_then(Value::as_u64);
    let passed = |k: &str, ok: &[&str]| -> u64 {
        c.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|s| {
                s.get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| ok.contains(&s))
            })
            .filter_map(|s| s.get("count").and_then(Value::as_u64))
            .sum()
    };
    let total = n("checkRunCount")? + n("statusContextCount").unwrap_or(0);
    let ok = passed("checkRunCountsByState", &["SUCCESS", "NEUTRAL", "SKIPPED"])
        + passed("statusContextCountsByState", &["SUCCESS"]);
    Some((ok, total))
}

/// A time as the protocol writes it: RFC 3339 (`2026-11-27T08:55:49Z`) or the compact
/// `20261127T085549Z`; minutes-only forms (`2026-11-27T08:55Z`) are read too.
pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    for f in ["%Y%m%dT%H%M%SZ", "%Y-%m-%dT%H:%MZ", "%Y-%m-%dT%H:%M:%SZ"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(s, f) {
            return Some(Utc.from_utc_datetime(&t));
        }
    }
    None
}

/// Whether a `hold` value still holds at `now`. A value that names no time holds.
pub fn hold_active(value: &str, now: DateTime<Utc>) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return false;
    }
    match parse_time(v.split_whitespace().next().unwrap_or(v)) {
        Some(t) => now < t,
        None => true,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldChange {
    Set(String),
    Clear,
    Keep,
}

/// What a successful round does to `hold`: set it to the reset time when the allowance is
/// at or below `below`, clear one whose time has passed.
pub fn hold_after(
    rate: &RateLimit,
    below: u64,
    current: Option<&str>,
    now: DateTime<Utc>,
) -> HoldChange {
    if rate.low(below) && !rate.reset_at.is_empty() {
        if current.map(str::trim) == Some(rate.reset_at.as_str()) {
            HoldChange::Keep
        } else {
            HoldChange::Set(rate.reset_at.clone())
        }
    } else if current.is_some_and(|h| !hold_active(h, now)) {
        HoldChange::Clear
    } else {
        HoldChange::Keep
    }
}

/// The `hold` value after a rate-limited round: the reset time GitHub gave, else the last
/// known one when it is still ahead, else an hour from now.
pub fn hold_on_limit(
    hint: Option<DateTime<Utc>>,
    last: Option<&RateLimit>,
    now: DateTime<Utc>,
) -> String {
    let last = last
        .and_then(|r| parse_time(&r.reset_at))
        .filter(|t| *t > now);
    let t = hint
        .filter(|t| *t > now)
        .or(last)
        .unwrap_or(now + chrono::Duration::hours(1));
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The same-repository open pull request on each task's current implementor branch.
pub fn task_prs(trees: &[TreeRecord], now: &[PrInfo]) -> Vec<(String, u64, u64)> {
    let mut out: Vec<_> = now
        .iter()
        .filter(|i| !i.cross_repository)
        .filter_map(|i| {
            let issue = state::branch_task(trees, &i.row.repo, &i.branch)?;
            Some((i.row.repo.clone(), issue, i.row.number))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A change on a `ready` or `approved` pull request the controller must hear about now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub repo: String,
    pub number: u64,
    pub task: Option<u64>,
    pub head: String,
    pub note: NoteState,
    pub finding: bool,
    pub failing: bool,
    pub url: String,
}

impl Alert {
    /// The note body (PROTO-11: the first line names the sender and the action).
    pub fn body(&self) -> String {
        let what = match (self.finding, self.failing) {
            (true, true) => "a review bot finding and a failing check",
            (true, false) => "a review bot finding",
            _ => "a failing check",
        };
        let state = match self.note {
            NoteState::Ready => "ready",
            _ => "approved",
        };
        let target = self.task.map_or_else(
            || format!("{}#{}", self.repo, self.number),
            |task| format!("{}#{} → PR #{}", self.repo, task, self.number),
        );
        format!(
            "[coord] Alert: {target} at {} ({state}) has {what} at this head.\n{}\n",
            short(&self.head),
            self.url
        )
    }
}

/// Alerts for pull requests whose latest note is `ready` or `approved` and that gained a bot
/// finding or a failing check since the previous table (a new head counts as a change).
/// A pull request the previous table did not have raises nothing.
pub fn alerts(prev: &[Row], now: &[PrInfo], trees: &[TreeRecord]) -> Vec<Alert> {
    let before: BTreeMap<(&str, u64), &Row> = prev
        .iter()
        .map(|r| ((r.repo.as_str(), r.number), r))
        .collect();
    let tasks: BTreeMap<(String, u64), u64> = task_prs(trees, now)
        .into_iter()
        .map(|(repo, issue, pr)| ((repo, pr), issue))
        .collect();
    let mut out = Vec::new();
    for i in now {
        let Some(note) = i
            .note
            .filter(|n| matches!(n, NoteState::Ready | NoteState::Approved))
        else {
            continue;
        };
        let Some(p) = before.get(&(i.row.repo.as_str(), i.row.number)) else {
            continue;
        };
        let moved = p.head != i.row.head;
        let finding = i.row.bot == BotState::Findings && (moved || p.bot != BotState::Findings);
        let failing = i.row.checks == Checks::Fail && (moved || p.checks != Checks::Fail);
        if finding || failing {
            out.push(Alert {
                repo: i.row.repo.clone(),
                number: i.row.number,
                task: tasks.get(&(i.row.repo.clone(), i.row.number)).copied(),
                head: i.row.head.clone(),
                note,
                finding,
                failing,
                url: if finding {
                    i.review_url.clone().unwrap_or_else(|| i.url.clone())
                } else {
                    i.url.clone()
                },
            });
        }
    }
    out
}

/// A table older than this is not used to decide anything (docs/protocol.md §8).
pub const STALE_AFTER: chrono::Duration = chrono::Duration::minutes(15);

/// What a fresh table says about landing one pull request at one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableWord {
    /// Read GitHub: the table is stale, has no row for it, names another head, or says it
    /// can land.
    Ask(String),
    /// Not yet: no GitHub call is worth making.
    NotYet(String),
}

/// Defer on a failed hosted check in required mode. The gate reads the current review threads
/// and, in advisory mode, the checks and local verdicts.
pub fn table_word(
    text: Option<&str>,
    repo: &str,
    number: u64,
    head: &str,
    require_hosted_checks: bool,
    now: DateTime<Utc>,
) -> TableWord {
    let Some(text) = text else {
        return TableWord::Ask("no table".into());
    };
    let t = Table::parse(text);
    match parse_time(&t.read) {
        Some(read) if now - read <= STALE_AFTER => {}
        _ => return TableWord::Ask("the table is stale".into()),
    }
    let Some(r) = t.rows.iter().find(|r| r.repo == repo && r.number == number) else {
        return TableWord::Ask("no row for it".into());
    };
    if r.head != head {
        return TableWord::Ask(format!("the table shows head {}", short(&r.head)));
    }
    if require_hosted_checks && r.checks == Checks::Fail {
        TableWord::NotYet("a check failed".into())
    } else {
        TableWord::Ask("the table has no blocking check".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{fixture, json};

    const BOT: &str = "chatgpt-codex-connector";
    const READ: &str = "20260105T120000Z";

    #[test]
    fn routing_reads_the_risk_high_label_from_the_pr_snapshot() {
        let mut pr = serde_json::json!({"number": 11, "headRefOid": "a".repeat(40)});
        for (name, more, forwards) in [
            ("tier-3", false, false),
            ("Risk-High", false, true),
            ("tier-3", true, true),
        ] {
            pr["labels"] =
                serde_json::json!({"nodes":[{"name": name}], "pageInfo":{"hasNextPage": more}});
            assert_eq!(
                pr_info("alpha", &pr, BOT, &[], "owner", READ)
                    .unwrap()
                    .risk_high,
                forwards
            );
        }
    }

    fn repos() -> Vec<String> {
        ["alpha", "beta", "gamma"].map(String::from).to_vec()
    }

    fn batch() -> (Vec<PrInfo>, RateLimit, Vec<String>) {
        parse_batch(
            &json("coord-batch.json"),
            &repos(),
            BOT,
            &fleet(),
            "owner",
            READ,
        )
        .unwrap()
    }

    /// The fixtures' fleet account.
    fn fleet() -> Vec<String> {
        vec!["octo".into()]
    }

    /// alpha#11 of the fixture with more late comments: `(author, body, created_at)`.
    fn alpha11_with(extra: &[(&str, &str, &str)]) -> PrInfo {
        let mut v = json("coord-batch.json");
        let late = v
            .pointer_mut("/data/r0/pullRequests/nodes")
            .and_then(Value::as_array_mut)
            .unwrap()
            .iter_mut()
            .find(|p| p["number"] == 11)
            .unwrap()
            .pointer_mut("/late/nodes")
            .and_then(Value::as_array_mut)
            .unwrap();
        for (i, (author, body, at)) in extra.iter().enumerate() {
            late.push(serde_json::json!({
                "databaseId": 900_000 + i, "author": {"login": author}, "body": body,
                "createdAt": at, "updatedAt": at,
            }));
        }
        let (infos, ..) = parse_batch(&v, &repos(), BOT, &fleet(), "owner", READ).unwrap();
        infos.into_iter().find(|i| i.row.number == 11).unwrap()
    }

    /// alpha#11 of the fixture as a round reads it when `early` reports `total` comments; its
    /// `Ready` (the first comment) only in `early` when `total` is over 2.
    fn alpha11_total(total: Option<u64>, extra: &[(&str, &str, &str)]) -> PrInfo {
        alpha11_shaped(total, extra, |_| {})
    }

    /// [`alpha11_total`], with `shape` applied to the pull request's JSON last.
    fn alpha11_shaped(
        total: Option<u64>,
        extra: &[(&str, &str, &str)],
        shape: impl Fn(&mut Value),
    ) -> PrInfo {
        let mut v = json("coord-batch.json");
        let pr = v
            .pointer_mut("/data/r0/pullRequests/nodes")
            .and_then(Value::as_array_mut)
            .unwrap()
            .iter_mut()
            .find(|p| p["number"] == 11)
            .unwrap();
        match total {
            Some(t) => pr["early"]["totalCount"] = t.into(),
            None => {
                pr["early"].as_object_mut().unwrap().remove("totalCount");
            }
        }
        let late = pr["late"]["nodes"].as_array_mut().unwrap();
        if total.is_some_and(|t| t > 2) {
            late.remove(0);
        }
        for (i, (author, body, at)) in extra.iter().enumerate() {
            late.push(serde_json::json!({
                "databaseId": 900_000 + i, "author": {"login": author}, "body": body,
                "createdAt": at, "updatedAt": at,
            }));
        }
        shape(pr);
        let (infos, ..) = parse_batch(&v, &repos(), BOT, &fleet(), "owner", READ).unwrap();
        infos.into_iter().find(|i| i.row.number == 11).unwrap()
    }

    #[test]
    fn across_a_gap_early_comments_are_not_read() {
        // The early Ready in the same second as the first late comment: still not read.
        let same = alpha11_shaped(Some(99), &[], |pr| {
            pr["early"]["nodes"][0]["createdAt"] = "2026-01-05T09:01:00Z".into();
        });
        assert_eq!((same.note, &same.ready_at), (None, &None));
        assert_eq!(same.ready_cleared.as_deref(), Some("2026-01-05T09:01:00Z"));
        // Fail closed: a gap with no late comment, or none with a time, clears at the read.
        for shape in [
            (|pr: &mut Value| pr["late"]["nodes"] = serde_json::json!([])) as fn(&mut Value),
            |pr: &mut Value| {
                for c in pr["late"]["nodes"].as_array_mut().unwrap() {
                    c.as_object_mut().unwrap().remove("createdAt");
                }
            },
        ] {
            let i = alpha11_shaped(Some(99), &[], shape);
            assert_eq!((i.note, &i.ready_at), (None, &None));
            assert_eq!(i.ready_cleared.as_deref(), Some(READ));
        }
    }

    #[test]
    fn an_unread_run_of_comments_clears_ready() {
        let read = alpha11_total(None, &[]);
        let n = 2; // the fixture's alpha#11 comments, each in both windows
        assert_eq!(read.ready_at.as_deref(), Some("2026-01-05T09:00:00Z"));
        assert_eq!(
            alpha11_total(Some(n), &[]).ready_at,
            read.ready_at,
            "all read"
        );
        // More comments than were read: the first late comment starts after a gap.
        let gapped = alpha11_total(Some(n + 1), &[]);
        assert_eq!(gapped.ready_at, None);
        assert_eq!(gapped.note, None, "the latest note may be in the gap");
        let first_late = "2026-01-05T09:01:00Z";
        assert_eq!(gapped.ready_cleared.as_deref(), Some(first_late));
        // An approval after the gap does not bring the early Ready back; a Ready does.
        let approved = [("octo", "[claude] Approved.", "2026-01-05T10:00:00Z")];
        let after = alpha11_total(Some(99), &approved);
        assert_eq!(
            (after.note, after.ready_at),
            (Some(NoteState::Approved), None)
        );
        let ready = [(
            "octo",
            "[codex] Ready: alpha#11 at 11111111",
            "2026-01-05T11:00:00Z",
        )];
        assert_eq!(
            alpha11_total(Some(99), &ready).ready_at.as_deref(),
            Some("2026-01-05T11:00:00Z")
        );
    }

    #[test]
    fn only_the_fleets_comments_are_notes() {
        const READY_AT: &str = "2026-01-05T09:00:00Z";
        const T10: &str = "2026-01-05T10:00:00Z";
        const T11: &str = "2026-01-05T11:00:00Z";
        const BACK: &str = "[claude] Sent back: no";
        const READY: &str = "[codex] Ready: alpha#11 at 11111111";
        // The fixture's Ready is by the fleet account; read with another fleet, it is not.
        let (infos, ..) = parse_batch(
            &json("coord-batch.json"),
            &repos(),
            BOT,
            &["x".into()],
            "owner",
            READ,
        )
        .unwrap();
        let alpha11 = infos.iter().find(|i| i.row.number == 11).unwrap();
        assert_eq!((alpha11.note, &alpha11.ready_at), (None, &None));
        // A stranger's later Sent back changes nothing; the fleet's clears Ready.
        let foreign = alpha11_with(&[("stranger", BACK, T10)]);
        assert_eq!(foreign.note, Some(NoteState::Ready));
        assert_eq!(foreign.ready_at.as_deref(), Some(READY_AT));
        assert_eq!(foreign.ready_cleared, None);
        let own = alpha11_with(&[("octo", BACK, T10)]);
        assert_eq!(own.note, Some(NoteState::Sendback));
        assert_eq!(
            (own.ready_at, own.ready_cleared.as_deref()),
            (None, Some(T10))
        );
        // After the fleet's Sent back, a stranger's Ready at the head gives no place back;
        // the fleet's does.
        let foreign = alpha11_with(&[("octo", BACK, T10), ("stranger", READY, T11)]);
        assert_eq!(foreign.note, Some(NoteState::Sendback));
        assert_eq!(foreign.ready_at, None);
        let own = alpha11_with(&[("octo", BACK, T10), ("octo", READY, T11)]);
        assert_eq!(own.note, Some(NoteState::Ready));
        assert_eq!(own.ready_at.as_deref(), Some(T11));
    }

    #[test]
    fn ready_families_use_both_comment_windows_at_any_head() {
        let ready = "[kimi] Ready: alpha#11 at 11111111\nAuthor w14, family kimi, model kimi-code/k3.1-pro.";
        assert_eq!(
            alpha11_with(&[("octo", ready, "2026-01-05T10:00:00Z")]).ready_families,
            [Family::Kimi]
        );

        let claude =
            "[claude] Ready: alpha#11 at 22222222\nModel: claude family, claude-opus-5-5 (w10).";
        let gpt =
            "[codex] Ready: alpha#11 at 11111111\nAuthor w4, family gpt, model gpt-6.2-astra.";
        let info = alpha11_shaped(Some(99), &[("octo", gpt, "2026-01-05T13:00:00Z")], |pr| {
            pr["early"]["nodes"][0]["body"] = claude.into()
        });
        assert_eq!(info.ready_families, [Family::Claude, Family::Gpt]);
        assert_eq!(info.ready_at.as_deref(), Some("2026-01-05T13:00:00Z"));
    }

    fn declared(family: Family) -> ReadyFamily {
        ReadyFamily::Declared(family)
    }

    #[test]
    fn ready_566_model_wording_records_its_family() {
        assert_eq!(
            ready_family(&crate::testutil::fixture("ready-566.txt")),
            declared(Family::Claude)
        );
    }

    #[test]
    fn ready_609_semicolon_wording_records_its_family() {
        assert_eq!(
            ready_family(&crate::testutil::fixture("ready-609.txt")),
            declared(Family::Kimi)
        );
        let ReadyFamily::Declared(hyphenated) = ready_family(
            "[codex] Ready: alpha#7 at 11111111\nAuthor w1, family custom-family, model test.",
        ) else {
            panic!("no family");
        };
        assert_eq!(hyphenated.as_str(), "custom-family");
    }

    #[test]
    fn ready_629_and_630_declare_families_without_seats() {
        for (fixture, family) in [
            ("ready-629.txt", Family::Kimi),
            ("ready-630.txt", Family::Gpt),
        ] {
            let body = crate::testutil::fixture(fixture);
            assert_eq!(ready_family(&body), declared(family));
            let info = alpha11_with(&[("octo", &body, "2026-01-05T10:00:00Z")]);
            assert_eq!(info.ready_families, [family]);
        }
    }

    #[test]
    fn ready_family_comes_only_from_a_declaration() {
        for (fixture, family) in [
            ("ready-25.txt", Family::Claude),
            ("ready-357.txt", Family::Gpt),
            ("ready-530.txt", Family::Gpt),
        ] {
            let body = crate::testutil::fixture(fixture);
            assert_eq!(ready_family(&body), declared(family), "{fixture}");
        }
        assert_eq!(ready_family("GPT family"), declared(Family::Gpt));
        assert_eq!(ready_family("Claude family"), declared(Family::Claude));
        for prose in [
            "The early family recording is filed as #34.",
            "Familywise, gpt is fine.",
            "Checks the reviewer family check.",
            "Model gpt-6.2-sol. Closes #1.",
            "(OpenAI gpt-6.1-terra)",
        ] {
            assert_eq!(ready_family(prose), ReadyFamily::None, "{prose}");
        }
    }

    /// The headers r5 named at 4c0d7a51: parenthesized GPT (#424, #508, #549) and the
    /// seat-prefixed Claude (#421), as posted.
    #[test]
    fn ready_family_reads_historical_headers() {
        for (header, family) in [
            (
                "[codex] Ready: hgl-ai#424 at c6a0a15c1e1238ba01ddbf65d9c3e677015ff3f0 (w1, family gpt, model gpt-6.2-astra)",
                Family::Gpt,
            ),
            (
                "[codex] Ready: hgl-ai#508 for #445 at 85c6f4e36dfcb742411027b5a85bb8f72850e4c0 (w2, family gpt, model gpt-6.2-sol)",
                Family::Gpt,
            ),
            (
                "[codex] Ready: hgl-ai#549 at 8ca1d2a7b532d95d0a4bd8e4adf4928a7d79f70a (family gpt, model gpt-6.1-terra).",
                Family::Gpt,
            ),
            (
                "[claude] Ready: hgl-ai#421 (issue #407) at f69bf83e13005488963a7caab7b1968998a0ed43, answering the r5 sendback at 48209a40 (review 6111800469). w8, claude family, claude-opus-5-5.",
                Family::Claude,
            ),
            (
                "[claude] Ready: hgl-ai#162 at 11111111 (w4, claude, claude-opus-5-5)",
                Family::Claude,
            ),
            (
                "[codex] Ready: hgl-ai#303 at 11111111 (gpt / gpt-6.2-sol).",
                Family::Gpt,
            ),
            (
                "[codex] Ready: hgl-ai#154 at 11111111 (gpt/gpt-6.1-terra).",
                Family::Gpt,
            ),
            (
                "[claude] Ready: hgl-ai#192 at 11111111. Model: claude-opus-5-5 (claude).",
                Family::Claude,
            ),
            (
                "[kimi] Ready: hgl-ai#1 at 11111111\nModel: kimi / kimi-code/k3.1-pro.",
                Family::Kimi,
            ),
            (
                "[codex] Ready: hgl-ai#1 at 11111111\nFamily/model: gpt / gpt-6.1-terra.",
                Family::Gpt,
            ),
        ] {
            assert_eq!(ready_family(header), declared(family), "{header}");
        }
    }

    /// The whole declared value must be a family name: no prefix of it is recorded, and no
    /// other field of the comment stands in for it.
    #[test]
    fn ready_family_validates_the_whole_declared_value() {
        for body in [
            "Family bad_name, model x",
            "[codex] Ready: alpha#7 at 11111111\nAuthor w1, family bad_name, model test.",
            "[codex] Ready: alpha#7 at 11111111\nSeat w1; family abcdefghijklmnopqrstuvwxyz; model test.",
            "[codex] Ready: alpha#7 at 11111111 (family gpt$, model gpt-6.2-sol)",
            "[claude] Ready: alpha#7 at 11111111. Model: bad_name family, claude-opus-5-5.",
            "[claude] Ready: alpha#7 at 11111111. Family: x_y.\nModel: claude family, claude-opus-5-5.",
            "[claude] Ready: alpha#7 at 11111111\nModel: claude family, claude-opus-5-5.\nFamily: bad_name.",
            "[claude] Ready: alpha#7 at 11111111 (w8, claude family, claude-opus-5-5). Author w8, family x_y.",
            "[codex] Ready: alpha#7 at 11111111\nFamily: `gp*t`, model gpt-6.2-sol.",
            "[codex] Ready: alpha#7 at 11111111\nFamily: `**gpt**`, model gpt-6.2-sol.",
            "[codex] Ready: alpha#7 at 11111111\nFamily: g`p`t, model gpt-6.2-sol.",
        ] {
            assert_eq!(ready_family(body), ReadyFamily::Invalid, "{body}");
        }
        for value in ["gpt", "`gpt`", "**gpt**", "*gpt*", "**`gpt`**"] {
            let body =
                format!("[codex] Ready: alpha#7 at 11111111\nFamily: {value}, model gpt-6.2-sol.");
            assert_eq!(ready_family(&body), declared(Family::Gpt), "{body}");
        }
        assert_eq!(
            ready_family("[codex] Ready: alpha#7 at 11111111\n**Family: gpt**, `gpt-6.2-sol`."),
            declared(Family::Gpt)
        );
        assert_eq!(
            ready_family("[claude] Ready: alpha#7 at 11111111 (w4, `claude`, `claude-opus-5-5`)"),
            declared(Family::Claude)
        );
        let longest = "a".repeat(23);
        assert_eq!(
            ready_family(&format!("Family {longest}, model x")),
            declared(longest.parse().unwrap())
        );
        let info = alpha11_with(&[(
            "octo",
            "[codex] Ready: alpha#11 at 11111111\nAuthor w1, family bad_name, model gpt-6.2-sol.",
            "2026-01-05T10:00:00Z",
        )]);
        assert!(info.ready_families.is_empty());
    }

    /// r5's PR-table cases at cc166411 (hgl-ai#655), through `parse_batch`: a label in its own
    /// markup is a label, and a code span's contents stay literal through value validation.
    #[test]
    fn ready_markdown_edge_cases_through_the_pr_table() {
        let families =
            |body: &str| alpha11_with(&[("octo", body, "2026-01-05T10:00:00Z")]).ready_families;
        let ready = "[codex] Ready: alpha#11 at 11111111";
        assert_eq!(
            families(&format!("{ready}\n**Family:** gpt")),
            [Family::Gpt]
        );
        for body in [
            format!("{ready}\n**Family:** bad_name\nFamily: claude"),
            format!("{ready}\nFamily: claude\n**Family:** bad_name"),
            format!("{ready}\n`Family: **gpt**`"),
            format!("{ready} (`**gpt**`, gpt-6.2-sol)"),
        ] {
            assert_eq!(families(&body), [], "{body}");
            assert_eq!(ready_family(&body), ReadyFamily::Invalid, "{body}");
        }
    }

    /// Label markup is matched on the label alone, in every label form; values keep theirs.
    #[test]
    fn ready_family_reads_marked_labels_and_literal_code() {
        let ready = "[codex] Ready: alpha#7 at 11111111";
        for line in [
            "**Family:** gpt",
            "**Family**: gpt",
            "*Family:* gpt",
            "__Family:__ gpt",
            "`Family:` gpt",
            "`Family:` `gpt`",
            "**Family:** **gpt**",
            "**Family:** `gpt`, **Model:** `gpt-6.2-sol`",
            "**Model family:** gpt",
            "**Author:** gpt **family**",
            "`**Family:** gpt`",
            "**Model:** gpt-6.2-sol (gpt)",
            "**Model:** `gpt`, `gpt-6.2-sol`",
        ] {
            let body = format!("{ready}\n{line}");
            assert_eq!(ready_family(&body), declared(Family::Gpt), "{line}");
        }
        for line in [
            "**Family:** bad_name",
            "**Family:** **gpt*",
            "`Family:` `**gpt**`",
            "`Family: *gpt*`",
            "`Family: ``gpt```",
            "`gpt family**`, gpt-6.2-sol",
            "`**gpt**`/gpt-6.2-sol",
            "w4, `*gpt*`, `gpt-6.2-sol`",
            "**Family:* gpt",
            "**Family:** gpt\nFamily: ``bad_name```",
        ] {
            let body = format!("{ready}\n{line}");
            assert_eq!(ready_family(&body), ReadyFamily::Invalid, "{line}");
        }
        // Prose stays prose.
        for line in ["the **family** is done", "**Family** of models"] {
            let body = format!("{ready}\n{line}");
            assert_eq!(ready_family(&body), ReadyFamily::None, "{line}");
        }
    }

    /// Real Ready comments from hgl-ai's last 200 pull requests (#153 to #648), host details
    /// redacted, each with the family it declares. A model name alone declares none.
    #[test]
    fn ready_family_reads_the_historical_corpus() {
        let corpus = crate::testutil::fixture("ready-corpus.jsonl");
        let mut declared_count = 0;
        let mut seen = std::collections::BTreeSet::new();
        for line in corpus.lines() {
            let entry: Value = serde_json::from_str(line).unwrap();
            let comment = entry["comment"].as_u64().unwrap();
            let body = entry["body"].as_str().unwrap();
            let want = match entry["family"].as_str() {
                Some(family) => {
                    declared_count += 1;
                    declared(family.parse().unwrap())
                }
                None => ReadyFamily::None,
            };
            assert_eq!(ready_family(body), want, "comment {comment}");
            seen.insert(comment);
        }
        assert_eq!(seen.len(), 516);
        assert_eq!(declared_count, 457);
        for comment in [7281889216, 7281692578, 7288852091, 7278677236] {
            assert!(seen.contains(&comment), "{comment}");
        }
    }

    #[test]
    fn request_marker_is_scoped_to_owner_and_head() {
        let head = "1111111111111111111111111111111111111111";
        let mut p = serde_json::json!({"number":7, "headRefOid":head, "isDraft":false,
            "early":{"nodes":[]}, "late":{"nodes":[]}});
        let comment = |author: &str, sha: &str| serde_json::json!({"author":{"login":author}, "body":crate::bot_request::body(sha)});
        p["late"]["nodes"] = serde_json::json!([comment("other", head)]);
        assert_eq!(
            pr_info("alpha", &p, BOT, &fleet(), "owner", READ)
                .unwrap()
                .row
                .bot,
            BotState::None
        );
        p["late"]["nodes"] =
            serde_json::json!([comment("owner", "2222222222222222222222222222222222222222")]);
        assert_eq!(
            pr_info("alpha", &p, BOT, &fleet(), "owner", READ)
                .unwrap()
                .row
                .bot,
            BotState::None
        );
        p["late"]["nodes"] = serde_json::json!([comment("owner", head)]);
        let row = pr_info("alpha", &p, BOT, &fleet(), "owner", READ)
            .unwrap()
            .row;
        assert_eq!(row.bot, BotState::Requested);
        let table = Table {
            rows: vec![row],
            ..Table::default()
        };
        assert_eq!(Table::parse(&table.render()), table);
    }

    #[test]
    fn rows_from_a_batch() {
        let (infos, rate, missing) = batch();
        assert_eq!(
            rate,
            RateLimit {
                limit: 5000,
                cost: 13,
                remaining: 4945,
                reset_at: "2026-01-05T12:55:49Z".into()
            }
        );
        assert_eq!(missing, ["gamma"]);
        let t = Table {
            read: READ.into(),
            rate: Some(rate),
            rows: infos.iter().map(|i| i.row.clone()).collect(),
            conflicts: None,
        };
        assert_eq!(t.render(), fixture("coord-batch.prs"));
        let by = |n: u64| infos.iter().find(|i| i.row.number == n).unwrap();
        assert_eq!(by(11).note, Some(NoteState::Ready));
        assert_eq!(by(12).note, Some(NoteState::Approved));
        assert_eq!(
            by(12).review_url.as_deref(),
            Some("https://github.com/o/alpha/pull/12#pullrequestreview-9")
        );
        assert_eq!(by(13).note, None);
        // Ready order (WORK-6): the Ready comment at the head; an approval with no Ready
        // comment read gives no place.
        assert_eq!(by(11).ready_at.as_deref(), Some("2026-01-05T09:00:00Z"));
        assert_eq!(by(12).ready_at, None);
        assert_eq!(by(13).ready_at, None);
    }

    #[test]
    fn table_round_trip() {
        let text = fixture("coord-batch.prs");
        let t = Table::parse(&text);
        assert_eq!(t.render(), text);
        assert_eq!(t.rows.len(), 6);
        assert!(Table::parse("garbage\nalpha\tx\n").rows.is_empty());
        assert_eq!(t.rows[0].detail.counts, Some((3, 3)));
        // A line before its row, for no row or without counts: nothing, and nothing written.
        let row = "alpha\t9\t9999\topen\tnone\t0\tnone\tT\n";
        let t = Table::parse(&format!(
            "# pr\talpha\t9\t1\t1\n{row}# pr\tbeta\t9\t1\t1\n# pr\talpha\t9\t-\t-\n"
        ));
        assert_eq!(t.rows[0].detail, PrDetail::default());
        assert_eq!(t.render(), format!("# read \n{row}"));
        // A later field (a newer writer's) is skipped, not written back.
        let t = Table::parse(&format!("{row}# pr\talpha\t9\t2\t5\tlater\n"));
        assert_eq!(t.rows[0].detail.counts, Some((2, 5)));
        assert_eq!(t.render(), format!("# read \n{row}# pr\talpha\t9\t2\t5\n"));
    }

    #[test]
    fn check_counts_of_a_rollup() {
        let v = serde_json::json!({"state": "FAILURE", "contexts": {
            "checkRunCount": 4,
            "checkRunCountsByState": [
                {"state": "SUCCESS", "count": 1}, {"state": "NEUTRAL", "count": 1},
                {"state": "SKIPPED", "count": 1}, {"state": "FAILURE", "count": 1}],
            "statusContextCount": 2,
            "statusContextCountsByState": [{"state": "SUCCESS", "count": 1}, {"state": "PENDING", "count": 1}]
        }});
        assert_eq!(check_counts(&v), Some((4, 6)));
        assert_eq!(check_counts(&serde_json::json!({"state": "SUCCESS"})), None);
    }

    #[test]
    fn query_names_every_repo() {
        let q = batch_query(3);
        assert!(
            q.contains("$r2: String!") && q.contains("r2: repository(owner: $owner, name: $r2)")
        );
        assert!(!q.contains("$r3"));
        assert!(q.contains("rateLimit { cost remaining resetAt limit }"));
    }

    #[test]
    fn rollup_states() {
        assert_eq!(Checks::from_rollup(None), Checks::None);
        assert_eq!(Checks::from_rollup(Some("SUCCESS")), Checks::Pass);
        assert_eq!(Checks::from_rollup(Some("ERROR")), Checks::Fail);
        assert_eq!(Checks::from_rollup(Some("EXPECTED")), Checks::Pending);
    }

    fn at(s: &str) -> DateTime<Utc> {
        parse_time(s).unwrap()
    }

    #[test]
    fn hold() {
        let now = at("2026-01-05T12:00:00Z");
        assert!(hold_active("2026-01-05T12:55:49Z", now));
        assert!(hold_active("20260105T125549Z", now));
        assert!(!hold_active("2026-01-05T11:59Z", now));
        assert!(
            hold_active("until the owner says", now),
            "a hold without a time holds"
        );
        assert!(!hold_active("", now));
        let low = RateLimit {
            limit: 5000,
            cost: 13,
            remaining: 40,
            reset_at: "2026-01-05T12:55:49Z".into(),
        };
        let ok = RateLimit {
            remaining: 4000,
            ..low.clone()
        };
        assert_eq!(
            hold_after(&low, 100, None, now),
            HoldChange::Set("2026-01-05T12:55:49Z".into())
        );
        assert_eq!(
            hold_after(&low, 100, Some("2026-01-05T12:55:49Z"), now),
            HoldChange::Keep
        );
        assert_eq!(
            hold_after(&ok, 100, Some("2026-01-05T11:00:00Z"), now),
            HoldChange::Clear
        );
        assert_eq!(hold_after(&ok, 100, None, now), HoldChange::Keep);
        let scaled = |remaining| RateLimit {
            limit: 12000,
            remaining,
            ..ok.clone()
        };
        assert!(scaled(2400).low(100));
        assert!(!scaled(2401).low(100));
        assert!(scaled(2500).low(2500));
        assert_eq!(
            hold_on_limit(Some(at("2026-01-05T12:30:00Z")), Some(&low), now),
            "2026-01-05T12:30:00Z"
        );
        assert_eq!(hold_on_limit(None, Some(&low), now), "2026-01-05T12:55:49Z");
        assert_eq!(hold_on_limit(None, None, now), "2026-01-05T13:00:00Z");
    }

    #[test]
    fn landing_from_the_table() {
        let text = fixture("coord-batch.prs");
        let now = at("2026-01-05T12:05:00Z");
        let h = |c: &str| c.repeat(40);
        let w =
            |n: u64, head: &str, required| table_word(Some(&text), "alpha", n, head, required, now);
        assert_eq!(
            w(12, &h("2"), true),
            TableWord::NotYet("a check failed".into())
        );
        assert!(matches!(w(12, &h("2"), false), TableWord::Ask(_)));
        for (n, sha) in [(11, "1"), (13, "3"), (14, "4"), (12, "9"), (99, "9")] {
            assert!(matches!(w(n, &h(sha), true), TableWord::Ask(_)));
        }
        assert!(matches!(
            table_word(Some(&text), "beta", 3, &"a3".repeat(20), true, now),
            TableWord::Ask(_)
        ));
        let late = at("2026-01-05T12:20:01Z");
        assert!(matches!(
            table_word(Some(&text), "alpha", 12, &h("2"), true, late),
            TableWord::Ask(_)
        ));
        assert!(matches!(
            table_word(None, "alpha", 12, &h("2"), true, now),
            TableWord::Ask(_)
        ));
    }

    #[test]
    fn task_prs_match_the_tree_branch_and_name_the_issue_in_alerts() {
        let (infos, _, _) = batch();
        let branch = &infos.iter().find(|i| i.row.number == 11).unwrap().branch;
        let tree: TreeRecord = serde_json::from_value(serde_json::json!({
            "host": "lab1", "seat": "w1", "task": {"repo": "alpha", "issue": 552},
            "branch": branch, "path": "/w", "created_at": "20261201T000000Z"
        }))
        .unwrap();
        let trees = [tree];
        assert_eq!(task_prs(&trees, &infos), [("alpha".into(), 552, 11)]);
        let prev = Table::parse(&fixture("coord-prev.prs")).rows;
        let a = alerts(&prev, &infos, &trees);
        assert_eq!(a[0].task, Some(552));
        assert!(a[0].body().starts_with("[coord] Alert: alpha#552 → PR #11"));
        let fork = alpha11_shaped(None, &[], |pr| {
            pr["isCrossRepository"] = true.into();
        });
        assert!(fork.cross_repository);
        assert!(task_prs(&trees, &[fork]).is_empty());
    }

    #[test]
    fn alert_diffing() {
        let (infos, _, _) = batch();
        let prev = Table::parse(&fixture("coord-prev.prs")).rows;
        let a = alerts(&prev, &infos, &[]);
        // 11: ready, bot clean before, findings now. 12: approved, checks pass before, fail now.
        // 13: findings but no note. 14: draft, not in the previous table.
        let got: Vec<(u64, bool, bool)> =
            a.iter().map(|x| (x.number, x.finding, x.failing)).collect();
        assert_eq!(got, [(11, true, false), (12, false, true)]);
        assert!(
            a[0].body().starts_with(
                "[coord] Alert: alpha#11 at 11111111 (ready) has a review bot finding"
            )
        );
        assert!(a[1].body().contains("(approved) has a failing check"));
        // The same state again raises nothing.
        let same: Vec<Row> = infos.iter().map(|i| i.row.clone()).collect();
        assert!(alerts(&same, &infos, &[]).is_empty());
        // A new head with the same failing state does.
        let mut moved = same.clone();
        moved.iter_mut().find(|r| r.number == 12).unwrap().head = "f".repeat(40);
        assert_eq!(alerts(&moved, &infos, &[]).len(), 1);
    }
}
