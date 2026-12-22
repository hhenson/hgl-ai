//! The task is the only issue that a landing may close. From v2's
//! `check_landing_closing_keywords` (crates/forge/src/forge/closing.rs,
//! hgl-ai#1380, hgl-ai#1787), for the commits that a landing brings to `main`.
//! What the title, the description and the comments close is in the risk
//! evidence: see [crate::risk::At].
//!
//! The forge acts on `#N` or `owner/repo#N` directly after a closing or a
//! reopen keyword: `Fixes #1, #2` acts on `#1` alone, and `repo#N` acts on
//! nothing. In a commit it also acts on the URL of one of its issues and on
//! leading zeros, which v2 did not know (seen on Forgejo 15.0.12).
use regex::Regex;
use std::sync::LazyLock;

use crate::standing::blocked;

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("closing pattern")
}

static CLOSING_KEYWORD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|reopen(?:s|ed)?)\b"));
static KEYWORD_SEP: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:[ \t]*:[ \t]*|[ \t]+)"));
/// The lander does not know the forge's public address, so a URL of any host
/// counts.
static REF_URL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^https?://[^\s/]+(?:/[^\s/]*)*?/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/(?:issues|pulls)/0*([1-9][0-9]*)\b",
    )
});
static REF: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)?[#!]0*([1-9][0-9]*)\b"));
static NEGATION_BEFORE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b(?:not|never|cannot|nor|neither|without|[a-z]+n't)\b"));

/// A keyword that the forge acts on.
#[derive(Debug, PartialEq, Eq)]
struct Match<'a> {
    reopens: bool,
    negated: bool,
    /// `None`: the repository of the pull request.
    repo: Option<&'a str>,
    number: u64,
    /// With the clause before it where that negates it.
    phrase: &'a str,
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

fn find_closing_matches(text: &str) -> Vec<Match<'_>> {
    let mut matches = Vec::new();
    for kw in CLOSING_KEYWORD.find_iter(text) {
        let sep = KEYWORD_SEP.find(&text[kw.end()..]);
        let at = kw.end() + sep.map_or(0, |sep| sep.end());
        let rest = &text[at..];
        let url = REF_URL.captures(rest).filter(|_| sep.is_some());
        let Some(c) = url.or_else(|| REF.captures(rest)) else {
            continue;
        };
        let repo = c.get(1).map(|m| m.as_str());
        // Without a separator only `#N` can follow a keyword.
        if sep.is_none() && repo.is_some() {
            continue;
        }
        let Ok(number) = c[2].parse() else { continue };
        let clause = clause_start(text, kw.start());
        let negated = NEGATION_BEFORE.is_match(&text[clause..kw.start()]);
        let from = if negated { clause } else { kw.start() };
        matches.push(Match {
            reopens: kw.as_str().to_ascii_lowercase().starts_with("reopen"),
            negated,
            repo,
            number,
            phrase: text[from..at + c[0].len()].trim(),
        });
    }
    matches
}

/// `#N` in this repository, `owner/repo#N` in another.
pub(crate) fn name(full_repo: &str, repo: &str, number: u64) -> String {
    match repo.eq_ignore_ascii_case(full_repo) {
        true => format!("#{number}"),
        false => format!("{repo}#{number}"),
    }
}

/// Refuse a keyword in a commit `(sha, message)` entering `main` that is
/// negated, reopens an issue or names another issue than the task. The
/// status line redacts and bounds what this quotes.
pub(crate) fn check(
    full_repo: &str,
    task: u64,
    commits: &[(String, String)],
) -> anyhow::Result<()> {
    let mut violations = Vec::new();
    for (sha, message) in commits {
        for m in find_closing_matches(message) {
            let issue = name(full_repo, m.repo.unwrap_or(full_repo), m.number);
            let act = if m.reopens { "reopen" } else { "close" };
            let why = if m.negated {
                " by a negated keyword"
            } else if m.reopens {
                ""
            } else if issue != format!("#{task}") {
                ", which is not the task"
            } else {
                continue;
            };
            let short = sha.get(..12).unwrap_or(sha);
            violations.push(format!(
                "commit {short} would {act} {issue}{why}: \"{}\"",
                m.phrase
            ));
        }
    }
    match violations.is_empty() {
        true => Ok(()),
        false => Err(blocked(violations.join("; "))),
    }
}

#[cfg(test)]
mod tests;
