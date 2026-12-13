//! The review bot's state at an exact head, read from its comments and reviews.
//!
//! The Codex connector speaks in three ways, all kept from the shell gate:
//! - one summary comment it rewrites, holding `codex-review-state:v1 {json}` with a
//!   `commit_sha`, `has_any_findings` and `status` per review kind;
//! - a receipt comment `Didn't find any major issues` naming ``**Reviewed commit:** `<10 hex>` ``
//!   (its state record is sometimes left with no verdict for a review that found nothing);
//! - a pull request review on the commit when it has findings;
//! - and, when its quota is spent, a comment saying `reached your Codex usage limits`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub use crate::forge::{Comment, Review};

const STATE_MARKER: &str = "codex-review-state:v1";
const CLEAN_PHRASE: &str = "find any major issues";
const LIMIT_PHRASE: &str = "reached your Codex usage limits";
/// What a comment says to ask the bot for a review.
pub const REQUEST: &str = "@codex review";

static REVIEWED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Reviewed commit:\*\*\s*`([0-9a-f]{7,40})`").unwrap());

pub(crate) fn clean_receipt_head(comment: &Comment) -> Option<&str> {
    if !comment.body.contains(CLEAN_PHRASE) {
        return None;
    }
    REVIEWED.captures(&comment.body)?.get(1).map(|m| m.as_str())
}

/// Whether `login` is the configured bot; REST adds `[bot]`, GraphQL does not.
pub fn is_bot(login: &str, bot: &str) -> bool {
    !bot.is_empty() && login.strip_suffix("[bot]").unwrap_or(login) == bot
}

/// The bot's state at one head (docs/protocol.md §8 `BOT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotState {
    Clean,
    Findings,
    Running,
    Requested,
    None,
    Limit,
}

impl BotState {
    pub fn as_str(self) -> &'static str {
        match self {
            BotState::Clean => "clean",
            BotState::Findings => "findings",
            BotState::Running => "running",
            BotState::Requested => "requested",
            BotState::None => "none",
            BotState::Limit => "limit",
        }
    }
    pub fn parse(s: &str) -> Option<BotState> {
        Some(match s {
            "clean" => BotState::Clean,
            "findings" => BotState::Findings,
            "running" => BotState::Running,
            "requested" => BotState::Requested,
            "none" => BotState::None,
            "limit" => BotState::Limit,
            _ => return None,
        })
    }
}

/// One review kind in the bot's state record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRecord {
    pub kind: String,
    pub commit_sha: Option<String>,
    pub has_any_findings: Option<bool>,
    pub status: Option<String>,
}

/// The records of every `codex-review-state:v1 {...}` in a body.
pub fn state_records(body: &str) -> Vec<StateRecord> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find(STATE_MARKER) {
        rest = &rest[i + STATE_MARKER.len()..];
        let Some(Ok(v)) = serde_json::Deserializer::from_str(rest.trim_start())
            .into_iter::<Value>()
            .next()
        else {
            continue;
        };
        if let Some(obj) = v.as_object() {
            for (kind, r) in obj {
                out.push(StateRecord {
                    kind: kind.clone(),
                    commit_sha: r
                        .get("commit_sha")
                        .and_then(Value::as_str)
                        .map(String::from),
                    has_any_findings: r.get("has_any_findings").and_then(Value::as_bool),
                    status: r.get("status").and_then(Value::as_str).map(String::from),
                });
            }
        }
    }
    out
}

/// The bot's comments and reviews on one pull request.
#[derive(Debug, Clone, Default)]
pub struct BotView {
    /// The bot's comments, in any order.
    pub comments: Vec<Comment>,
    /// The bot's reviews.
    pub reviews: Vec<Review>,
}

impl BotView {
    /// Keep only what `bot` wrote.
    pub fn of(bot: &str, comments: &[Comment], reviews: &[Review]) -> BotView {
        BotView {
            comments: comments
                .iter()
                .filter(|c| is_bot(&c.author, bot))
                .cloned()
                .collect(),
            reviews: reviews
                .iter()
                .filter(|r| is_bot(&r.author, bot))
                .cloned()
                .collect(),
        }
    }

    fn records(&self) -> impl Iterator<Item = StateRecord> + '_ {
        self.comments.iter().flat_map(|c| state_records(&c.body))
    }

    /// Reviewed clean at `sha`: a state record with no findings, or a receipt saying so.
    pub fn clean_on(&self, sha: &str) -> bool {
        if sha.is_empty() {
            return false;
        }
        self.records()
            .any(|r| r.commit_sha.as_deref() == Some(sha) && r.has_any_findings == Some(false))
            || self.comments.iter().any(|c| {
                c.body.contains(CLEAN_PHRASE)
                    && REVIEWED
                        .captures_iter(&c.body)
                        .any(|m| sha.starts_with(&m[1]))
            })
    }

    /// Reviewed at `sha` with findings: a state record that says so, or a review on that commit.
    pub fn findings_on(&self, sha: &str) -> bool {
        self.records()
            .any(|r| r.commit_sha.as_deref() == Some(sha) && r.has_any_findings == Some(true))
            || self.reviewed_at(sha) > 0
    }

    /// How many reviews the bot left on `sha` (a review is how it posts findings).
    pub fn reviewed_at(&self, sha: &str) -> usize {
        self.reviews
            .iter()
            .filter(|r| r.commit.as_deref() == Some(sha))
            .count()
    }

    pub fn running_on(&self, sha: &str) -> bool {
        self.records()
            .any(|r| r.commit_sha.as_deref() == Some(sha) && r.status.as_deref() == Some("running"))
    }

    /// The bot's last comment (by creation) is its usage-limit message.
    pub fn limited(&self) -> bool {
        self.comments
            .iter()
            .max_by(|a, b| a.created_at.cmp(&b.created_at))
            .is_some_and(|c| c.body.contains(LIMIT_PHRASE))
    }

    /// `clean`, `findings`, `limit`, `running` or `none` at `sha`, in that order of precedence
    /// (as the shell gate: a clean review decides; the limit is the bot's last word otherwise).
    pub fn state_at(&self, sha: &str) -> BotState {
        if self.clean_on(sha) {
            BotState::Clean
        } else if self.findings_on(sha) {
            BotState::Findings
        } else if self.limited() {
            BotState::Limit
        } else if self.running_on(sha) {
            BotState::Running
        } else {
            BotState::None
        }
    }

    /// Link of the bot's latest review on `sha`, for alerts.
    pub fn review_url(&self, sha: &str) -> Option<&str> {
        self.reviews
            .iter()
            .rev()
            .find(|r| r.commit.as_deref() == Some(sha))
            .and_then(|r| r.url.as_deref())
    }
}

/// The state a pull request's latest note comment gives it (PROTO-1: `ready`, `blocked`,
/// `sendback`, `approved` and `landed` notes are mirrored as one comment each).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteState {
    Ready,
    Approved,
    Sendback,
    Blocked,
    Landed,
}

static NOTE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\[[a-z0-9_.-]+\](?:\s*\([^)]*\))?\s*(ready|approved|sent back|send-back|sendback|blocked|landed)\b")
        .unwrap()
});

/// The note state a comment's first line gives, if it is a note's first line.
fn note_line(first: &str) -> Option<NoteState> {
    let m = NOTE_LINE.captures(first)?;
    Some(match m[1].to_ascii_lowercase().as_str() {
        "ready" => NoteState::Ready,
        "approved" => NoteState::Approved,
        "blocked" => NoteState::Blocked,
        "landed" => NoteState::Landed,
        _ => NoteState::Sendback,
    })
}

/// The latest note state among comments whose first line is a note's first line
/// (`[codex] Ready: ...`, `[claude] (w3) Approved ...`).
pub fn note_state(comments: &[Comment]) -> Option<NoteState> {
    let mut found: Vec<(&str, NoteState)> = comments
        .iter()
        .filter_map(|c| {
            Some((
                c.created_at.as_str(),
                note_line(c.body.lines().next()?.trim())?,
            ))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(b.0));
    found.last().map(|f| f.1)
}

/// The head a note's first line declares: the first `at <hex>`, 7 to 40 hex characters
/// that make a whole word (`Ready: o/r#7 at 1f461fa7`, `Approved at 1f461fa7.`; not
/// `at 1f461fa7g` or `at 1f461fa7_old`). A `Ready` must give at least 8.
static DECLARED_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bat\s+([0-9a-f]{7,40})\b").unwrap());

/// The fewest characters of a declared head that mark Ready at it.
const READY_HEAD_MIN: usize = 8;

/// The comments by `authors` ([`is_note_author`]): the only ones read as note comments.
pub fn by_note_authors(comments: &[Comment], authors: &[String]) -> Vec<Comment> {
    comments
        .iter()
        .filter(|c| is_note_author(&c.author, authors))
        .cloned()
        .collect()
}

/// Whether `login` is one of `authors` (in any letter case, a `[bot]` suffix aside): only
/// their comments are read as note comments.
pub fn is_note_author(login: &str, authors: &[String]) -> bool {
    let bare = |l: &str| l.strip_suffix("[bot]").unwrap_or(l).to_string();
    let login = bare(login);
    !login.is_empty() && authors.iter().any(|a| bare(a).eq_ignore_ascii_case(&login))
}

fn declared_head(first: &str) -> Option<&str> {
    DECLARED_HEAD
        .captures(first)
        .and_then(|m| m.get(1))
        .map(|m| m.as_str())
}

/// Parse the first line of a note comment and its declared commit, when present.
pub fn note_header(first: &str) -> Option<(NoteState, Option<&str>)> {
    Some((note_line(first)?, declared_head(first)))
}

/// The stamped header `hgl-ai note send` prints for a Ready or Blocked comment
/// (`repo#issue head=<full head> main=<sha> family=<f> model=<m> runtime=<r>`): its head.
static STAMPED_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)(?:^|\s)head=([0-9a-f]{40})\s.*\bfamily=\S+\s+model=\S+").unwrap()
});

/// Why a comment with the stamped header for a pull request's head is not read as Ready
/// there (hgl-ai#1905).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// Its first line is not a note line (`[family] (seat) Ready ...`).
    NoNoteLine,
    /// Its first line is a Ready with no `at <head>` naming the head (8 or more characters).
    NoHead,
}

impl Unread {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoNoteLine => "its first line is not a note line",
            Self::NoHead => "its Ready line has no `at <head>` for this head",
        }
    }
}

/// The latest of `notes` (note authors' comments) that carries the stamped header for `head`
/// and is not read as Ready at it, when later than the Ready standing at `head` (`ready_at`).
/// A comment whose first line is another note (`Blocked`, `Approved`) is read as that note.
pub fn unread_stamped<'a>(
    notes: &'a [Comment],
    head: &str,
    ready_at: Option<&str>,
) -> Option<(&'a Comment, Unread)> {
    notes
        .iter()
        .filter(|c| ready_at.is_none_or(|at| c.created_at.as_str() > at))
        .filter(|c| {
            STAMPED_HEAD
                .captures_iter(&c.body)
                .any(|m| m[1].eq_ignore_ascii_case(head))
        })
        .filter_map(|c| {
            let first = c.body.lines().next().unwrap_or_default().trim();
            let why = match note_header(first) {
                None => Unread::NoNoteLine,
                Some((NoteState::Ready, Some(token)))
                    if token.len() >= READY_HEAD_MIN && names_head(token, head) =>
                {
                    return None;
                }
                Some((NoteState::Ready, _)) => Unread::NoHead,
                Some(_) => return None,
            };
            Some((c, why))
        })
        .max_by(|a, b| a.0.created_at.cmp(&b.0.created_at))
}

/// Whether `token` (a declared head) names `head`: its prefix in full, in any letter case.
fn names_head(token: &str, head: &str) -> bool {
    head.get(..token.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(token))
}

/// Where the note comments leave Ready at `head` (WORK-6 Ready order), walked in creation
/// order: a `Ready` comment declaring `head` (8 characters or more) marks it; `Sent back`,
/// `Blocked`, `Landed`, any other `Ready`, or an `Approved` naming another head (7
/// characters are enough) clears it; an `Approved` naming no head or `head` keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadyMark {
    /// The commit token of the standing Ready (possibly abbreviated).
    pub declared: Option<String>,
    /// `created_at` of the `Ready` comment at `head` that still stands.
    pub at: Option<String>,
    /// `created_at` of the latest comment that cleared Ready at `head`: a `ready` note on
    /// the hub at `head` counts only when later (its comment fell outside the comments read).
    pub cleared: Option<String>,
}

/// The [`ReadyMark`] the note comments leave at `head`.
pub fn ready_mark(comments: &[Comment], head: &str) -> ReadyMark {
    ready_mark_across(comments, head, None)
}

/// [`ready_mark`] over the comments after an unread run (a long pull request read from both
/// ends): `comments` are only those after it, and a note in the run may have cleared Ready,
/// so the mark starts cleared at `gap`. A `Ready` among `comments` marks it again.
pub fn ready_mark_across(comments: &[Comment], head: &str, gap: Option<&str>) -> ReadyMark {
    ready_mark_for_train(comments, head, None, gap)
}

/// A proven train merge allows the author's own head as another Ready source.
pub(crate) fn ready_mark_for_train(
    comments: &[Comment],
    head: &str,
    own: Option<&str>,
    gap: Option<&str>,
) -> ReadyMark {
    let mut notes: Vec<(&str, NoteState, Option<&str>)> = comments
        .iter()
        .filter_map(|c| {
            let first = c.body.lines().next()?.trim();
            Some((
                c.created_at.as_str(),
                note_line(first)?,
                declared_head(first),
            ))
        })
        .collect();
    notes.sort_by(|a, b| a.0.cmp(b.0));
    let mut mark = ReadyMark {
        declared: None,
        at: None,
        cleared: gap.map(String::from),
    };
    for (at, st, declared) in notes {
        let at_head = declared
            .is_some_and(|d| names_head(d, head) || own.is_some_and(|own| names_head(d, own)));
        let keeps = match st {
            NoteState::Ready if at_head && declared.is_some_and(|d| d.len() >= READY_HEAD_MIN) => {
                mark.at = Some(at.to_string());
                mark.declared = declared.map(str::to_owned);
                continue;
            }
            NoteState::Approved => declared.is_none() || at_head,
            _ => false,
        };
        if !keeps {
            mark.at = None;
            mark.declared = None;
            mark.cleared = Some(at.to_string());
        }
    }
    mark
}

/// The latest Ready that could carry across a train merge. Its timestamp must
/// still match the Ready saved at admission for the exact departed head.
pub(crate) fn carried_ready_at<'a>(comments: &'a [Comment], head: &str) -> Option<&'a str> {
    let mut notes: Vec<_> = comments
        .iter()
        .filter_map(|c| {
            let (state, token) = note_header(c.body.lines().next()?.trim())?;
            Some((c.created_at.as_str(), state, token))
        })
        .collect();
    notes.sort_by_key(|n| n.0);
    let mut ready = None;
    let mut last_time = None;
    for (at, state, token) in notes {
        match state {
            NoteState::Ready => {
                ready = token
                    .filter(|t| t.len() >= READY_HEAD_MIN && last_time != Some(at))
                    .map(|source| (at, source));
            }
            NoteState::Approved
                if token.is_none_or(|t| {
                    names_head(t, head)
                        || ready.is_some_and(|(_, source)| {
                            names_head(t, source) || names_head(source, t)
                        })
                }) => {}
            _ => ready = None,
        }
        last_time = Some(at);
    }
    ready.map(|(at, _)| at)
}

static SIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\[[a-z0-9_.-]+\]\s*\((?:worker\s+([0-9]+)|([a-z0-9][a-z0-9_-]{0,31}))\)")
        .unwrap()
});

/// The standing `Ready` comment record at `head`, walked in creation order (tie-breaking
/// by monotonic forge comment id) with the same clearing rules as [`ready_mark`]
/// (hgl-ai#1945).
pub fn standing_ready_record<'a>(
    records: &'a [crate::forge::CommentRecord],
    head: &str,
) -> Option<&'a crate::forge::CommentRecord> {
    let mut notes: Vec<(&'a crate::forge::CommentRecord, NoteState, Option<&str>)> = records
        .iter()
        .filter_map(|r| {
            let first = r.comment.body.lines().next()?.trim();
            Some((r, note_line(first)?, declared_head(first)))
        })
        .collect();
    notes.sort_by(|a, b| {
        let ta = chrono::DateTime::parse_from_rfc3339(&a.0.comment.created_at)
            .ok()
            .map(|t| t.with_timezone(&chrono::Utc));
        let tb = chrono::DateTime::parse_from_rfc3339(&b.0.comment.created_at)
            .ok()
            .map(|t| t.with_timezone(&chrono::Utc));
        let time_ord = match (ta, tb) {
            (Some(ta), Some(tb)) => ta.cmp(&tb),
            _ => a.0.comment.created_at.cmp(&b.0.comment.created_at),
        };
        time_ord.then_with(|| a.0.id.cmp(&b.0.id))
    });
    let mut standing = None;
    for (record, st, declared) in notes {
        let at_head = declared.is_some_and(|d| names_head(d, head));
        let keeps = match st {
            NoteState::Ready if at_head && declared.is_some_and(|d| d.len() >= READY_HEAD_MIN) => {
                standing = Some(record);
                continue;
            }
            NoteState::Approved => declared.is_none() || at_head,
            _ => false,
        };
        if !keeps {
            standing = None;
        }
    }
    standing
}

/// The pull request number a `Ready` comment's first line explicitly names for
/// `expected_owner`/`expected_repo` (`Ready: repo#N ...`, `Ready: owner/repo#N ...`,
/// or `Ready: #N ...`). Returns `None` when no PR is named or a different owner or
/// repository is named (hgl-ai#1945).
pub fn ready_pr_ref(first: &str, expected_owner: &str, expected_repo: &str) -> Option<u64> {
    let m = NOTE_LINE.captures(first)?;
    if !m[1].eq_ignore_ascii_case("ready") {
        return None;
    }
    let rest = first[m.get(0)?.end()..].trim_start_matches(|c: char| c == ':' || c.is_whitespace());
    let token = rest
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '.' | ':'));
    let (repo_part, num_part) = token.split_once('#')?;
    let pr = num_part.parse::<u64>().ok().filter(|n| *n > 0)?;
    if !repo_part.is_empty() {
        let bare = match repo_part.split_once('/') {
            Some((owner_part, repo_only)) => {
                if owner_part.is_empty()
                    || repo_only.contains('/')
                    || !owner_part.eq_ignore_ascii_case(expected_owner)
                {
                    return None;
                }
                repo_only
            }
            None => repo_part,
        };
        if hgl_ai_proto::repo_key(bare) != hgl_ai_proto::repo_key(expected_repo) {
            return None;
        }
    }
    Some(pr)
}

/// The seat that signed a `Ready` comment as `[runtime] (seat)` or `[runtime] (worker N)`.
pub fn ready_signer(comment: &Comment) -> Option<String> {
    let first = comment.body.lines().next().unwrap_or("").trim();
    if !NOTE_LINE
        .captures(first)
        .is_some_and(|m| m[1].eq_ignore_ascii_case("ready"))
    {
        return None;
    }
    let m = SIGNED.captures(first)?;
    match (m.get(1), m.get(2)) {
        (Some(n), _) => Some(format!("w{}", n.as_str())),
        (None, Some(s)) => Some(s.as_str().to_ascii_lowercase()),
        _ => None,
    }
}

/// Seats that signed a `Ready` comment as `[runtime] (seat)` or `[runtime] (worker N)`.
pub fn ready_signers(comments: &[Comment]) -> Vec<String> {
    let mut out = Vec::new();
    for c in comments {
        if let Some(seat) = ready_signer(c)
            && !out.contains(&seat)
        {
            out.push(seat);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::json;

    const BOT: &str = "chatgpt-codex-connector";
    const H1: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

    fn rest_view(comments: &str, reviews: &str) -> BotView {
        let c: Vec<Comment> = json(comments)
            .as_array()
            .unwrap()
            .iter()
            .map(Comment::from_rest)
            .collect();
        let r: Vec<Review> = json(reviews)
            .as_array()
            .unwrap()
            .iter()
            .map(Review::from_rest)
            .collect();
        BotView::of(BOT, &c, &r)
    }

    #[test]
    fn records_parse() {
        let body = "<!-- codex-review-state:v1 {\"code_review\":{\"commit_sha\":\"abc\",\"has_any_findings\":false,\"has_unresolved_findings\":false,\"status\":\"completed\"},\"security_review\":{\"commit_sha\":null,\"has_any_findings\":null,\"status\":null}} -->";
        let r = state_records(body);
        assert_eq!(r.len(), 2);
        let code = r.iter().find(|x| x.kind == "code_review").unwrap();
        assert_eq!(
            (code.commit_sha.as_deref(), code.has_any_findings),
            (Some("abc"), Some(false))
        );
        assert!(state_records("codex-review-state:v1 {broken").is_empty());
    }

    #[test]
    fn clean_by_record_and_by_receipt() {
        let v = rest_view("comments-clean.json", "reviews-none.json");
        assert!(v.clean_on(H1));
        assert_eq!(v.state_at(H1), BotState::Clean);
        assert_eq!(
            v.state_at("0000000000000000000000000000000000000000"),
            BotState::None
        );
        // A receipt alone (the record names another commit) is clean too.
        let receipt_only: Vec<Comment> = v
            .comments
            .iter()
            .filter(|c| !c.body.contains(STATE_MARKER))
            .cloned()
            .collect();
        let w = BotView {
            comments: receipt_only,
            reviews: vec![],
        };
        assert!(w.clean_on(H1));
        assert!(
            !w.clean_on("1f461fa77c000000000000000000000000000000"),
            "the ten characters must match"
        );
    }

    #[test]
    fn findings_by_review() {
        let v = rest_view("comments-findings.json", "reviews-findings.json");
        let head = "c94f7b07c7aa000000000000000000000000beef";
        assert_eq!(v.state_at(head), BotState::Findings);
        assert_eq!(v.reviewed_at(head), 1);
        assert_eq!(
            v.review_url(head),
            Some("https://github.com/o/r/pull/7#pullrequestreview-2")
        );
    }

    #[test]
    fn limit_is_the_last_word() {
        let v = rest_view("comments-limit.json", "reviews-none.json");
        let head = "d5ebabf18f232219e1061d1ec8fb3aead4a03e15";
        assert!(v.limited());
        assert_eq!(v.state_at(head), BotState::Limit);
        // A later receipt clean at the head decides.
        let mut w = v.clone();
        w.comments.push(Comment {
            author: BOT.into(),
            body:
                "Codex Review: Didn't find any major issues.\n\n**Reviewed commit:** `d5ebabf18f`"
                    .into(),
            created_at: "2026-01-02T16:47:12Z".into(),
            updated_at: "2026-01-02T16:47:12Z".into(),
        });
        assert!(!w.limited());
        assert_eq!(w.state_at(head), BotState::Clean);
    }

    #[test]
    fn running() {
        let v = rest_view("comments-running.json", "reviews-none.json");
        assert_eq!(
            v.state_at("9a8b7c6d5e4f30211203f4e5d6c7b8a9a0b1c2d3"),
            BotState::Running
        );
    }

    #[test]
    fn bot_login_forms() {
        assert!(is_bot("chatgpt-codex-connector[bot]", BOT));
        assert!(is_bot("chatgpt-codex-connector", BOT));
        assert!(!is_bot("codex-fan", BOT));
        assert!(!is_bot("x", ""));
    }

    #[test]
    fn note_states_and_signers() {
        let c = |body: &str, at: &str| Comment {
            author: "u".into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        };
        let cs = vec![
            c(
                "[codex] (worker 5) Ready: o/r#7 at 1f461fa7\n\nchecks pass",
                "2026-01-01T01:00:00Z",
            ),
            c("[codex] (worker 5) @codex review", "2026-01-01T02:00:00Z"),
            c("[claude] Approved at 1f461fa7.", "2026-01-01T03:00:00Z"),
        ];
        assert_eq!(note_state(&cs), Some(NoteState::Approved));
        assert_eq!(note_state(&cs[..2]), Some(NoteState::Ready));
        assert_eq!(note_state(&cs[1..2]), None);
        assert_eq!(
            note_state(&[c("[claude] Sent back: two findings", "x")]),
            Some(NoteState::Sendback)
        );
        assert_eq!(ready_signers(&cs), ["w5"]);
        assert_eq!(ready_signers(&[c("[codex] (w7) Ready: x", "x")]), ["w7"]);
        assert!(ready_signers(&[c("[codex] Ready: x", "x")]).is_empty());
    }

    #[test]
    fn ready_time_at_the_head() {
        let c = |body: &str, at: &str| Comment {
            author: "u".into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        };
        let t = |h: u32| format!("2026-01-01T{h:02}:00:00Z");
        let at = |s: &str| Some(s.to_string());
        let mark = |cs: &[Comment]| ready_mark(cs, H1);
        let first = c("[codex] Ready: o/r#7 at 1f461fa7", &t(1));
        let back = c("[claude] Sent back: one finding", &t(2));
        let again = c(&format!("[codex] (w5) Ready: o/r#7 at {H1}"), &t(3));
        let approved = c("[claude] Approved at 1F461FA7.", &t(4));
        assert_eq!(mark(std::slice::from_ref(&first)).at, at(&t(1)));
        // The latest Ready counts, and an approval at the head keeps it.
        let all = [first.clone(), back.clone(), again.clone(), approved];
        assert_eq!(
            mark(&all),
            ReadyMark {
                declared: Some(H1.to_owned()),
                at: at(&t(3)),
                cleared: at(&t(2)),
            }
        );
        assert_eq!(mark(&all[..3]).at, at(&t(3)));
        // Walked in creation order, whatever order the comments came in.
        let mut shuffled = all.clone();
        shuffled.reverse();
        assert_eq!(mark(&shuffled), mark(&all));
        // Sent back, Blocked or Landed after the Ready clears it.
        for clear in [
            "[claude] Sent back: one finding",
            "[claude] Sendback at 1f461fa7",
            "[codex] Blocked: need a decision",
            "[claude] (controller) Landed at 1f461fa7 as abcdef12",
        ] {
            let cs = [first.clone(), c(clear, &t(5))];
            assert_eq!(
                mark(&cs),
                ReadyMark {
                    declared: None,
                    at: None,
                    cleared: at(&t(5)),
                },
                "{clear}"
            );
        }
        // An approval naming no head keeps it; one naming another head clears it.
        let keep = [first.clone(), c("[claude] Approved.", &t(5))];
        assert_eq!(mark(&keep).at, at(&t(1)));
        let other = [first.clone(), c("[claude] Approved at 2222222222", &t(5))];
        assert_eq!(mark(&other).at, None);
        // A 7-character sha is a head too: another one clears, this one keeps.
        let short = [first.clone(), c("[claude] Approved at 2222222.", &t(5))];
        assert_eq!(mark(&short).at, None);
        let short = [first.clone(), c("[claude] Approved at 1f461fa", &t(5))];
        assert_eq!(mark(&short).at, at(&t(1)));
        // A later Ready at another head clears it.
        let moved = [first.clone(), c("[codex] Ready: o/r#7 at 22222222", &t(5))];
        assert_eq!(mark(&moved).at, None);
        assert_eq!(mark(&moved).cleared, at(&t(5)));
        // The declared head must match in full: no substring elsewhere in the comment, no
        // token longer than the head's prefix, no token under 8 characters.
        for body in [
            "[codex] Ready: o/r#7 (1f461fa7)",
            "[codex] Ready: o/r#7 at 01f461fa7",
            "[codex] Ready: o/r#7 at 1f461fa7f",
            "[codex] Ready: o/r#7 at 1f461fa",
            "[codex] Ready: o/r#7\nat 1f461fa7",
            "[codex] Ready: o/r#7 at 2222222222 after 1f461fa7",
            "[codex] Ready: o/r#7 at 1f461fa77bba922fe81383df4c475feb58b7c2330",
            // The token must end at a word boundary.
            "[codex] Ready: o/r#7 at 1f461fa7zz",
            "[codex] Ready: o/r#7 at 1f461fa7g",
            "[codex] Ready: o/r#7 at 1f461fa7_old",
        ] {
            let cs = [c(body, &t(1))];
            assert_eq!(mark(&cs).at, None, "{body}");
        }
        for body in [
            "[codex] Ready: o/r#7 AT 1F461FA77BBA",
            "[codex] Ready: o/r#7 at 1f461fa7: checks pass",
            "[codex] Ready: o/r#7 at 1f461fa7 (claude, claude-opus-5-5).",
            "[codex] Ready: o/r#7 at 1f461fa7-checks",
        ] {
            assert_eq!(mark(&[c(body, &t(1))]).at, at(&t(1)), "{body}");
        }
        assert_eq!(ready_mark(&[first], &"2".repeat(40)).at, None);
        assert_eq!(
            mark(&[c("checks pass at 1f461fa7", "x")]),
            ReadyMark::default()
        );
        assert_eq!(mark(&[]), ReadyMark::default());
    }

    #[test]
    fn an_unread_gap_clears_ready() {
        let c = |body: &str, at: &str| Comment {
            author: "u".into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        };
        let t = |h: u32| format!("2026-01-01T{h:02}:00:00Z");
        let at = |s: &str| Some(s.to_string());
        let gap = Some(t(4));
        let gap = gap.as_deref();
        // Only the comments after the gap are given; the mark starts cleared at it.
        let approved = c("[claude] Approved.", &t(5));
        let cleared = ReadyMark {
            declared: None,
            at: None,
            cleared: at(&t(4)),
        };
        assert_eq!(ready_mark_across(&[], H1, gap), cleared);
        assert_eq!(
            ready_mark_across(std::slice::from_ref(&approved), H1, gap),
            cleared
        );
        // A Ready after the gap, at its first comment's time too, stands.
        let again = c("[codex] Ready: o/r#7 at 1f461fa7", &t(6));
        let cs = [approved.clone(), again];
        assert_eq!(ready_mark_across(&cs, H1, gap).at, at(&t(6)));
        let first = c("[codex] Ready: o/r#7 at 1f461fa7", &t(4));
        assert_eq!(ready_mark_across(&[first], H1, gap).at, at(&t(4)));
        // A clear after the gap is the later one.
        let cs = [approved, c("[claude] Sent back", &t(7))];
        assert_eq!(ready_mark_across(&cs, H1, gap).cleared, at(&t(7)));
    }

    #[test]
    fn note_authors() {
        let fleet = ["fleet-bot".to_string(), "Owner".to_string()];
        assert!(is_note_author("fleet-bot", &fleet));
        assert!(is_note_author("FLEET-BOT", &fleet));
        assert!(is_note_author("fleet-bot[bot]", &fleet));
        assert!(is_note_author("owner", &fleet));
        assert!(!is_note_author("stranger", &fleet));
        assert!(!is_note_author("fleet-bot-2", &fleet));
        assert!(!is_note_author("", &fleet));
        assert!(!is_note_author("fleet-bot", &[]));
    }
}

#[cfg(test)]
mod unread_tests {
    use super::*;

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

    fn c(body: &str, at: &str) -> Comment {
        Comment {
            author: "hgl-bot".into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        }
    }

    fn stamped(head: &str) -> String {
        format!(
            "hgl-ai#9 head={head} main={} family=claude model=claude-opus-5-5 runtime=claude",
            "b".repeat(40)
        )
    }

    /// hgl-ai#1905: a stamped header for the head is reported when the comment is not read
    /// as Ready there, with the reason; a comment read as Ready or as another note is not.
    #[test]
    fn a_stamped_comment_not_read_as_ready_is_named_with_its_reason() {
        let t = "2026-12-12T10:00:00Z";
        let header_first = c(&format!("{}\n\nchecks pass", stamped(HEAD)), t);
        let (got, why) = unread_stamped(std::slice::from_ref(&header_first), HEAD, None).unwrap();
        assert_eq!((got, why), (&header_first, Unread::NoNoteLine));
        assert_eq!(ready_mark(&[header_first], HEAD).at, None);

        let no_head = c(&format!("[claude] (w3) Ready\n{}", stamped(HEAD)), t);
        assert_eq!(
            unread_stamped(std::slice::from_ref(&no_head), HEAD, None).map(|u| u.1),
            Some(Unread::NoHead)
        );
        let short = c(&format!("[claude] Ready at 1f461fa\n{}", stamped(HEAD)), t);
        assert_eq!(
            unread_stamped(std::slice::from_ref(&short), HEAD, None).map(|u| u.1),
            Some(Unread::NoHead)
        );

        for read in [
            format!(
                "[claude] (w3) Ready: hgl-ai#9 at {HEAD} (family claude, model m)\n{}",
                stamped(HEAD)
            ),
            format!(
                "[claude] (w3) Blocked: hgl-ai#9 at {HEAD}\n{}",
                stamped(HEAD)
            ),
            // A header for another head, or a body with no stamped header, is not this check's.
            format!("{}\n", stamped(&"2".repeat(40))),
            format!("head={HEAD} and nothing else"),
        ] {
            assert_eq!(unread_stamped(&[c(&read, t)], HEAD, None), None, "{read}");
        }
    }

    /// Only a comment later than the standing Ready counts, and the latest is named.
    #[test]
    fn only_a_stamped_comment_after_the_standing_ready_is_named() {
        let early = c(&stamped(HEAD), "2026-12-12T10:00:00Z");
        let late = c(&stamped(HEAD), "2026-12-12T12:00:00Z");
        let notes = [late.clone(), early.clone()];
        assert_eq!(unread_stamped(&notes, HEAD, None).unwrap().0, &late);
        assert_eq!(
            unread_stamped(&notes, HEAD, Some("2026-12-12T11:00:00Z"))
                .unwrap()
                .0,
            &late
        );
        assert_eq!(
            unread_stamped(&notes, HEAD, Some("2026-12-12T12:00:00Z")),
            None
        );
    }

    /// hgl-ai#1945: qualified Ready PR references validate owner and repository together.
    #[test]
    fn ready_pr_ref_validates_owner_and_repo_together() {
        assert_eq!(
            ready_pr_ref("[claude] (w35) Ready: o/r#1943 at abc", "o", "r"),
            Some(1943)
        );
        assert_eq!(
            ready_pr_ref("[claude] (w35) Ready: O/R#1943 at abc", "o", "r"),
            Some(1943)
        );
        assert_eq!(
            ready_pr_ref("[claude] (w35) Ready: r#1943 at abc", "o", "r"),
            Some(1943)
        );
        assert_eq!(
            ready_pr_ref("[claude] (w35) Ready: #1943 at abc", "o", "r"),
            Some(1943)
        );
        for bad in [
            "[claude] (w35) Ready: unrelated/r#1943 at abc",
            "[claude] (w35) Ready: /r#1943 at abc",
            "[claude] (w35) Ready: o/sub/r#1943 at abc",
            "[claude] (w35) Ready: o/other#1943 at abc",
            "[claude] (w35) Ready: other#1943 at abc",
            "[claude] (w35) Ready: o/r#0 at abc",
            "[claude] (w35) Ready: r#1#1943 at abc",
            "[claude] (w35) Ready at abc",
        ] {
            assert_eq!(ready_pr_ref(bad, "o", "r"), None, "{bad}");
        }
    }
}
