//! The review bot's state at an exact head, read from its comments and reviews:
//! v2's `BotView` (`crates/gh/src/bot.rs`) with the owner's request of
//! `bot_request.rs`, as `pr_info` puts them together.
use crate::{Result, fact::Bot, fact::timestamp, resp};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const STATE_MARKER: &str = "codex-review-state:v1";
const CLEAN_PHRASE: &str = "find any major issues";
const LIMIT_PHRASE: &str = "reached your Codex usage limits";

static REVIEWED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Reviewed commit:\*\*\s*`([0-9a-f]{7,40})`").unwrap());

/// One review kind in the bot's state record.
struct StateRecord {
    commit: Option<String>,
    findings: Option<bool>,
    running: bool,
}

/// The records of every `codex-review-state:v1 {...}` in a body.
fn state_records(body: &str) -> Vec<StateRecord> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find(STATE_MARKER) {
        rest = &rest[i + STATE_MARKER.len()..];
        let Some(Ok(Value::Object(kinds))) = serde_json::Deserializer::from_str(rest.trim_start())
            .into_iter::<Value>()
            .next()
        else {
            continue;
        };
        out.extend(kinds.values().map(|r| StateRecord {
            commit: r["commit_sha"].as_str().map(str::to_owned),
            findings: r["has_any_findings"].as_bool(),
            running: r["status"] == "running",
        }));
    }
    out
}

struct Comment<'a> {
    author: &'a str,
    body: &'a str,
    created: String,
}

fn comment(row: &Value) -> Result<Comment<'_>> {
    let part = |value: &'_ Value| value.as_str().map(str::to_owned);
    let whole = || resp("issue comments", "incomplete comment");
    Ok(Comment {
        author: row["user"]["login"].as_str().ok_or_else(whole)?,
        body: row["body"].as_str().ok_or_else(whole)?,
        created: part(&row["created_at"])
            .and_then(|at| timestamp(&at))
            .ok_or_else(whole)?,
    })
}

/// With no bot configured nobody is it.
fn is_bot(login: &str, bot: &str) -> bool {
    !bot.is_empty() && login.strip_suffix("[bot]").unwrap_or(login) == bot
}

/// A clean review decides, then its findings. The limit is the bot's last word
/// otherwise.
pub(super) fn state(
    bot: &str,
    owner: &str,
    head: &str,
    comments: &[Value],
    reviews: &[Value],
) -> Result<Bot> {
    let comments = comments.iter().map(comment).collect::<Result<Vec<_>>>()?;
    let own = || comments.iter().filter(|c| is_bot(c.author, bot));
    let records = own()
        .flat_map(|c| state_records(c.body))
        .filter(|r| r.commit.as_deref() == Some(head))
        .collect::<Vec<_>>();
    let receipt = |c: &Comment<'_>| {
        c.body.contains(CLEAN_PHRASE)
            && REVIEWED
                .captures_iter(c.body)
                .any(|m| head.starts_with(&m[1]))
    };
    if records.iter().any(|r| r.findings == Some(false)) || own().any(receipt) {
        return Ok(Bot::Clean);
    }
    let reviewed = reviews.iter().any(|r| {
        r["commit_id"] == head && r["user"]["login"].as_str().is_some_and(|l| is_bot(l, bot))
    });
    if reviewed || records.iter().any(|r| r.findings == Some(true)) {
        return Ok(Bot::Findings);
    }
    let last = own().max_by(|a, b| a.created.cmp(&b.created));
    if last.is_some_and(|c| c.body.contains(LIMIT_PHRASE)) {
        return Ok(Bot::Limit);
    }
    if records.iter().any(|r| r.running) {
        return Ok(Bot::Running);
    }
    let marker = format!("<!-- hgl-ai-bot-request:v1 {head} -->");
    let requested = !bot.is_empty()
        && comments
            .iter()
            .any(|c| c.author.eq_ignore_ascii_case(owner) && c.body.contains(&marker));
    Ok(if requested { Bot::Requested } else { Bot::None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
    const OTHER: &str = "1f461fa77c000000000000000000000000000000";
    const LIMIT: &str = "You have reached your Codex usage limits.";

    fn said(author: &str, second: u32, body: &str) -> Value {
        json!({"id":second,"user":{"login":author},"body":body,
            "created_at":format!("2026-01-02T16:47:{second:02}Z")})
    }

    fn record(head: &str, findings: Value, status: &str) -> String {
        let kinds = json!({"code_review":{"commit_sha":head,"has_any_findings":findings,"status":status},
            "security_review":{"commit_sha":null,"has_any_findings":null,"status":null}});
        format!("<!-- {STATE_MARKER} {kinds} -->")
    }

    fn at(comments: &[Value], reviews: &[Value]) -> Bot {
        state("advisory", "Owner", HEAD, comments, reviews).unwrap()
    }

    #[test]
    fn the_state_is_the_bots_own_at_this_head() {
        let receipt = "Didn't find any major issues.\n\n**Reviewed commit:** `1f461fa77b`";
        let clean = record(HEAD, json!(false), "completed");
        let found = record(HEAD, json!(true), "completed");
        let runs = record(HEAD, json!(null), "running");
        for (body, state) in [
            (receipt, Bot::Clean),
            (&clean, Bot::Clean),
            (&found, Bot::Findings),
            (&runs, Bot::Running),
            (LIMIT, Bot::Limit),
            ("codex-review-state:v1 {broken", Bot::None),
            ("hello", Bot::None),
        ] {
            assert_eq!(at(&[said("advisory[bot]", 1, body)], &[]), state, "{body}");
            assert_eq!(at(&[said("advisory", 1, body)], &[]), state, "{body}");
            assert_eq!(at(&[said("another", 1, body)], &[]), Bot::None, "{body}");
            let none = super::state("", "Owner", HEAD, &[said("", 1, body)], &[]).unwrap();
            assert_eq!(none, Bot::None, "{body}");
        }
        for findings in [json!(false), json!(true), json!(null)] {
            let other = record(OTHER, findings, "running");
            assert_eq!(at(&[said("advisory", 1, &other)], &[]), Bot::None);
        }
        let other = receipt.replace("1f461fa77b", "1f461fa77c");
        assert_eq!(at(&[said("advisory", 1, &other)], &[]), Bot::None);
    }

    #[test]
    fn a_review_at_the_head_has_findings_and_a_clean_one_decides() {
        let review = |login: &str, head: &str| json!({"user":{"login":login},"commit_id":head});
        assert_eq!(at(&[], &[review("advisory", HEAD)]), Bot::Findings);
        assert_eq!(at(&[], &[review("advisory", OTHER)]), Bot::None);
        assert_eq!(at(&[], &[review("another", HEAD)]), Bot::None);
        let clean = said("advisory", 1, &record(HEAD, json!(false), "completed"));
        let limit = said("advisory", 2, LIMIT);
        assert_eq!(
            at(&[clean, limit.clone()], &[review("advisory", HEAD)]),
            Bot::Clean
        );
        assert_eq!(
            at(std::slice::from_ref(&limit), &[review("advisory", HEAD)]),
            Bot::Findings
        );
        // Only the last word of the bot, in whatever order the rows come.
        let runs = said("advisory", 3, &record(HEAD, json!(null), "running"));
        assert_eq!(at(&[runs, limit], &[]), Bot::Running);
    }

    #[test]
    fn only_the_owner_requests_and_a_partial_comment_is_no_answer() {
        let ask = format!("<!-- hgl-ai-bot-request:v1 {HEAD} -->");
        assert_eq!(at(&[said("owner", 1, &ask)], &[]), Bot::Requested);
        assert_eq!(at(&[said("another", 1, &ask)], &[]), Bot::None);
        let old = ask.replace(HEAD, OTHER);
        assert_eq!(at(&[said("owner", 1, &old)], &[]), Bot::None);
        for field in ["body", "user", "created_at"] {
            let mut row = said("person", 1, "text");
            row.as_object_mut().unwrap().remove(field);
            assert!(state("advisory", "Owner", HEAD, &[row], &[]).is_err());
        }
    }
}
