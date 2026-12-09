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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_of_requires_the_exact_issue_and_repository() {
        assert!(body_names_task("Part of #283.", "o", "r", 283));
        assert!(body_names_task("Part of o/r#283", "o", "r", 283));
        assert!(!body_names_task("Part of other/r#283", "o", "r", 283));
        assert!(!body_names_task("Part of #2831", "o", "r", 283));
        assert!(!body_names_task("not part of #283", "o", "r", 283));
    }
}
