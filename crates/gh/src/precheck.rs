//! Evidence checks for the mechanical pre-check.

use crate::bot::{self, Comment, NoteState};
use crate::exec::Gh;
use crate::{Result, Settings, exec, gate, invalid};
use hgl_ai_bus::Bus;
use hgl_ai_proto::precheck::{Kind, Rule, RuleList, Status, StoredRules};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Finding {
    pub rule: &'static str,
    pub file: &'static str,
    pub line: Option<u64>,
    pub quote: &'static str,
    pub why: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Assessment {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub rules_version: u64,
    pub model: &'static str,
    pub verdict: &'static str,
    pub findings: Vec<Finding>,
}

fn finding(rule: &'static str, why: &'static str) -> Finding {
    Finding {
        rule,
        file: "",
        line: None,
        quote: "",
        why,
    }
}

/// Read the rule snapshot and GitHub evidence without making any writes.
pub async fn evaluate<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Assessment> {
    if !s.repos.iter().any(|r| r == repo)
        || pr == 0
        || head.len() != 40
        || !head.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid(
            "invalid repository, pull request number or full head",
        ));
    }
    let rules = Rules::read(bus).await?;
    let full = s.full(repo);
    let enabled = |id| rules.enabled(id, repo, &full);
    let pull = gate::fetch_pr(gh, s, repo, pr)
        .await
        .map_err(|_| invalid("could not read pull request"))?;
    let main = gate::main_head(gh, s, repo)
        .await
        .map_err(|_| invalid("could not read main"))?;
    if !pull.head.eq_ignore_ascii_case(head) {
        return Err(invalid("pull request head changed"));
    }
    let mut findings = Vec::new();
    if enabled("PC-1") {
        let values = exec::get_list(
            gh,
            &format!("repos/{full}/issues/{pr}/comments?per_page=100"),
        )
        .await
        .map_err(|_| invalid("could not read pull request comments"))?;
        let comments: Vec<Comment> = values.iter().map(Comment::from_rest).collect();
        if exact_ready(&comments, &s.note_authors, &pull.head).is_none() {
            findings.push(finding(
                "PC-1",
                "No standing Ready from an allowed author names the full current head.",
            ));
        }
    }
    for id in ["PC-2", "PC-3", "PC-4", "PC-5", "PC-6", "PC-7", "PC-8"] {
        if enabled(id) {
            findings.push(finding(id, "This mechanical check is not implemented yet."));
        }
    }
    let latest = gate::fetch_pr(gh, s, repo, pr)
        .await
        .map_err(|_| invalid("could not recheck pull request"))?;
    let latest_main = gate::main_head(gh, s, repo)
        .await
        .map_err(|_| invalid("could not recheck main"))?;
    if !latest.head.eq_ignore_ascii_case(&pull.head) || !latest_main.eq_ignore_ascii_case(&main) {
        return Err(invalid("head or main changed during pre-check"));
    }
    Ok(Assessment {
        repo: repo.into(),
        pr,
        head: pull.head,
        rules_version: rules.revision,
        model: "",
        verdict: if findings.is_empty() {
            "pass"
        } else {
            "findings"
        },
        findings,
    })
}

/// A validated snapshot of the hub's rule list and its KV revision.
pub struct Rules {
    pub revision: u64,
    pub rules: Vec<Rule>,
}

impl Rules {
    /// Read one version of the rule list; absence is not an empty rule list.
    pub async fn read(bus: &Bus) -> Result<Self> {
        let (value, revision) = bus
            .precheck_rules_get()
            .await?
            .ok_or_else(|| invalid("pre-check rules are absent from the hub"))?;
        let stored: StoredRules =
            serde_json::from_str(&value).map_err(|_| invalid("invalid stored pre-check rules"))?;
        RuleList {
            rules: stored.rules.clone(),
        }
        .validate()
        .map_err(|_| invalid("invalid stored pre-check rules"))?;
        Ok(Self {
            revision,
            rules: stored.rules,
        })
    }

    /// Whether a code-backed rule is enabled for this repository.
    pub fn enabled(&self, id: &str, repo: &str, full_repo: &str) -> bool {
        self.rules.iter().any(|r| {
            r.id == id
                && matches!(r.kind, Kind::Mechanical)
                && !matches!(r.status, Status::Retired)
                && r.repos.as_ref().is_none_or(|repos| {
                    repos
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(repo) || r.eq_ignore_ascii_case(full_repo))
                })
        })
    }
}

/// Find the standing Ready from an allowed note author only when it names the exact full
/// head. A later clearing note invalidates the earlier Ready.
pub fn exact_ready<'a>(
    comments: &'a [Comment],
    authors: &[String],
    head: &str,
) -> Option<&'a Comment> {
    if head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let allowed = bot::by_note_authors(comments, authors);
    let at = bot::ready_mark(&allowed, head).at?;
    let ready = comments
        .iter()
        .filter(|c| {
            c.created_at == at
                && bot::is_note_author(&c.author, authors)
                && bot::note_state(std::slice::from_ref(*c)) == Some(NoteState::Ready)
        })
        .last()?;
    let first = ready.body.lines().next()?;
    let re = regex::Regex::new(r"(?i)\bat\s+([0-9a-f]{7,40})\b").unwrap();
    let captures = re.captures(first)?;
    let sha = captures.get(1)?;
    if first[sha.end()..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    sha.as_str().eq_ignore_ascii_case(head).then_some(ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(author: &str, body: &str, at: &str) -> Comment {
        Comment {
            author: author.into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        }
    }

    #[test]
    fn ready_requires_a_full_current_head_from_an_allowed_author() {
        let head = "1234567890abcdef1234567890abcdef12345678";
        let authors = vec!["fleet".into()];
        let full = format!("[codex] Ready: repo#1 at {head}");
        assert!(exact_ready(&[comment("fleet", &full, "1")], &authors, head).is_some());
        assert!(exact_ready(&[comment("stranger", &full, "1")], &authors, head).is_none());
        assert!(
            exact_ready(
                &[comment("fleet", &format!("{full}g"), "1")],
                &authors,
                head
            )
            .is_none()
        );
        assert!(
            exact_ready(
                &[comment("fleet", "[codex] Ready: repo#1 at 12345678", "1")],
                &authors,
                head
            )
            .is_none()
        );
        let moved = "2234567890abcdef1234567890abcdef12345678";
        assert!(exact_ready(&[comment("fleet", &full, "1")], &authors, moved).is_none());
        assert!(
            exact_ready(
                &[
                    comment("fleet", &full, "1"),
                    comment("fleet", "[codex] Sent back: findings", "2")
                ],
                &authors,
                head
            )
            .is_none()
        );
    }
}
