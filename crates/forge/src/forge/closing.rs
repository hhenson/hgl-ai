//! Guard against unintended Forgejo/GitHub issue closures from PR closing keywords
//! (hgl-ai#1380).
//!
//! Forgejo closes any issue named after a closing keyword (`close`, `closes`, `closed`,
//! `fix`, `fixes`, `fixed`, `resolve`, `resolves`, `resolved`) and reopens any issue named
//! after a reopen keyword (`reopen`, `reopens`, `reopened`), including inside negated prose
//! (`"does not close #N"`, `"does not reopen #N"`) and across repositories (`"Fixes owner/repo#N"`).
//!
//! A PR may only use non-negated closing keywords for issues it declares it closes: its
//! task issue(s) or explicit `Closes-task:` lines in the PR body. Reopen keywords are always refused.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use hgl_ai_proto::redact::{redact, single_line};
use regex::Regex;

use super::IssueRef;

static CLOSES_TASK_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^[ \t]*Closes-task:[ \t]*(.+)$").unwrap());
static CLOSES_TASK_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:https?://[^\s,;/]+(?:/[^\s,;/]*)*?)?/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/(?:issues|pulls)/([1-9][0-9]*)\b|([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)[#!]([1-9][0-9]*)\b|([A-Za-z0-9_.-]+)[#!]([1-9][0-9]*)\b|[#!]([1-9][0-9]*)\b|\b([1-9][0-9]*)\b",
    )
    .unwrap()
});

static ISSUE_IN_BRANCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^q?([1-9][0-9]*)(?:[-_/]|$)").unwrap());

static CLOSING_KEYWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|reopen(?:s|ed)?)\b").unwrap()
});
static KEYWORD_SEP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[ \t]*:[ \t]*|[ \t]+)").unwrap());
static LIST_SEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[ \t]*,[ \t]*(?:and[ \t]+)?|[ \t]+and[ \t]+|[ \t]*&[ \t]*)").unwrap()
});
static REF_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:https?://[^\s/]+(?:/[^\s/]*)*?)?/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/(?:issues|pulls)/([1-9][0-9]*)\b",
    )
    .unwrap()
});
static REF_OWNER_REPO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)[#!]([1-9][0-9]*)\b").unwrap()
});
static REF_REPO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z0-9_.-]+)[#!]([1-9][0-9]*)\b").unwrap());
static REF_BARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[#!]([1-9][0-9]*)\b").unwrap());

static NEGATION_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:not|never|cannot|nor|neither|without|[a-z]+n't)\b").unwrap()
});

const MAX_QUOTE_LEN: usize = 120;
const MAX_REPORTED: usize = 3;

fn clean_quote(text: &str) -> String {
    single_line(&redact(text.trim()), MAX_QUOTE_LEN)
}

fn default_owner(full_repo: &str) -> &str {
    full_repo.split('/').next().unwrap_or("")
}

fn valid_segment(s: &str) -> bool {
    hgl_ai_proto::build::check_repo(s).is_ok()
}

fn resolve_owner_repo(full_repo: &str, owner: &str, repo: &str, number: u64) -> IssueRef {
    if valid_segment(owner) && valid_segment(repo) {
        IssueRef::new(format!("{owner}/{repo}"), number)
    } else {
        IssueRef::new(full_repo, number)
    }
}

fn resolve_short_repo(full_repo: &str, repo: &str, number: u64) -> IssueRef {
    let owner = default_owner(full_repo);
    if !owner.is_empty() && valid_segment(repo) {
        IssueRef::new(format!("{owner}/{repo}"), number)
    } else {
        IssueRef::new(full_repo, number)
    }
}

/// Extract declared issue references from `Closes-task:` lines in a PR body.
pub fn parse_closes_task_fields(full_repo: &str, body: &str) -> Vec<IssueRef> {
    let mut out = BTreeSet::new();
    for line_cap in CLOSES_TASK_LINE.captures_iter(body) {
        let value = &line_cap[1];
        for cap in CLOSES_TASK_TOKEN.captures_iter(value) {
            if let (Some(o), Some(r), Some(n)) = (cap.get(1), cap.get(2), cap.get(3))
                && let Ok(num) = n.as_str().parse::<u64>()
            {
                out.insert(resolve_owner_repo(full_repo, o.as_str(), r.as_str(), num));
            } else if let (Some(o), Some(r), Some(n)) = (cap.get(4), cap.get(5), cap.get(6))
                && let Ok(num) = n.as_str().parse::<u64>()
            {
                out.insert(resolve_owner_repo(full_repo, o.as_str(), r.as_str(), num));
            } else if let (Some(r), Some(n)) = (cap.get(7), cap.get(8))
                && let Ok(num) = n.as_str().parse::<u64>()
            {
                out.insert(resolve_short_repo(full_repo, r.as_str(), num));
            } else if let Some(n) = cap.get(9).or_else(|| cap.get(10))
                && let Ok(num) = n.as_str().parse::<u64>()
            {
                out.insert(IssueRef::new(full_repo, num));
            }
        }
    }
    out.into_iter().collect()
}

/// Extract the task issue from a same-repository branch name (`<prefix>q?<issue>...`).
pub fn branch_task_issue(
    full_repo: &str,
    branch: &str,
    branch_prefix: &str,
    head_repo: Option<&str>,
) -> Option<IssueRef> {
    if branch_prefix.is_empty() || !head_repo.is_some_and(|r| r.eq_ignore_ascii_case(full_repo)) {
        return None;
    }
    let rest = branch.strip_prefix(branch_prefix)?;
    let num = ISSUE_IN_BRANCH.captures(rest)?[1].parse::<u64>().ok()?;
    Some(IssueRef::new(full_repo, num))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingKind {
    Close,
    Reopen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingMatch {
    pub kind: ClosingKind,
    pub issue: IssueRef,
    pub phrase: String,
    pub context: String,
    pub negated: bool,
}

fn parse_ref_at(full_repo: &str, slice: &str) -> Option<(IssueRef, usize)> {
    if let Some(c) = REF_URL.captures(slice) {
        let num = c[3].parse::<u64>().ok()?;
        let issue = resolve_owner_repo(full_repo, &c[1], &c[2], num);
        return Some((issue, c.get(0)?.end()));
    }
    if let Some(c) = REF_OWNER_REPO.captures(slice) {
        let num = c[3].parse::<u64>().ok()?;
        let issue = resolve_owner_repo(full_repo, &c[1], &c[2], num);
        return Some((issue, c.get(0)?.end()));
    }
    if let Some(c) = REF_REPO.captures(slice) {
        let num = c[2].parse::<u64>().ok()?;
        let issue = resolve_short_repo(full_repo, &c[1], num);
        return Some((issue, c.get(0)?.end()));
    }
    if let Some(c) = REF_BARE.captures(slice) {
        let num = c[1].parse::<u64>().ok()?;
        return Some((IssueRef::new(full_repo, num), c.get(0)?.end()));
    }
    None
}

fn classify_keyword(word: &str) -> ClosingKind {
    if word
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("reopen"))
    {
        ClosingKind::Reopen
    } else {
        ClosingKind::Close
    }
}

fn clause_start(text: &str, before: usize) -> usize {
    text[..before]
        .char_indices()
        .rfind(|&(_, ch)| {
            matches!(
                ch,
                '\n' | '\r' | '.' | ';' | ',' | '(' | '[' | ':' | '\u{2014}'
            )
        })
        .map_or(0, |(idx, ch)| idx + ch.len_utf8())
}

/// Find every closing-keyword-plus-issue match in `text`.
pub fn find_closing_matches(full_repo: &str, text: &str) -> Vec<ClosingMatch> {
    let mut matches = Vec::new();
    let mut scan_from = 0;
    while scan_from < text.len() {
        let Some(kw) = CLOSING_KEYWORD.find_at(text, scan_from) else {
            break;
        };
        let kw_start = kw.start();
        let rest = &text[kw.end()..];
        let mut cursor = if let Some(sep) = KEYWORD_SEP.find(rest) {
            kw.end() + sep.end()
        } else if rest.starts_with(['#', '!']) {
            kw.end()
        } else {
            scan_from = kw.end();
            continue;
        };
        let mut last_end = cursor;
        let start_clause = clause_start(text, kw_start);
        let negated = NEGATION_BEFORE.is_match(&text[start_clause..kw_start]);

        let mut first = true;
        loop {
            let ref_start = if first {
                cursor
            } else {
                let Some(sep) = LIST_SEP.find(&text[cursor..]) else {
                    break;
                };
                cursor + sep.end()
            };
            let Some((issue, ref_len)) = parse_ref_at(full_repo, &text[ref_start..]) else {
                break;
            };
            let abs_end = ref_start + ref_len;
            let raw_phrase = &text[kw_start..abs_end];
            let phrase = if raw_phrase.len() <= MAX_QUOTE_LEN && !raw_phrase.contains('\n') {
                clean_quote(raw_phrase)
            } else {
                let kw_word = kw.as_str().trim();
                let ref_str = &text[ref_start..abs_end];
                clean_quote(&format!("{kw_word} {ref_str}"))
            };
            let context = if negated {
                clean_quote(&text[start_clause..abs_end])
            } else {
                phrase.clone()
            };
            matches.push(ClosingMatch {
                kind: classify_keyword(kw.as_str()),
                issue,
                phrase,
                context,
                negated,
            });
            cursor = abs_end;
            last_end = abs_end;
            first = false;
        }
        scan_from = if last_end > kw.end() {
            last_end
        } else {
            kw.end()
        };
    }
    matches
}

fn format_violation(source: &str, m: &ClosingMatch) -> String {
    let (action, noun, outcome) = match m.kind {
        ClosingKind::Close => ("close", "closing keyword", "close"),
        ClosingKind::Reopen => ("reopen", "reopen keyword", "reopen"),
    };
    if m.negated {
        if m.context != m.phrase && m.context.contains(&m.phrase) {
            format!(
                "{source} has negated {noun} \"{}\" (matches \"{}\" for {}#{}); Forgejo would {outcome} it on merge — reword (\"for\", \"see\", \"part of\")",
                m.context, m.phrase, m.issue.full_repo, m.issue.number
            )
        } else {
            format!(
                "{source} has negated {noun} \"{}\" for {}#{}; Forgejo would {outcome} it on merge — reword (\"for\", \"see\", \"part of\")",
                m.phrase, m.issue.full_repo, m.issue.number
            )
        }
    } else if m.kind == ClosingKind::Reopen {
        format!(
            "{source} would {action} issue {}#{} via \"{}\"; Forgejo would {outcome} it on merge — reword (\"for\", \"see\", \"part of\")",
            m.issue.full_repo, m.issue.number, m.phrase
        )
    } else {
        format!(
            "{source} would close undeclared issue {}#{} via \"{}\"; declare it with `Closes-task:` or reword (\"for\", \"see\", \"part of\")",
            m.issue.full_repo, m.issue.number, m.phrase
        )
    }
}

fn short_sha(sha: &str) -> &str {
    let end = sha.char_indices().nth(12).map_or(sha.len(), |(idx, _)| idx);
    &sha[..end]
}

/// Check PR body, optional title, and commit `(sha, message)` pairs entering `main` for
/// closing/reopen keywords that are negated, reopen an issue, or target issues outside `declared`.
pub fn check_landing_closing_keywords(
    full_repo: &str,
    body: &str,
    title: Option<&str>,
    commits: &[(String, String)],
    declared: &[IssueRef],
) -> Option<String> {
    let declared_set: BTreeSet<&IssueRef> = declared.iter().collect();
    let mut violations = Vec::new();
    let pr_sources = [
        ("PR body".to_owned(), body),
        (
            "PR title".to_owned(),
            title.filter(|t| !t.is_empty()).unwrap_or(""),
        ),
    ];
    for (source, text) in pr_sources
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .chain(
            commits
                .iter()
                .filter(|(_, msg)| !msg.is_empty())
                .map(|(sha, msg)| (format!("commit {}", short_sha(sha)), msg.as_str())),
        )
    {
        for m in find_closing_matches(full_repo, text) {
            if m.negated || m.kind == ClosingKind::Reopen || !declared_set.contains(&m.issue) {
                violations.push(format_violation(&source, &m));
            }
        }
    }
    if violations.is_empty() {
        return None;
    }
    let total = violations.len();
    let shown: Vec<String> = violations.into_iter().take(MAX_REPORTED).collect();
    if total > MAX_REPORTED {
        Some(format!(
            "{}; (+{} more)",
            shown.join("; "),
            total - MAX_REPORTED
        ))
    } else {
        Some(shown.join("; "))
    }
}

/// Check PR body (and optional title) for closing/reopen keywords that are negated, reopen an
/// issue, or target issues outside `declared`. Returns `Some(reason)` when the merge must be refused.
pub fn check_pr_closing_keywords(
    full_repo: &str,
    body: &str,
    title: Option<&str>,
    declared: &[IssueRef],
) -> Option<String> {
    check_landing_closing_keywords(full_repo, body, title, &[], declared)
}

/// Write-time warning when creating or updating a PR whose body or title contains a
/// closing keyword that is negated or targets an undeclared issue.
pub fn pr_write_warning(
    full_repo: &str,
    branch: &str,
    branch_prefix: &str,
    body: &str,
    title: &str,
) -> Option<String> {
    let mut declared = parse_closes_task_fields(full_repo, body);
    if let Some(task) = branch_task_issue(full_repo, branch, branch_prefix, Some(full_repo)) {
        declared.push(task);
    }
    check_pr_closing_keywords(full_repo, body, Some(title), &declared)
}

/// Emit a write-time warning when opening a PR with a negated, reopen, or undeclared closing keyword.
pub fn warn_pr_open(full_repo: &str, branch_prefix: &str, request: &super::NewPullRequest) {
    if let Some(warning) = pr_write_warning(
        full_repo,
        &request.branch,
        branch_prefix,
        &request.body,
        &request.title,
    ) {
        tracing::warn!("{full_repo}: {warning}");
    }
}

/// Emit a write-time warning when retitling a PR to a title with a closing keyword.
pub fn warn_pr_retitle(full_repo: &str, number: u64, title: &str) {
    if let Some(warning) = check_pr_closing_keywords(full_repo, "", Some(title), &[]) {
        tracing::warn!("{full_repo}#{number}: {warning}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "hhenson/hgl-compiler";

    #[test]
    fn negated_closing_keyword_in_body_is_refused_with_phrase_quoted() {
        let declared = [IssueRef::new(FULL, 1039)];
        let body = "Implements **#1039 F1 step 1 only**. This is the first Chain A change; it does not close #1039 and deliberately leaves callback memoization unchanged.";
        let err = check_pr_closing_keywords(FULL, body, None, &declared).unwrap();
        assert!(err.contains("\"it does not close #1039\""), "{err}");
        assert!(err.contains("\"close #1039\""), "{err}");
        assert!(err.contains("hhenson/hgl-compiler#1039"), "{err}");

        // Exact acceptance fixture: "does not close #N"
        let simple =
            check_pr_closing_keywords(FULL, "does not close #42", None, &declared).unwrap();
        assert!(simple.contains("\"does not close #42\""), "{simple}");
    }

    #[test]
    fn declared_task_and_closes_task_pass() {
        let declared = [IssueRef::new(FULL, 1380)];
        assert_eq!(
            check_pr_closing_keywords(FULL, "Closes #1380", None, &declared),
            None
        );
        assert_eq!(
            check_pr_closing_keywords(FULL, "Closes hhenson/hgl-compiler#1380", None, &declared),
            None
        );
        assert_eq!(
            check_pr_closing_keywords(FULL, "Closes hgl-compiler#1380", None, &declared),
            None
        );
        assert_eq!(
            check_pr_closing_keywords(FULL, "No functional change, closes #1380.", None, &declared),
            None
        );

        let extra_body =
            "Closes-task: #1039, hhenson/hgl-ai#55\nFixes #1039 and resolves hhenson/hgl-ai#55.";
        let mut all_declared = declared.to_vec();
        all_declared.extend(parse_closes_task_fields(FULL, extra_body));
        assert_eq!(
            check_pr_closing_keywords(FULL, extra_body, None, &all_declared),
            None
        );
    }

    #[test]
    fn cross_repo_and_undeclared_closing_keywords_are_refused() {
        let declared = [IssueRef::new(FULL, 1380)];
        for body in [
            "Closes #1039",
            "Fixes hhenson/hgl-ai#1380",
            "Resolves hgl-ai#1380",
            "Fixes other/repo!12",
            "Closes https://hg-linux192.tail30a992.ts.net/forge/hhenson/hgl-ai/issues/993",
            "Closes #1380, #1039",
        ] {
            let err = check_pr_closing_keywords(FULL, body, None, &declared)
                .unwrap_or_else(|| panic!("expected refusal for {body:?}"));
            assert!(err.contains("undeclared issue"), "{body}: {err}");
        }
    }

    #[test]
    fn non_closing_prose_passes() {
        let declared = [IssueRef::new(FULL, 1380)];
        let body = "Part of #1039. See hhenson/hgl-ai#993. For #1040. Fixes a bug in the parser.";
        assert_eq!(check_pr_closing_keywords(FULL, body, None, &declared), None);
    }

    #[test]
    fn branch_task_requires_same_repo() {
        assert_eq!(
            branch_task_issue(FULL, "codex/q1380-guard", "codex/", Some(FULL)),
            Some(IssueRef::new(FULL, 1380))
        );
        assert_eq!(
            branch_task_issue(
                FULL,
                "codex/q1380-guard",
                "codex/",
                Some("fork/hgl-compiler")
            ),
            None
        );
        assert_eq!(
            branch_task_issue(FULL, "codex/q1380-guard", "codex/", None),
            None
        );
        // Empty configured branch prefix disables branch-derived task declarations.
        assert_eq!(branch_task_issue(FULL, "q42-docs", "", Some(FULL)), None);
        let warn = pr_write_warning(FULL, "q42-docs", "", "Closes #42.", "Docs").unwrap();
        assert!(warn.contains("undeclared issue"), "{warn}");
    }

    #[test]
    fn untrusted_body_is_redacted_and_bounded() {
        let long_tail = "x".repeat(300);
        let body = format!(
            "does not close #99 with token=ghp_1234567890abcdef1234567890abcdef {long_tail}"
        );
        let err = check_pr_closing_keywords(FULL, &body, None, &[]).unwrap();
        assert!(!err.contains("ghp_1234567890"), "{err}");
        assert!(err.len() < 400, "{err}");
    }

    #[test]
    fn write_warning_checks_body_and_title_against_branch_and_closes_task() {
        assert_eq!(
            pr_write_warning(
                FULL,
                "codex/q1380-guard",
                "codex/",
                "Closes #1380.",
                "Guard forge-land (#1380)"
            ),
            None
        );
        let warn = pr_write_warning(
            FULL,
            "codex/q1039-step1",
            "codex/",
            "Does not close #1039.",
            "Step 1",
        )
        .unwrap();
        assert!(warn.contains("\"Does not close #1039\""), "{warn}");
        let title_warn = pr_write_warning(
            FULL,
            "codex/q1380-guard",
            "codex/",
            "Part of #1380.",
            "Fixes other/repo#9",
        )
        .unwrap();
        assert!(title_warn.contains("PR title"), "{title_warn}");
        assert!(
            title_warn.contains("\"Fixes other/repo#9\""),
            "{title_warn}"
        );
        // Configured non-default branch prefix recognizes declared task issue cleanly.
        assert_eq!(
            pr_write_warning(
                FULL,
                "agent/q1380-guard",
                "agent/",
                "Closes #1380.",
                "Guard (#1380)",
            ),
            None
        );
        let reopen_warn = pr_write_warning(
            FULL,
            "agent/q1380-guard",
            "agent/",
            "Reopens #1380.",
            "Guard",
        )
        .unwrap();
        assert!(reopen_warn.contains("would reopen issue"), "{reopen_warn}");
    }

    #[test]
    fn long_same_clause_negation_is_refused_and_cross_clause_legit_closure_passes() {
        let declared = [IssueRef::new(FULL, 1039), IssueRef::new(FULL, 1380)];
        let long_negation = "We are not planning right now to fix #1039 in this PR";
        let err = check_pr_closing_keywords(FULL, long_negation, None, &declared).unwrap();
        assert!(err.contains("has negated closing keyword"), "{err}");
        assert!(err.contains("\"fix #1039\""), "{err}");

        let legitimate =
            "Does not touch callback cache; closes #1380.\n\nNo functional change, closes #1380.";
        assert_eq!(
            check_pr_closing_keywords(FULL, legitimate, None, &declared),
            None
        );
    }

    #[test]
    fn reopen_keywords_are_always_refused_in_body_and_commits() {
        let declared = [IssueRef::new(FULL, 1380)];
        for body in [
            "Reopen #1380",
            "reopens #1380",
            "Reopened hhenson/hgl-ai#1039",
            "Does not reopen #1380",
        ] {
            let err = check_pr_closing_keywords(FULL, body, None, &declared)
                .unwrap_or_else(|| panic!("expected reopen refusal for {body:?}"));
            assert!(err.contains("reopen"), "{body}: {err}");
        }
    }

    #[test]
    fn commit_messages_are_checked_with_declared_and_negation_rules() {
        let declared = [IssueRef::new(FULL, 1380)];
        let sha = "abcdef1234567890abcdef1234567890abcdef12".to_owned();
        assert_eq!(
            check_landing_closing_keywords(
                FULL,
                "Summary",
                Some("Title"),
                &[(sha.clone(), "Fix bug\n\nCloses #1380.".into())],
                &declared,
            ),
            None
        );
        let undeclared = check_landing_closing_keywords(
            FULL,
            "Summary",
            None,
            &[(sha.clone(), "Part 1\n\nCloses #1039.".into())],
            &declared,
        )
        .unwrap();
        assert!(undeclared.contains("commit abcdef123456"), "{undeclared}");
        assert!(undeclared.contains("undeclared issue"), "{undeclared}");

        let negated = check_landing_closing_keywords(
            FULL,
            "Summary",
            None,
            &[(
                sha,
                "We are not planning right now to fix #1380 in this commit.".into(),
            )],
            &declared,
        )
        .unwrap();
        assert!(negated.contains("commit abcdef123456"), "{negated}");
        assert!(negated.contains("has negated closing keyword"), "{negated}");
    }
}
