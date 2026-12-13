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

/// Highest forge comment id on `repo#pr` (0 when empty), for pre-turn Ready attribution
/// without relying on wall clocks (hgl-ai#1945).
pub async fn pr_comment_watermark(
    forge: &impl Forge,
    repo: &str,
    pr: u64,
) -> std::result::Result<u64, String> {
    let records = forge
        .comment_records(repo, pr)
        .await
        .map_err(|_| "PR comment lookup failed".to_string())?;
    Ok(records.iter().map(|r| r.id).max().unwrap_or(0))
}

/// Verify that `repo#pr` is an open same-repository PR on `branch` at exact `head`.
async fn open_pr_matches(
    forge: &impl Forge,
    owner: &str,
    repo: &str,
    pr: u64,
    branch: &str,
    head: &str,
) -> std::result::Result<bool, String> {
    let pull = forge
        .pull_source(repo, pr)
        .await
        .map_err(|_| "PR lookup failed".to_string())?;
    if pull.state != "open" || pull.branch != branch || !pull.head.eq_ignore_ascii_case(head) {
        return Ok(false);
    }
    let Some(source) = pull.head_repo.as_deref() else {
        return Ok(false);
    };
    Ok(source.eq_ignore_ascii_case(&format!("{owner}/{repo}")))
}

/// Check the standing fleet `Ready` comment record on `owner/repo#pr` at `head`: must be
/// strictly after `after_comment_id`, signed by `seat`, and name that PR on its first line.
#[allow(clippy::too_many_arguments)]
fn matching_standing_ready<'a>(
    records: &'a [crate::forge::CommentRecord],
    note_authors: &[String],
    owner: &str,
    repo: &str,
    pr: u64,
    head: &str,
    seat: &str,
    after_comment_id: u64,
) -> Option<&'a crate::forge::CommentRecord> {
    let fleet: Vec<_> = records
        .iter()
        .filter(|r| crate::bot::is_note_author(&r.comment.author, note_authors))
        .cloned()
        .collect();
    let standing = crate::bot::standing_ready_record(&fleet, head)?;
    if standing.id <= after_comment_id {
        return None;
    }
    let signer = crate::bot::ready_signer(&standing.comment)?;
    if !signer.eq_ignore_ascii_case(seat) {
        return None;
    }
    let first = standing.comment.body.lines().next()?.trim();
    if crate::bot::ready_pr_ref(first, owner, repo) != Some(pr) {
        return None;
    }
    records.iter().find(|r| r.id == standing.id)
}

/// If an open same-repository pull request for `branch` stands at `head` with a
/// standing fleet `Ready` comment strictly after `after_comment_id`, signed by `seat`
/// and naming that PR on its first line, return `(pr, head, comment_id)` (hgl-ai#1945).
/// Uses `known_pr` directly when available; only scans open branch PRs when `known_pr`
/// is `None` and `allow_branch_scan` is `true`.
#[allow(clippy::too_many_arguments)]
pub async fn posted_ready(
    forge: &impl Forge,
    owner: &str,
    note_authors: &[String],
    repo: &str,
    branch: &str,
    head: &str,
    seat: &str,
    known_pr: Option<u64>,
    after_comment_id: u64,
    allow_branch_scan: bool,
) -> std::result::Result<Option<(u64, String, u64)>, String> {
    if hgl_ai_proto::check_head(head).is_err() {
        return Ok(None);
    }
    let pr = match known_pr {
        Some(pr) => {
            if !open_pr_matches(forge, owner, repo, pr, branch, head).await? {
                return Ok(None);
            }
            pr
        }
        None if allow_branch_scan => {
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
            pr.number
        }
        None => return Ok(None),
    };
    let records = forge
        .comment_records(repo, pr)
        .await
        .map_err(|_| "PR comment lookup failed".to_string())?;
    let Some(standing) = matching_standing_ready(
        &records,
        note_authors,
        owner,
        repo,
        pr,
        head,
        seat,
        after_comment_id,
    ) else {
        return Ok(None);
    };
    Ok(Some((pr, head.to_ascii_lowercase(), standing.id)))
}

/// Fence immediately before Ready recovery publication: confirm `repo#pr` is still open
/// on `branch` at exact `head` and that `comment_id` is still the standing fleet `Ready`
/// comment for `seat` naming `repo#pr` (hgl-ai#1945).
#[allow(clippy::too_many_arguments)]
pub async fn confirm_ready(
    forge: &impl Forge,
    owner: &str,
    note_authors: &[String],
    repo: &str,
    pr: u64,
    branch: &str,
    head: &str,
    seat: &str,
    comment_id: u64,
) -> std::result::Result<bool, String> {
    if hgl_ai_proto::check_head(head).is_err() {
        return Ok(false);
    }
    if !open_pr_matches(forge, owner, repo, pr, branch, head).await? {
        return Ok(false);
    }
    let records = forge
        .comment_records(repo, pr)
        .await
        .map_err(|_| "PR comment lookup failed".to_string())?;
    Ok(
        matching_standing_ready(&records, note_authors, owner, repo, pr, head, seat, 0)
            .is_some_and(|standing| standing.id == comment_id),
    )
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

    fn forgejo(dir: &std::path::Path, transport: Arc<Scripted>) -> ForgejoForge<'static> {
        const WEB: &str = "https://forge.example.test/forge";
        const API: &str = "https://forge.example.test/forge/api/v1";
        let tok = dir.join("forgejo.tok");
        if !tok.exists() {
            std::fs::write(&tok, "tok-test\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        ForgejoForge::with_transport(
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
                token_file: Some(tok),
                landing_token_file: None,
            },
        )
        .unwrap()
    }

    /// hgl-ai#1945: a standing fleet Ready comment at the pushed head attributed by forge
    /// comment id, current seat, and selected PR is detected; known-PR lookups avoid
    /// repo-wide PR scans, and unsigned, wrong-PR, wrong-seat, foreign, stale, cleared,
    /// closed, and moved-head cases are rejected.
    #[tokio::test]
    async fn posted_ready_requires_comment_id_seat_and_selected_pr_and_fences_withdrawal() {
        const API: &str = "https://forge.example.test/forge/api/v1";
        let head = "2feb0ba7".repeat(5);
        let other = "f2990857".repeat(5);
        let branch = "codex/q1941-test";
        let authors = vec!["hgl-bot".to_string()];
        let dir = tempfile::tempdir().unwrap();

        let single_pr = |state: &str, sha: &str| {
            let main = "a".repeat(40);
            format!(
                r#"{{"id":1,"number":1943,"state":"{state}","merged":false,"mergeable":true,"draft":false,"merge_commit_sha":null,"title":"Test PR","body":"Closes #1941","html_url":"https://forge.example.test/forge/o/r/pulls/1943","head":{{"ref":"{branch}","sha":"{sha}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","sha":"{main}","repo":{{"full_name":"o/r"}}}},"labels":[],"user":{{"login":"hgl-bot"}},"changed_files":1,"additions":1,"deletions":0,"merged_at":null,"merge_base":"{main}"}}"#
            )
        };
        let list_pr = |sha: &str| {
            format!(
                r#"[{{"id":1,"number":1943,"body":"Closes #1941","head":{{"ref":"{branch}","sha":"{sha}","repo":{{"full_name":"o/r"}}}}}}]"#
            )
        };

        // 1. Known PR uses single-PR pull_source + comment_records (no pulls?state=open route).
        let ok_comments = format!(
            r#"[{{"id":10,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:00:00Z","body":"[claude] (w35) Ready: r#1943 at {head}\nchecks pass"}}]"#
        );
        let f_known = forgejo(
            dir.path(),
            Arc::new(
                Scripted::new(API)
                    .reply(
                        "repos/o/r/pulls/1943",
                        200,
                        &single_pr("open", &head),
                        None,
                        None,
                    )
                    .reply(
                        "repos/o/r/issues/1943/comments?limit=50",
                        200,
                        &ok_comments,
                        Some(1),
                        None,
                    ),
            ),
        );
        assert_eq!(pr_comment_watermark(&f_known, "r", 1943).await.unwrap(), 10);
        // Strictly after watermark 9 passes (even with an older wall-clock timestamp).
        assert_eq!(
            posted_ready(
                &f_known,
                "o",
                &authors,
                "r",
                branch,
                &head,
                "w35",
                Some(1943),
                9,
                false,
            )
            .await
            .unwrap(),
            Some((1943, head.clone(), 10))
        );
        // At or before watermark 10 is rejected (no same-second/pre-turn attribution).
        assert_eq!(
            posted_ready(
                &f_known,
                "o",
                &authors,
                "r",
                branch,
                &head,
                "w35",
                Some(1943),
                10,
                false,
            )
            .await
            .unwrap(),
            None
        );
        // Unknown PR with allow_branch_scan=false does zero scans and returns None.
        assert_eq!(
            posted_ready(
                &f_known, "o", &authors, "r", branch, &head, "w35", None, 0, false,
            )
            .await
            .unwrap(),
            None
        );

        // 2. First-discovery branch scan when known_pr is None and allow_branch_scan is true.
        let f_scan = forgejo(
            dir.path(),
            Arc::new(
                Scripted::new(API)
                    .reply(
                        "repos/o/r/pulls?state=open&limit=50",
                        200,
                        &list_pr(&head),
                        Some(1),
                        None,
                    )
                    .reply(
                        "repos/o/r/issues/1943/comments?limit=50",
                        200,
                        &ok_comments,
                        Some(1),
                        None,
                    ),
            ),
        );
        assert_eq!(
            posted_ready(
                &f_scan, "o", &authors, "r", branch, &head, "w35", None, 0, true,
            )
            .await
            .unwrap(),
            Some((1943, head.clone(), 10))
        );

        // 3. Rejection cases: unsigned, other seat, other PR, other repo, no PR, foreign,
        //    cleared by Sent back, closed PR, and moved head.
        let check = |state: &str, sha: &str, comments: &str, count: usize, seat: &str| {
            let f = forgejo(
                dir.path(),
                Arc::new(
                    Scripted::new(API)
                        .reply(
                            "repos/o/r/pulls/1943",
                            200,
                            &single_pr(state, sha),
                            None,
                            None,
                        )
                        .reply(
                            "repos/o/r/issues/1943/comments?limit=50",
                            200,
                            comments,
                            Some(count),
                            None,
                        ),
                ),
            );
            let authors = authors.clone();
            let head = head.clone();
            let seat = seat.to_string();
            async move {
                posted_ready(
                    &f,
                    "o",
                    &authors,
                    "r",
                    branch,
                    &head,
                    &seat,
                    Some(1943),
                    0,
                    false,
                )
                .await
                .unwrap()
            }
        };

        let unsigned = format!(
            r#"[{{"id":11,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] Ready: r#1943 at {head}"}}]"#
        );
        assert_eq!(check("open", &head, &unsigned, 1, "w35").await, None);
        assert_eq!(check("open", &head, &ok_comments, 1, "w99").await, None);

        let wrong_pr = format!(
            r#"[{{"id":12,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#9999 at {head}"}}]"#
        );
        assert_eq!(check("open", &head, &wrong_pr, 1, "w35").await, None);

        let wrong_repo = format!(
            r#"[{{"id":13,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: other#1943 at {head}"}}]"#
        );
        assert_eq!(check("open", &head, &wrong_repo, 1, "w35").await, None);

        let wrong_owner = format!(
            r#"[{{"id":131,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: unrelated/r#1943 at {head}"}}]"#
        );
        assert_eq!(check("open", &head, &wrong_owner, 1, "w35").await, None);

        let qualified_owner = format!(
            r#"[{{"id":132,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: o/r#1943 at {head}"}}]"#
        );
        assert_eq!(
            check("open", &head, &qualified_owner, 1, "w35").await,
            Some((1943, head.clone(), 132))
        );

        let no_pr = format!(
            r#"[{{"id":14,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready at {head}"}}]"#
        );
        assert_eq!(check("open", &head, &no_pr, 1, "w35").await, None);

        let foreign = format!(
            r#"[{{"id":15,"user":{{"login":"stranger"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#1943 at {head}"}}]"#
        );
        assert_eq!(check("open", &head, &foreign, 1, "w35").await, None);

        let cleared = format!(
            r#"[{{"id":16,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#1943 at {head}"}},{{"id":17,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] Sent back: fix it"}}]"#
        );
        assert_eq!(check("open", &head, &cleared, 2, "w35").await, None);
        assert_eq!(check("closed", &head, &ok_comments, 1, "w35").await, None);
        assert_eq!(check("open", &other, &ok_comments, 1, "w35").await, None);

        // 4. confirm_ready fence accepts standing comment 10 and rejects same-head withdrawal
        //    or PR closure between lookup and send.
        assert!(
            confirm_ready(&f_known, "o", &authors, "r", 1943, branch, &head, "w35", 10)
                .await
                .unwrap()
        );
        let f_withdrawn = forgejo(
            dir.path(),
            Arc::new(
                Scripted::new(API)
                    .reply(
                        "repos/o/r/pulls/1943",
                        200,
                        &single_pr("open", &head),
                        None,
                        None,
                    )
                    .reply(
                        "repos/o/r/issues/1943/comments?limit=50",
                        200,
                        &cleared,
                        Some(2),
                        None,
                    ),
            ),
        );
        assert!(
            !confirm_ready(
                &f_withdrawn,
                "o",
                &authors,
                "r",
                1943,
                branch,
                &head,
                "w35",
                16
            )
            .await
            .unwrap()
        );
        let f_closed = forgejo(
            dir.path(),
            Arc::new(Scripted::new(API).reply(
                "repos/o/r/pulls/1943",
                200,
                &single_pr("closed", &head),
                None,
                None,
            )),
        );
        assert!(
            !confirm_ready(
                &f_closed, "o", &authors, "r", 1943, branch, &head, "w35", 10
            )
            .await
            .unwrap()
        );
    }
}
