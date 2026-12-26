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

/// Fallback when the current head is not an ancestor of the target.
pub async fn merged_branch(
    forge: &crate::forge::Adapter<'_>,
    owner: &str,
    repo: &str,
    base: &str,
    branch: &str,
) -> std::result::Result<bool, String> {
    if let crate::forge::Adapter::Forgejo(f) = forge {
        return f.merged_pr(repo, base, branch).await.map_err(|e| match e {
            crate::Error::Response { what, msg } if what == "forge request" => match msg.as_str() {
                "timed out" | "cannot connect" | "reading the reply failed" => msg,
                _ => "forge request failed".into(),
            },
            crate::Error::Response { msg, .. } => msg,
            crate::Error::RateLimited(_) => "HTTP 429 rate limit".into(),
            crate::Error::ResponseTooLarge => "forge response too large".into(),
            _ => e.to_string(),
        });
    }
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

/// Check the standing fleet `Ready` comment record on `owner/repo#pr` at `head`: must be
/// signed by `seat` and name that PR (including owner when supplied) on its first line.
fn matching_standing_ready<'a>(
    records: &'a [crate::forge::CommentRecord],
    note_authors: &[String],
    owner: &str,
    repo: &str,
    pr: u64,
    head: &str,
    seat: &str,
) -> Option<&'a crate::forge::CommentRecord> {
    let fleet: Vec<_> = records
        .iter()
        .filter(|r| crate::bot::is_note_author(&r.comment.author, note_authors))
        .cloned()
        .collect();
    let standing = crate::bot::standing_ready_record(&fleet, head)?;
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
/// standing fleet `Ready` comment signed by `seat` and naming that PR (including owner
/// when supplied) on its first line, return `Some((pr, head))` (hgl-ai#1945).
///
/// Queries open pull requests for `branch` rather than trusting a single-PR hint, so a
/// second open PR on the same `(branch, head)` (e.g. targeting another base) always
/// surfaces as ambiguous instead of being skipped.
#[allow(clippy::too_many_arguments)]
pub async fn posted_ready(
    forge: &impl Forge,
    owner: &str,
    note_authors: &[String],
    repo: &str,
    branch: &str,
    head: &str,
    seat: &str,
) -> std::result::Result<Option<(u64, String)>, String> {
    if hgl_ai_proto::check_head(head).is_err() {
        return Ok(None);
    }
    let pulls = forge
        .branch_pulls(repo, branch, BranchPulls::Open)
        .await
        .map_err(|e| match e {
            crate::Error::Invalid(why) => why,
            _ => "PR lookup failed".to_string(),
        })?;
    let matching: Vec<u64> = pulls
        .into_iter()
        .filter(|p| p.head.eq_ignore_ascii_case(head))
        .map(|p| p.number)
        .collect();
    let pr = match matching.as_slice() {
        [] => return Ok(None),
        [pr] => *pr,
        many => {
            let list = many
                .iter()
                .map(|n| format!("{repo}#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "multiple open PRs on this branch at this head ({list})"
            ));
        }
    };
    let records = forge
        .comment_records(repo, pr)
        .await
        .map_err(|_| "PR comment lookup failed".to_string())?;
    if matching_standing_ready(&records, note_authors, owner, repo, pr, head, seat).is_none() {
        return Ok(None);
    }
    Ok(Some((pr, head.to_ascii_lowercase())))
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

    #[tokio::test]
    async fn forgejo_merge_fallback_reads_one_exact_pair() {
        // Forgejo 15 replies reduced to the fields used here, with repository names
        // and refs replaced. #399 was returned even though #400 merged the same head.
        let dir = tempfile::tempdir().unwrap();
        let api = "https://forge.example.test/forge/api/v1";
        for (number, base, state, merged) in [
            (5700, "main", "closed", true),
            (399, "main", "closed", false),
            (238, "stack/base", "closed", true),
            (5708, "stack/base", "open", false),
        ] {
            let reply = serde_json::json!({
                "number":number, "state":state, "merged":merged,
                "head":{"ref":"task/a#b","repo":{"full_name":"o/r"}},
                "base":{"ref":base,"repo":{"full_name":"o/r"}}
            });
            let path = format!("repos/o/r/pulls/{}/task%2Fa%23b", base.replace('/', "%2F"));
            let t = Arc::new(Scripted::new(api).ok(&path, &reply.to_string()));
            let forge = crate::forge::Adapter::Forgejo(forgejo(dir.path(), t.clone()));
            assert_eq!(
                merged_branch(&forge, "o", "r", base, "task/a#b").await,
                Ok(merged)
            );
            assert_eq!(t.calls(), [path]);
        }
    }

    #[tokio::test]
    async fn forgejo_merge_fallback_distinguishes_absence_from_safe_failures() {
        let dir = tempfile::tempdir().unwrap();
        let api = "https://forge.example.test/forge/api/v1";
        let path = "repos/o/r/pulls/main/topic";
        for (script, expected) in [
            (Scripted::new(api).status(path, 404), Ok(false)),
            (Scripted::new(api).status(path, 503), Err("HTTP 503")),
            (
                Scripted::new(api).status(path, 429),
                Err("HTTP 429 rate limit"),
            ),
            (
                Scripted::handler(api, |_| Err("timed out".into())),
                Err("timed out"),
            ),
            (
                Scripted::handler(api, |_| Err("cannot connect".into())),
                Err("cannot connect"),
            ),
            (
                Scripted::handler(api, |_| Err("private".into())),
                Err("forge request failed"),
            ),
        ] {
            let t = Arc::new(script);
            let forge = crate::forge::Adapter::Forgejo(forgejo(dir.path(), t.clone()));
            assert_eq!(
                merged_branch(&forge, "o", "r", "main", "topic").await,
                expected.map_err(String::from)
            );
            assert_eq!(t.calls(), [path]);
        }
    }

    /// hgl-ai#1945: a standing fleet Ready comment on the unique open same-repo branch PR
    /// at the pushed head is detected; two open PRs on the same `(branch, head)` (e.g.
    /// targeting different base branches) always surface ambiguity naming both PRs;
    /// lookup failures surface `Err`; unsigned, other-seat, wrong-PR, wrong-repo,
    /// wrong-owner, PR-less, foreign, withdrawn, fork, wrong-branch, and moved-head cases
    /// return `Ok(None)`.
    #[tokio::test]
    async fn posted_ready_enforces_branch_uniqueness_and_identity() {
        const API: &str = "https://forge.example.test/forge/api/v1";
        let head = "2feb0ba7".repeat(5);
        let other = "f2990857".repeat(5);
        let branch = "codex/q1941-test";
        let authors = vec!["hgl-bot".to_string()];
        let dir = tempfile::tempdir().unwrap();

        let list_pr = |number: u64, pr_branch: &str, sha: &str, head_repo: &str| {
            format!(
                r#"[{{"id":1,"number":{number},"body":"Closes #1941","head":{{"ref":"{pr_branch}","sha":"{sha}","repo":{{"full_name":"{head_repo}"}}}},"base":{{"ref":"main"}}}}]"#
            )
        };
        let ok_comments = format!(
            r#"[{{"id":10,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:00:00Z","body":"[claude] (w35) Ready: r#1943 at {head}\nchecks pass"}}]"#
        );

        // 1. Unique open same-repo PR on (branch, head) with standing fleet Ready passes.
        //    A second open PR on the same branch at an older head does not cause ambiguity.
        let mixed_heads = format!(
            r#"[{{"id":1,"number":1940,"body":"","head":{{"ref":"{branch}","sha":"{other}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main"}}}},{{"id":2,"number":1943,"body":"","head":{{"ref":"{branch}","sha":"{head}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main"}}}}]"#
        );
        let f_ok = forgejo(
            dir.path(),
            Arc::new(
                Scripted::new(API)
                    .reply(
                        "repos/o/r/pulls?state=open&limit=50",
                        200,
                        &mixed_heads,
                        Some(2),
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
            posted_ready(&f_ok, "o", &authors, "r", branch, &head, "w35")
                .await
                .unwrap(),
            Some((1943, head.clone()))
        );

        // 2. Two open PRs on the same (branch, head) to different base branches ALWAYS
        //    surface ambiguity naming both PRs (so a standing Ready on #1944 cannot be
        //    masked by checking #1943 alone).
        let dup_list = format!(
            r#"[{{"id":1,"number":1943,"body":"","head":{{"ref":"{branch}","sha":"{head}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main"}}}},{{"id":2,"number":1944,"body":"","head":{{"ref":"{branch}","sha":"{head}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"release"}}}}]"#
        );
        let f_ambig = forgejo(
            dir.path(),
            Arc::new(Scripted::new(API).reply(
                "repos/o/r/pulls?state=open&limit=50",
                200,
                &dup_list,
                Some(2),
                None,
            )),
        );
        let err = posted_ready(&f_ambig, "o", &authors, "r", branch, &head, "w35")
            .await
            .unwrap_err();
        assert!(
            err.contains("multiple open PRs") && err.contains("r#1943") && err.contains("r#1944"),
            "{err}"
        );

        // 3. Transient 500 PR lookup error surfaces Err instead of returning Ok(None).
        let f_err = forgejo(
            dir.path(),
            Arc::new(Scripted::new(API).reply(
                "repos/o/r/pulls?state=open&limit=50",
                500,
                r#"{"message":"boom"}"#,
                None,
                None,
            )),
        );
        let err = posted_ready(&f_err, "o", &authors, "r", branch, &head, "w35")
            .await
            .unwrap_err();
        assert!(err.contains("PR lookup failed"), "{err}");

        // 4. Identity, clearing, and branch/head/fork checks.
        let check = |pr_branch: &str,
                     sha: &str,
                     head_repo: &str,
                     comments: &str,
                     count: usize,
                     seat: &str| {
            let f = forgejo(
                dir.path(),
                Arc::new(
                    Scripted::new(API)
                        .reply(
                            "repos/o/r/pulls?state=open&limit=50",
                            200,
                            &list_pr(1943, pr_branch, sha, head_repo),
                            Some(1),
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
                posted_ready(&f, "o", &authors, "r", branch, &head, &seat)
                    .await
                    .unwrap()
            }
        };

        let unsigned = format!(
            r#"[{{"id":11,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] Ready: r#1943 at {head}"}}]"#
        );
        assert_eq!(check(branch, &head, "o/r", &unsigned, 1, "w35").await, None);
        assert_eq!(
            check(branch, &head, "o/r", &ok_comments, 1, "w99").await,
            None
        );

        let wrong_pr = format!(
            r#"[{{"id":12,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#9999 at {head}"}}]"#
        );
        assert_eq!(check(branch, &head, "o/r", &wrong_pr, 1, "w35").await, None);

        let wrong_repo = format!(
            r#"[{{"id":13,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: other#1943 at {head}"}}]"#
        );
        assert_eq!(
            check(branch, &head, "o/r", &wrong_repo, 1, "w35").await,
            None
        );

        let wrong_owner = format!(
            r#"[{{"id":131,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: unrelated/r#1943 at {head}"}}]"#
        );
        assert_eq!(
            check(branch, &head, "o/r", &wrong_owner, 1, "w35").await,
            None
        );

        let qualified_owner = format!(
            r#"[{{"id":132,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: o/r#1943 at {head}"}}]"#
        );
        assert_eq!(
            check(branch, &head, "o/r", &qualified_owner, 1, "w35").await,
            Some((1943, head.clone()))
        );

        let no_pr = format!(
            r#"[{{"id":14,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready at {head}"}}]"#
        );
        assert_eq!(check(branch, &head, "o/r", &no_pr, 1, "w35").await, None);

        let foreign = format!(
            r#"[{{"id":15,"user":{{"login":"stranger"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#1943 at {head}"}}]"#
        );
        assert_eq!(check(branch, &head, "o/r", &foreign, 1, "w35").await, None);

        let cleared = format!(
            r#"[{{"id":16,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] (w35) Ready: r#1943 at {head}"}},{{"id":17,"user":{{"login":"hgl-bot"}},"created_at":"2026-12-13T01:52:00Z","body":"[claude] Sent back: fix it"}}]"#
        );
        assert_eq!(check(branch, &head, "o/r", &cleared, 2, "w35").await, None);
        assert_eq!(
            check("other-branch", &head, "o/r", &ok_comments, 1, "w35").await,
            None
        );
        assert_eq!(
            check(branch, &head, "fork/r", &ok_comments, 1, "w35").await,
            None
        );
        assert_eq!(
            check(branch, &other, "o/r", &ok_comments, 1, "w35").await,
            None
        );
    }
}
