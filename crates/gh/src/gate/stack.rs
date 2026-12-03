//! Commit identity, independent of branch names, PR descriptions and Ready order.
use std::collections::BTreeSet;

use super::{Gh, Result, exec, resp};
use serde::{Deserialize, de::DeserializeOwned};

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

#[derive(Deserialize)]
struct OpenPr {
    number: u64,
    head: Commit,
}

#[derive(Deserialize)]
struct Comparison {
    ahead_by: u64,
    commits: Vec<Commit>,
}

async fn pages<T: DeserializeOwned>(gh: &impl Gh, path: &str) -> Result<Vec<T>> {
    let body = gh.read_bounded(path, true, 32 * 1024 * 1024).await?;
    serde_json::Deserializer::from_str(&body)
        .into_iter()
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| resp("stack history", "malformed GitHub page"))
}

/// All commits reachable from the exact head but absent from the exact main.
/// The unpaginated compare endpoint truncates large comparisons.
async fn unlanded(gh: &impl Gh, full: &str, main: &str, head: &str) -> Result<BTreeSet<String>> {
    let path = format!("repos/{full}/compare/{main}...{head}?per_page=100");
    let mut commits = BTreeSet::new();
    let mut total = None;
    for page in pages::<Comparison>(gh, &path).await? {
        if total
            .replace(page.ahead_by)
            .is_some_and(|previous| previous != page.ahead_by)
        {
            return Err(resp("compare", "inconsistent commit counts"));
        }
        for commit in page.commits {
            hgl_ai_proto::check_head(&commit.sha)
                .map_err(|_| resp("compare", "invalid commit ID"))?;
            commits.insert(commit.sha);
        }
    }
    if total != Some(commits.len() as u64) || (!commits.is_empty() && !commits.contains(head)) {
        return Err(resp("compare", "incomplete commit history"));
    }
    Ok(commits)
}

/// A speculative train position can include an open predecessor already ahead of it.
/// Every landing, including the train front, checks against actual main.
pub(crate) async fn predecessor(
    gh: &impl Gh,
    full: &str,
    number: u64,
    head: &str,
    main: &str,
    position: Option<&str>,
) -> Result<Option<u64>> {
    let path = format!("repos/{full}/pulls?state=open&per_page=100");
    let pages = pages::<Vec<OpenPr>>(gh, &path).await?;
    if pages.is_empty() {
        return Err(resp("open PRs", "missing page"));
    }
    let mut others = Vec::new();
    for pr in pages.into_iter().flatten() {
        if pr.number == 0 {
            return Err(resp("open PRs", "invalid number"));
        }
        if pr.number != number {
            hgl_ai_proto::check_head(&pr.head.sha).map_err(|_| resp("open PRs", "invalid head"))?;
            others.push(pr);
        }
    }
    if others.is_empty() {
        return Ok(None);
    }
    let mine = unlanded(gh, full, main, head).await?;
    if mine.is_empty() {
        return Ok(None);
    }
    let mut ahead = None;
    for pr in others {
        let other = pr.head.sha.as_str();
        if other == main {
            continue;
        }
        if !mine.contains(other) {
            let theirs = unlanded(gh, full, main, other).await?;
            // A strict descendant consumes this PR. A diverged tip can still
            // contribute an earlier unlanded commit to this PR.
            if theirs.contains(head) || mine.is_disjoint(&theirs) {
                continue;
            }
        }
        if let Some(base) = position.filter(|base| *base != main) {
            if ahead.is_none() {
                ahead = Some(unlanded(gh, full, main, base).await?);
            }
            if ahead.as_ref().is_some_and(|ahead| ahead.contains(other)) {
                continue;
            }
        }
        return Ok(Some(pr.number));
    }
    Ok(None)
}

/// A delta receipt is usable only when its omitted history is on actual main.
pub(crate) async fn on_main(gh: &impl Gh, full: &str, main: &str, base: &str) -> Result<bool> {
    hgl_ai_proto::check_head(base).map_err(|_| resp("review base", "invalid commit ID"))?;
    if base == main {
        return Ok(true);
    }
    let compare = match exec::get(
        gh,
        &format!("repos/{full}/compare/{base}...{main}?per_page=1"),
    )
    .await
    {
        Ok(v) => v,
        Err(e) if exec::is_not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    match compare["status"].as_str() {
        Some("ahead" | "identical") => Ok(true),
        Some("behind" | "diverged") => Ok(false),
        _ => Err(resp("review base comparison", "unknown ancestry")),
    }
}

pub(super) async fn eligible_receipts(
    gh: &impl Gh,
    full: &str,
    main: &str,
    mut receipts: Vec<super::SeenReceipt>,
) -> Result<Vec<super::SeenReceipt>> {
    let bases: BTreeSet<_> = receipts
        .iter()
        .filter(|r| r.receipt.verdict == hgl_ai_proto::Verdict::Clean)
        .filter_map(|r| r.receipt.review_base.as_deref())
        .collect();
    let mut pending = BTreeSet::new();
    for base in bases {
        if !on_main(gh, full, main, base).await? {
            pending.insert(base.to_owned());
        }
    }
    receipts.retain(|r| {
        r.receipt.verdict != hgl_ai_proto::Verdict::Clean
            || r.receipt
                .review_base
                .as_ref()
                .is_none_or(|base| !pending.contains(base))
    });
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use serde_json::json;

    #[tokio::test]
    async fn a_diverged_tip_still_blocks_on_a_shared_unlanded_commit_on_later_pages() {
        let (main, head, peer, shared) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let first_page = |body, path: &str| {
            format!(
                "HTTP/2.0 200 OK\nLink: <https://api.github.com/{path}>; rel=\"next\"\n\n{body}"
            )
        };
        let gh = FakeGh::default()
            .on(
                "pulls?state=open",
                &first_page(json!([{"number":9,"head":{"sha":head}}]), "pull-page-2"),
            )
            .on(
                "pull-page-2",
                &json!([{"number":4,"head":{"sha":peer}}]).to_string(),
            )
            .on(
                &format!("{main}...{head}"),
                &json!({"ahead_by":2,"commits":[{"sha":shared},{"sha":head}]}).to_string(),
            )
            .on(
                &format!("{main}...{peer}"),
                &first_page(
                    json!({"ahead_by":2,"commits":[{"sha":shared}]}),
                    "commit-page-2",
                ),
            )
            .on(
                "commit-page-2",
                &json!({"ahead_by":2,"commits":[{"sha":peer}]}).to_string(),
            );
        assert_eq!(
            predecessor(&gh, "o/r", 9, &head, &main, None)
                .await
                .unwrap(),
            Some(4)
        );
    }

    #[tokio::test]
    async fn incomplete_history_cannot_clear_a_stack() {
        let (main, head, other) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let gh = FakeGh::default()
            .on(
                "pulls?state=open",
                &json!([{"number":4,"head":{"sha":other}}]).to_string(),
            )
            .on(
                "compare/",
                &json!({"ahead_by":2,"commits":[{"sha":head}]}).to_string(),
            );
        assert!(
            predecessor(&gh, "o/r", 9, &head, &main, None)
                .await
                .is_err()
        );
    }
}
