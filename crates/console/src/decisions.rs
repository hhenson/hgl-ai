//! `decisions.log` for the console's controller log (hgl-ai#728 phase 2): each line
//! parsed into its source, author, thread and issue, with the filters the page applies.
//!
//! The log's formats are the writers': an owner answer is
//! `<UTC> <thread-id> <issue> <handle> (<user>): <said>` (`crates/owner/src/event.rs`);
//! a judgement is `<UTC> <seat>: <text>` (`hgl-ai decision add`) and a GitHub action
//! record may stamp itself with an ISO instant. Everything else is Other, and a line
//! that does not parse keeps its text unchanged. No format changes here.

use chrono::NaiveDate;
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_proto::Seat;
use serde::Serialize;

use crate::{text::clean, threads::in_dates};

/// One decision line at most (crates/owner: `DECISION_LINE_MAX`).
pub const BODY_MAX: usize = 16 << 10;
const FIELD_MAX: usize = 256;

/// Where a line came from: the owner's ruling, the configured controller's judgement, or
/// another writer (a reviewer, the screen service, a legacy line).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Owner,
    Controller,
    Other,
}

impl Source {
    pub fn parse(s: &str) -> Option<Source> {
        match s {
            "owner" => Some(Source::Owner),
            "controller" => Some(Source::Controller),
            "other" => Some(Source::Other),
            _ => None,
        }
    }
}

/// One parsed line, as the API serializes it. `ordinal` is the line's index from the
/// oldest line kept, so a page can stay put while new lines append.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub ordinal: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    pub body: String,
}

/// The page's filters. Every field is empty or absent for "any".
#[derive(Debug, Default, Clone)]
pub struct Filter {
    pub source: Option<Source>,
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
    pub issue: String,
    pub q: String,
}

impl Filter {
    pub fn keep(&self, e: &Entry, timezone: OwnerTimeZone) -> bool {
        if self.source.is_some_and(|s| s != e.source) {
            return false;
        }
        if !self.issue.is_empty()
            && !e
                .issue
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains(&self.issue.to_lowercase())
        {
            return false;
        }
        if !self.q.is_empty() {
            let q = self.q.to_lowercase();
            let hit = std::iter::once(Some(e.body.as_str()))
                .chain([
                    e.author.as_deref(),
                    e.user.as_deref(),
                    e.issue.as_deref(),
                    e.thread.as_deref(),
                ])
                .flatten()
                .any(|s| s.to_lowercase().contains(&q));
            if !hit {
                return false;
            }
        }
        e.at.as_deref()
            .is_none_or(|at| in_dates(at, self.since, self.until, timezone))
    }
}

/// Parse one line of the log. `controller` is the configured controller seat: a
/// judgement from that seat is the controller's, another seat's is Other.
pub fn parse_line(line: &str, controller: &str) -> Entry {
    let line = line.trim();
    let mut entry = Entry {
        ordinal: 0,
        at: None,
        source: Source::Other,
        author: None,
        user: None,
        thread: None,
        issue: None,
        body: clean(line, BODY_MAX),
    };
    let Some((first, rest)) = word(line) else {
        return entry;
    };
    let Some(at) = stamp(first) else {
        return entry;
    };
    entry.at = Some(at);
    entry.body = clean(rest, BODY_MAX);
    let Some((second, after)) = word(rest) else {
        return entry;
    };

    // A judgement: `<seat>: <text>`. The writer's seat is validated, so a token that
    // looks like one is one.
    if let Some(seat) = second.strip_suffix(':')
        && Seat::new(seat).is_ok()
    {
        entry.author = Some(clean(seat, FIELD_MAX));
        if seat == controller {
            entry.source = Source::Controller;
        }
        entry.body = clean(after, BODY_MAX);
        entry.issue = issue_token(after);
        return entry;
    }

    // An owner answer: `<thread-id> <issue> <handle> (<user>): <said>`. The handle may
    // contain spaces, so the author and user are split around ` (` and `): `.
    if hgl_ai_owner::check_id(second).is_ok()
        && let Some((issue, after_issue)) = word(after)
    {
        if let Some((head, said)) = after_issue.split_once("): ")
            && let Some((author, user)) = head.rsplit_once(" (")
            && !author.trim().is_empty()
        {
            entry.thread = Some(second.to_string());
            entry.issue = (issue != "-").then(|| clean(issue, FIELD_MAX));
            entry.source = Source::Owner;
            entry.author = Some(clean(author, FIELD_MAX));
            entry.user = Some(clean(user, FIELD_MAX));
            entry.body = clean(said, BODY_MAX);
            return entry;
        }
        entry.issue = issue_token(after);
        return entry;
    }

    entry.issue = issue_token(after);
    entry
}

/// The first word of `s`, and the rest with its leading space removed.
fn word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(end) => Some((&s[..end], s[end..].trim_start())),
        None => Some((s, "")),
    }
}

/// A UTC stamp as the log writes it, or an ISO instant normalized to one.
fn stamp(token: &str) -> Option<String> {
    if hgl_ai_proto::parse_stamp(token).is_some() {
        return Some(token.to_string());
    }
    chrono::DateTime::parse_from_rfc3339(token)
        .ok()
        .map(|t| hgl_ai_proto::utc_stamp(t.with_timezone(&chrono::Utc)))
}

/// The first `repo#number` token in a text, with the punctuation a sentence puts around
/// it removed. The token is cleaned like every displayed field: a repository name can
/// look credential-shaped, so the raw bytes never reach the API or the page. Only for
/// linking and the issue filter; the text itself is untouched.
fn issue_token(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|raw| {
        let t = raw.trim_matches(|c: char| {
            matches!(
                c,
                '(' | '['
                    | '{'
                    | '<'
                    | '\''
                    | '"'
                    | '.'
                    | ','
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | ')'
                    | ']'
                    | '}'
                    | '>'
                    | '`'
            )
        });
        let (repo, number) = t.split_once('#')?;
        let repo_ok = !repo.is_empty()
            && repo.len() <= 100
            && !repo.starts_with('.')
            && repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        let number_ok = !number.is_empty()
            && number.len() <= 10
            && !number.starts_with('0')
            && number.bytes().all(|b| b.is_ascii_digit());
        (repo_ok && number_ok).then(|| clean(&format!("{repo}#{number}"), FIELD_MAX))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(line: &str) -> Entry {
        parse_line(line, "controller")
    }

    #[test]
    fn an_owner_answer_names_its_thread_issue_handle_and_words() {
        let e = entry(
            "20261201T030000Z q-00000001 hgl-ai#721 HPH (github:hhenson): accept a: The first",
        );
        assert_eq!(e.at.as_deref(), Some("20261201T030000Z"));
        assert_eq!(e.source, Source::Owner);
        assert_eq!(e.thread.as_deref(), Some("q-00000001"));
        assert_eq!(e.issue.as_deref(), Some("hgl-ai#721"));
        assert_eq!(e.author.as_deref(), Some("HPH"));
        assert_eq!(e.user.as_deref(), Some("github:hhenson"));
        assert_eq!(e.body, "accept a: The first");

        // A handle may contain spaces (OWN-10), and the issue may be absent.
        let e = entry("20261201T030000Z q-0123abcd - This Dude (owner@example.com): other: yes");
        assert_eq!(e.source, Source::Owner);
        assert_eq!(e.issue, None);
        assert_eq!(e.author.as_deref(), Some("This Dude"));
        assert_eq!(e.user.as_deref(), Some("owner@example.com"));
        assert_eq!(e.body, "other: yes");

        // The words may repeat the delimiters.
        let e = entry("20261201T030000Z c-0123abcd repo#7 HPH (owner): said (x): y");
        assert_eq!(e.body, "said (x): y");
    }

    #[test]
    fn judgements_belong_to_the_configured_controller() {
        let e = entry("20261202T143100Z controller: Keep turn records 14 days");
        assert_eq!(e.source, Source::Controller);
        assert_eq!(e.author.as_deref(), Some("controller"));
        assert_eq!(e.body, "Keep turn records 14 days");
        assert_eq!(e.issue, None);

        let other = entry("20261202T143100Z architect: Not the controller");
        assert_eq!(other.source, Source::Other);
        assert_eq!(other.author.as_deref(), Some("architect"));

        // The configured seat, not the name, decides.
        assert_eq!(
            parse_line("20261202T143100Z controller: x", "claude").source,
            Source::Other
        );
        assert_eq!(
            parse_line("20261202T143100Z claude: x", "claude").source,
            Source::Controller
        );
    }

    #[test]
    fn iso_actions_and_other_lines_keep_their_stamp_or_none() {
        let e = entry(
            "2026-12-02T20:16:51Z controller: bot review request for hgl-ai#728 at abc (owner action)",
        );
        assert_eq!(e.at.as_deref(), Some("20261202T201651Z"));
        assert_eq!(e.source, Source::Controller);
        assert_eq!(e.issue.as_deref(), Some("hgl-ai#728"));

        let e = entry("20261202T143100Z screen rule add r-0001 (revision 1)");
        assert_eq!(e.at.as_deref(), Some("20261202T143100Z"));
        assert_eq!(e.source, Source::Other);
        assert_eq!(e.author, None);
        assert_eq!(e.body, "screen rule add r-0001 (revision 1)");

        let e = entry("a legacy line without a stamp");
        assert_eq!(e.at, None);
        assert_eq!(e.body, "a legacy line without a stamp");
    }

    #[test]
    fn a_malformed_owner_line_keeps_its_text() {
        let e = entry("20261201T030000Z q-00000001 hgl-ai#721 HPH broken");
        assert_eq!(e.source, Source::Other);
        assert_eq!(e.thread, None);
        assert_eq!(e.body, "q-00000001 hgl-ai#721 HPH broken");
    }

    #[test]
    fn lines_are_redacted_bounded_and_ordinal_free_here() {
        let long = format!(
            "20261201T030000Z controller: token=synthetic-secret {}",
            "x".repeat(BODY_MAX + 100)
        );
        let e = entry(&long);
        assert!(!e.body.contains("synthetic-secret"), "{}", e.body);
        assert!(e.body.len() <= BODY_MAX, "{}", e.body.len());
        assert_eq!(e.ordinal, 0, "the caller sets it");
    }

    #[test]
    fn filters_match_source_issue_text_and_owner_dates() {
        let tz: OwnerTimeZone = serde_json::from_str("\"Asia/Dubai\"").unwrap();
        let owner = entry("20261201T030000Z q-00000001 hgl-ai#721 HPH (owner): accept a");
        let controller = entry("20261130T210000Z controller: landed hgl-ai#728");
        let entries = [&owner, &controller];

        let keep = |f: Filter| {
            entries
                .iter()
                .filter(|e| f.keep(e, tz))
                .map(|e| e.source)
                .collect::<Vec<_>>()
        };
        assert_eq!(keep(Filter::default()), [Source::Owner, Source::Controller]);
        assert_eq!(
            keep(Filter {
                source: Some(Source::Controller),
                ..Filter::default()
            }),
            [Source::Controller]
        );
        assert_eq!(
            keep(Filter {
                issue: "HGL-AI#728".into(),
                ..Filter::default()
            }),
            [Source::Controller]
        );
        assert_eq!(
            keep(Filter {
                q: "accept".into(),
                ..Filter::default()
            }),
            [Source::Owner]
        );
        // 20261130T210000Z is 1 Dec 01:00 in Dubai.
        let dec = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert_eq!(
            keep(Filter {
                since: Some(dec),
                until: Some(dec),
                ..Filter::default()
            }),
            [Source::Owner, Source::Controller]
        );
        let nov = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        assert_eq!(
            keep(Filter {
                until: Some(nov),
                ..Filter::default()
            }),
            Vec::<Source>::new()
        );
    }

    #[test]
    fn issue_tokens_need_a_safe_repository_and_number() {
        assert_eq!(issue_token("see (hgl-ai#728)."), Some("hgl-ai#728".into()));
        assert_eq!(issue_token("hgl-ai#0"), None);
        assert_eq!(issue_token("hgl-ai#01"), None);
        assert_eq!(issue_token("../x#1"), None);
        assert_eq!(issue_token("no issue"), None);
    }

    /// PC-4 (r14 receipt 15033): a credential-shaped repository name is extracted into
    /// `issue`, which is serialized and rendered. Every extraction path cleans it.
    #[test]
    fn a_credential_shaped_issue_token_is_redacted_in_the_serialized_entry() {
        let secret = "ghp_abcdefghijklmnopqrst";
        let lines = [
            // A judgement, a malformed owner line, and another writer's line.
            format!("20261130T210000Z controller: landed {secret}#728"),
            format!("20261130T210000Z q-0123abcd {secret}#7 broken"),
            format!("20261130T210000Z screen rule add {secret}#9"),
        ];
        for (i, line) in lines.iter().enumerate() {
            let e = entry(line);
            assert_eq!(
                e.issue.as_deref(),
                Some(["[redacted]#728", "[redacted]#7", "[redacted]#9"][i]),
                "{line}"
            );
            let json = serde_json::to_string(&e).unwrap();
            assert!(!json.contains(secret), "the secret reached the API: {json}");
            assert!(json.contains("[redacted]#"), "{json}");
        }
        // A real issue is unchanged, and the filter still matches the cleaned value.
        assert_eq!(
            entry("20261130T210000Z controller: see hgl-ai#728")
                .issue
                .as_deref(),
            Some("hgl-ai#728")
        );
    }
}
