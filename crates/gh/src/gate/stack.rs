//! Commit identity, independent of branch names, PR descriptions and Ready order.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use super::{Result, resp};
use crate::forge::Forge;

/// A strict descendant includes every open tip its parent contains, plus
/// its own. Diverged branches sharing an older tip used to block each other.
/// Break those cycles by the same total order at projection and landing.
pub(crate) fn rank(
    commits: &BTreeSet<String>,
    open: &BTreeSet<String>,
    number: u64,
) -> (usize, u64) {
    (commits.intersection(open).count(), number)
}

type CommitRange = Arc<BTreeSet<String>>;

/// Successful SHA-to-SHA ranges shared by the candidates in one Land check.
/// Open PR lists and mutable metadata are still read through the forge.
#[derive(Default)]
pub(crate) struct CommitRanges {
    entries: Mutex<BTreeMap<(String, String, String), CommitRange>>,
}

impl CommitRanges {
    async fn read(
        &self,
        forge: &impl Forge,
        repo: &str,
        main: &str,
        head: &str,
    ) -> Result<CommitRange> {
        let key = (repo.to_owned(), main.to_owned(), head.to_owned());
        if let Some(range) = self
            .entries
            .lock()
            .expect("commit ranges")
            .get(&key)
            .cloned()
        {
            return Ok(range);
        }
        let range = Arc::new(forge.unlanded_commits(repo, main, head).await?);
        self.entries
            .lock()
            .expect("commit ranges")
            .insert(key, range.clone());
        Ok(range)
    }
}

/// A speculative train position can include an open predecessor already ahead of it.
/// Every landing, including the train front, checks against actual main.
pub(crate) async fn predecessor(
    forge: &impl Forge,
    repo: &str,
    number: u64,
    head: &str,
    main: &str,
    position: Option<&str>,
) -> Result<Option<u64>> {
    predecessor_with_ranges(
        forge,
        repo,
        number,
        head,
        main,
        position,
        &CommitRanges::default(),
    )
    .await
}

pub(crate) async fn predecessor_with_ranges(
    forge: &impl Forge,
    repo: &str,
    number: u64,
    head: &str,
    main: &str,
    position: Option<&str>,
    ranges: &CommitRanges,
) -> Result<Option<u64>> {
    let mut others = Vec::new();
    for pr in forge.open_pr_heads(repo).await? {
        if pr.number == 0 {
            return Err(resp("open PRs", "invalid number"));
        }
        if pr.number != number {
            hgl_ai_proto::check_head(&pr.head).map_err(|_| resp("open PRs", "invalid head"))?;
            others.push(pr);
        }
    }
    if others.is_empty() {
        return Ok(None);
    }
    let mine = ranges.read(forge, repo, main, head).await?;
    if mine.is_empty() {
        return Ok(None);
    }
    let mut open: BTreeSet<_> = others.iter().map(|p| p.head.clone()).collect();
    open.insert(head.to_string());
    let mine_rank = rank(&mine, &open, number);
    let mut ahead = None;
    for pr in others {
        let other = pr.head.as_str();
        if other == main {
            continue;
        }
        if other == head || !mine.contains(other) {
            let theirs = if other == head {
                &mine
            } else {
                &ranges.read(forge, repo, main, other).await?
            };
            if theirs.contains(head) && other != head || mine.is_disjoint(theirs) {
                continue;
            }
            let other_rank = rank(theirs, &open, pr.number);
            let (first, second) = if mine_rank < other_rank {
                (number, pr.number)
            } else {
                (pr.number, number)
            };
            tracing::warn!(
                repo,
                first,
                second,
                "shared unlanded history: breaking stack cycle"
            );
            if mine_rank < other_rank {
                continue;
            }
        }
        if let Some(base) = position.filter(|base| *base != main) {
            if ahead.is_none() {
                ahead = Some(ranges.read(forge, repo, main, base).await?);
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
pub(crate) async fn on_main(
    forge: &impl Forge,
    repo: &str,
    main: &str,
    base: &str,
) -> Result<bool> {
    hgl_ai_proto::check_head(base).map_err(|_| resp("review base", "invalid commit ID"))?;
    if base == main {
        return Ok(true);
    }
    forge.is_ancestor(repo, base, main).await
}

pub(super) async fn eligible_receipts(
    forge: &impl Forge,
    repo: &str,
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
        if !on_main(forge, repo, main, base).await? {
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
    use crate::forge::{self, http::Method};
    use crate::testutil::forgejo::{Fixture, Hook};

    #[tokio::test]
    async fn a_diverged_tip_still_blocks_on_a_shared_unlanded_commit_on_later_pages() {
        let (main, head, peer, shared) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let fx = Fixture::new(&["r"]);
        fx.api.set(|r| {
            r.main = main.clone();
            r.pull(9, &head);
            r.pull(4, &peer);
            r.commit(&head, &shared);
            r.commit(&peer, &shared);
            r.commit(&shared, &main);
            r.page_size = Some(1);
        });
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
            assert_eq!(
                predecessor(&forge, "r", 9, &head, &main, None)
                    .await
                    .unwrap(),
                Some(4)
            );
            assert_eq!(
                predecessor(&forge, "r", 4, &peer, &main, None)
                    .await
                    .unwrap(),
                None
            );
        })
        .await;
        let calls = fx.api.calls();
        for route in [
            "pulls?state=open".to_string(),
            format!("commits?sha={peer}"),
        ] {
            assert!(
                calls
                    .iter()
                    .any(|c| c.url.contains(&route) && c.url.contains("page=2")),
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn one_land_check_reads_each_commit_range_once_and_refreshes_open_heads() {
        let (main, head, peer, shared) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        );
        let fx = Fixture::new(&["r"]);
        fx.api.set(|r| {
            r.main = main.clone();
            r.pull(9, &head);
            r.pull(4, &peer);
            r.commit(&head, &shared);
            r.commit(&peer, &shared);
            r.commit(&shared, &main);
        });
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
            let ranges = CommitRanges::default();
            for (pr, candidate, expected) in [(9, &head, Some(4)), (4, &peer, None)] {
                assert_eq!(
                    predecessor_with_ranges(&forge, "r", pr, candidate, &main, None, &ranges)
                        .await
                        .unwrap(),
                    expected,
                );
            }
        })
        .await;
        let calls = fx.api.calls();
        for sha in [&head, &peer] {
            let route = format!("commits?sha={sha}");
            assert_eq!(calls.iter().filter(|c| c.url.contains(&route)).count(), 1);
        }
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.url.contains("pulls?state=open"))
                .count(),
            2,
        );
    }

    #[tokio::test]
    async fn incomplete_history_cannot_clear_a_stack() {
        let (main, head, other) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let fx = Fixture::new(&["r"]);
        fx.api.set(|r| {
            r.main = main.clone();
            r.pull(4, &other);
            r.commit(&head, &main);
        });
        fx.api.on(
            Method::Get,
            "commits",
            1,
            Hook::After(Box::new(|reply| {
                Ok(forge::http::Reply::new(200, reply.body).with_header("x-total-count", "2"))
            })),
        );
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
            assert!(
                predecessor(&forge, "r", 9, &head, &main, None)
                    .await
                    .is_err()
            );
        })
        .await;
    }
}
