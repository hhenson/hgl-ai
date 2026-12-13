//! Find a pull request for a task branch.

use crate::forge::{BranchPulls, Forge};

pub async fn task_branch_head(
    forge: &impl Forge,
    owner: &str,
    repo: &str,
    issue: u64,
    branch: &str,
) -> std::result::Result<Option<String>, String> {
    branch_pr_head(forge, owner, repo, branch, BranchPulls::Open, Some(issue)).await
}

fn body_names_task(body: &str, owner: &str, repo: &str, issue: u64) -> bool {
    let short = format!("#{issue}");
    let full = format!("{owner}/{repo}#{issue}");
    body.lines().any(|line| {
        let lower = line.trim().to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("part of ") else {
            return false;
        };
        let reference = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', ',', ';', ')']);
        reference == short || reference.eq_ignore_ascii_case(&full)
    })
}

pub async fn pr_closes_issue(
    forge: &impl Forge,
    owner: &str,
    repo: &str,
    number: u64,
    issue: u64,
) -> std::result::Result<bool, String> {
    let closes = forge
        .verified_closing_issues(repo, number)
        .await
        .map_err(|_| "PR issue lookup failed".to_string())?;
    let full = format!("{owner}/{repo}");
    Ok(closes
        .iter()
        .any(|closed| closed.number == issue && closed.full_repo.eq_ignore_ascii_case(&full)))
}

/// Check the exact head branch against merged PRs, failing closed on malformed output.
pub async fn merged_branch(
    forge: &impl Forge,
    owner: &str,
    repo: &str,
    branch: &str,
) -> std::result::Result<bool, String> {
    Ok(
        branch_pr_head(forge, owner, repo, branch, BranchPulls::Merged, None)
            .await?
            .is_some(),
    )
}

pub async fn branch_pr_head(
    forge: &impl Forge,
    owner: &str,
    repo: &str,
    branch: &str,
    which: BranchPulls,
    issue: Option<u64>,
) -> std::result::Result<Option<String>, String> {
    let pulls = forge
        .branch_pulls(repo, branch, which)
        .await
        .map_err(|e| match e {
            crate::Error::Invalid(why) => why,
            _ => "PR lookup failed".to_string(),
        })?;
    let mut found = None;
    for pull in pulls {
        if let Some(issue) = issue
            && pull.number != issue
            && !body_names_task(&pull.body, owner, repo, issue)
            && !pr_closes_issue(forge, owner, repo, pull.number, issue).await?
        {
            continue;
        }
        if found.is_some() && which == BranchPulls::Open {
            return Err("multiple matching PRs".into());
        }
        found = Some(pull.head);
    }
    Ok(found)
}

/// If an open same-repository pull request for `branch` stands at `head` with a
/// standing fleet `Ready` comment posted at or after `since` (RFC 3339) and not
/// signed by another seat, return `(pr, head)` (hgl-ai#1945).
pub async fn posted_ready(
    forge: &impl Forge,
    note_authors: &[String],
    repo: &str,
    branch: &str,
    head: &str,
    seat: &str,
    since: &str,
) -> std::result::Result<Option<(u64, String)>, String> {
    if hgl_ai_proto::check_head(head).is_err() {
        return Ok(None);
    }
    let since = chrono::DateTime::parse_from_rfc3339(since)
        .map_err(|_| "invalid turn start timestamp".to_string())?
        .with_timezone(&chrono::Utc);
    let pulls = forge
        .branch_pulls(repo, branch, BranchPulls::Open)
        .await
        .map_err(|e| match e {
            crate::Error::Invalid(why) => why,
            _ => "PR lookup failed".to_string(),
        })?;
    let mut matching = pulls
        .into_iter()
        .filter(|p| p.head.eq_ignore_ascii_case(head));
    let Some(pr) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err("multiple open PRs on this branch at this head".into());
    }
    let comments = forge
        .issue_comments(repo, pr.number)
        .await
        .map_err(|_| "PR comment lookup failed".to_string())?;
    let notes = crate::bot::by_note_authors(&comments, note_authors);
    let Some(standing) = crate::bot::standing_ready(&notes, head) else {
        return Ok(None);
    };
    let ready_ts = chrono::DateTime::parse_from_rfc3339(&standing.created_at)
        .map_err(|_| "invalid PR comment timestamp".to_string())?
        .with_timezone(&chrono::Utc);
    if ready_ts < since {
        return Ok(None);
    }
    if let Some(signer) = crate::bot::ready_signer(standing)
        && !signer.eq_ignore_ascii_case(seat)
    {
        return Ok(None);
    }
    Ok(Some((pr.number, pr.head.to_ascii_lowercase())))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::forge::forgejo::ForgejoForge;
    use crate::forge::http::scripted::Scripted;
    use crate::forge::{ResolvedRepo, RoleCredential};
    use hgl_ai_config::ForgeProvider;

    #[test]
    fn part_of_requires_the_exact_issue_and_repository() {
        assert!(body_names_task("Part of #283.", "o", "r", 283));
        assert!(body_names_task("Part of o/r#283", "o", "r", 283));
        assert!(!body_names_task("Part of other/r#283", "o", "r", 283));
        assert!(!body_names_task("Part of #2831", "o", "r", 283));
        assert!(!body_names_task("not part of #283", "o", "r", 283));
    }

    /// hgl-ai#1945: a standing fleet Ready comment at the pushed head posted during the
    /// turn is detected through Forgejo; stale, foreign, other-seat, cleared, and moved-head
    /// comments are not.
    #[tokio::test]
    async fn posted_ready_requires_standing_fleet_comment_at_exact_head_since_turn_start() {
        const WEB: &str = "https://forge.example.test/forge";
        const API: &str = "https://forge.example.test/forge/api/v1";
        let head = "2feb0ba7".repeat(5);
        let other = "f2990857".repeat(5);
        let branch = "codex/q1941-test";
        let since = "2026-12-13T01:50:00Z";
        let authors = vec!["hgl-bot".to_string()];
        let dir = tempfile::tempdir().unwrap();
        let tok = dir.path().join("forgejo.tok");
        std::fs::write(&tok, "tok-test\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let pr_json = |sha: &str| {
            format!(
                r#"[{{"id":1,"number":1943,"body":"Closes #1941","head":{{"ref":"{branch}","sha":"{sha}","repo":{{"full_name":"o/r"}}}}}}]"#
            )
        };
        let run = |pulls: &str, comments: &str, comment_count: usize, seat: &str| {
            let transport = Arc::new(
                Scripted::new(API)
                    .reply(
                        "repos/o/r/pulls?state=open&limit=50",
                        200,
                        pulls,
                        Some(1),
                        None,
                    )
                    .reply(
                        "repos/o/r/issues/1943/comments?limit=50",
                        200,
                        comments,
                        Some(comment_count),
                        None,
                    ),
            );
            let forge = ForgejoForge::with_transport(
                transport,
                ResolvedRepo::new(
                    "r",
                    ForgeProvider::Forgejo,
                    "o",
                    WEB,
                    API,
                    format!("{WEB}/o/r.git"),
                ),
                RoleCredential {
                    role: Some("bridge".into()),
                    token_file: Some(tok.clone()),
                    landing_token_file: None,
                },
            )
            .unwrap();
            let authors = authors.clone();
            let head = head.clone();
            let seat = seat.to_string();
            async move { posted_ready(&forge, &authors, "r", branch, &head, &seat, since).await }
        };

        // Standing fleet Ready posted after turn start (including non-Z RFC 3339 offset).
        let ok_comments = format!(
            r#"[{{"id":10,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T05:52:00+04:00","body":"[claude] (w35) Ready: r#1943 at {head}\nchecks pass"}}]"#
        );
        assert_eq!(
            run(&pr_json(&head), &ok_comments, 1, "w35").await.unwrap(),
            Some((1943, head.clone()))
        );

        // Stale Ready from before turn start is ignored.
        let stale = format!(
            r#"[{{"id":11,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:49:59Z","body":"[claude] (w35) Ready: r#1943 at {head}"}}]"#
        );
        assert_eq!(run(&pr_json(&head), &stale, 1, "w35").await.unwrap(), None);

        // Foreign (non-note-author) Ready is ignored (PC-12).
        let foreign = format!(
            r#"[{{"id":12,"user":{{"login":"stranger"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#1943 at {head}"}}]"#
        );
        assert_eq!(
            run(&pr_json(&head), &foreign, 1, "w35").await.unwrap(),
            None
        );

        // Ready signed by another seat is ignored.
        assert_eq!(
            run(&pr_json(&head), &ok_comments, 1, "w99").await.unwrap(),
            None
        );

        // Ready cleared by a subsequent Sent back comment is ignored.
        let cleared = format!(
            r#"[{{"id":13,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:51:00Z","body":"[claude] (w35) Ready: r#1943 at {head}"}},{{"id":14,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] Sent back: fix it"}}]"#
        );
        assert_eq!(
            run(&pr_json(&head), &cleared, 2, "w35").await.unwrap(),
            None
        );

        // PR whose head moved to another commit is ignored (PC-1).
        assert_eq!(
            run(&pr_json(&other), &ok_comments, 1, "w35").await.unwrap(),
            None
        );
    }
}
