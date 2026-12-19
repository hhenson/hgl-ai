//! Commit identity, independent of branch names, PR descriptions and Ready order.
use std::collections::{BTreeMap, BTreeSet};

use super::{Result, order::Preference, resp};
use crate::forge::{Forge, OpenPrHead};
use crate::land::check::Phases;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::OnceCell;

pub(crate) struct Rank {
    pub position: usize,
    waits_for_drop: bool,
}

/// Only reachability forces a tip ahead of another. Among the currently
/// eligible tips prefer the approved order, regardless of ancestry depth.
/// Include every open tip so held ancestors still block their descendants.
pub(crate) fn ranks(
    open: &[OpenPrHead],
    histories: &BTreeMap<String, impl std::borrow::Borrow<BTreeSet<String>>>,
    order: &Preference,
) -> Result<BTreeMap<u64, Rank>> {
    // Use only exact, still-open withdrawals. A cached history may also
    // contain a dropped head that has since moved or closed.
    let dropped: Vec<_> = open
        .iter()
        .filter(|p| order.dropped(p.number, &p.head))
        .collect();
    let mut remaining: Vec<_> = open.iter().collect();
    remaining.sort_by_key(|p| (order.priority(p.number, &p.head), p.number));
    let mut ranks = BTreeMap::new();
    while !remaining.is_empty() {
        let i = remaining
            .iter()
            .position(|p| {
                let history = histories[&p.head].borrow();
                !remaining
                    .iter()
                    .any(|other| other.head != p.head && history.contains(&other.head))
            })
            .ok_or_else(|| resp("open PRs", "cyclic tip ancestry"))?;
        let p = remaining.remove(i);
        let history = histories[&p.head].borrow();
        let waits_for_drop = dropped
            .iter()
            .any(|d| d.number == p.number || (d.head != p.head && history.contains(&d.head)));
        ranks.insert(
            p.number,
            Rank {
                position: ranks.len(),
                waits_for_drop,
            },
        );
    }
    Ok(ranks)
}

/// A withdrawal and its descendants lose shared-history ties. Their
/// strict descendants must still wait for the commits they contain.
pub(crate) fn blocks(
    earlier: &OpenPrHead,
    head: &str,
    histories: &BTreeMap<String, impl std::borrow::Borrow<BTreeSet<String>>>,
    rank: &Rank,
) -> bool {
    let mine = histories[head].borrow();
    if earlier.head != head && mine.contains(&earlier.head) {
        return true;
    }
    !rank.waits_for_drop && !mine.is_disjoint(histories[&earlier.head].borrow())
}

type CommitRange = Arc<BTreeSet<String>>;
const CHECKOUT_READ: &str = "checkout range";
const FORGE_READ: &str = "forge range";
/// `(repository, main, head)`, and the one read of that range.
type RangeCells = BTreeMap<(String, String, String), Arc<OnceCell<CommitRange>>>;

/// Successful SHA-to-SHA ranges shared by the candidates in one Land check.
/// A Land check also passes the open-head list it judges its peers by and its
/// scratch checkout of `main` and those heads (hgl-ai#2275): every candidate then
/// ranks against that one list, and a range is read from the checkout. The forge
/// answers only what the checkout cannot. Concurrent candidates share one read
/// per range; a failed read is not kept.
#[derive(Default)]
pub(crate) struct CommitRanges {
    entries: Mutex<RangeCells>,
    open: Option<Vec<OpenPrHead>>,
    git: Option<PathBuf>,
    /// Reads by source, counted when they end or are cancelled.
    reads: Phases,
    list_reads: AtomicUsize,
}

/// Range reads made by one check, by source, with their summed time. A checkout
/// read that fails falls back to the forge and counts under both.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RangeReads {
    pub local: usize,
    pub forge: usize,
    pub spent: Duration,
}

impl CommitRanges {
    /// With a label, a check stopped before [`CommitRanges::finish`] logs its
    /// range reads so far.
    pub(crate) fn for_check(
        label: Option<String>,
        open: Option<&[OpenPrHead]>,
        git: Option<&Path>,
    ) -> CommitRanges {
        CommitRanges {
            open: open.map(<[_]>::to_vec),
            git: git.map(Path::to_path_buf),
            reads: label.map(Phases::labelled).unwrap_or_default(),
            ..CommitRanges::default()
        }
    }

    /// The caller logged the range reads.
    pub(crate) fn finish(&self) {
        self.reads.finish();
    }

    /// Range reads made so far, and open-list reads beyond the list given.
    pub(crate) fn reads(&self) -> (RangeReads, usize) {
        let (local, local_spent) = self.reads.calls(CHECKOUT_READ);
        let (forge, forge_spent) = self.reads.calls(FORGE_READ);
        (
            RangeReads {
                local,
                forge,
                spent: local_spent + forge_spent,
            },
            self.list_reads.load(Ordering::Relaxed),
        )
    }

    async fn open_heads(&self, forge: &impl Forge, repo: &str) -> Result<Vec<OpenPrHead>> {
        if let Some(open) = &self.open {
            return Ok(open.clone());
        }
        self.list_reads.fetch_add(1, Ordering::Relaxed);
        forge.open_pr_heads(repo).await
    }

    async fn read(
        &self,
        forge: &impl Forge,
        repo: &str,
        main: &str,
        head: &str,
    ) -> Result<CommitRange> {
        let key = (repo.to_owned(), main.to_owned(), head.to_owned());
        let cell = self
            .entries
            .lock()
            .expect("commit ranges")
            .entry(key)
            .or_default()
            .clone();
        cell.get_or_try_init(|| async {
            let local = match &self.git {
                Some(git) => self
                    .reads
                    .time(
                        CHECKOUT_READ,
                        crate::land::history::unlanded(git, main, head),
                    )
                    .await
                    .ok(),
                None => None,
            };
            let range = match local {
                Some(range) => Ok(range),
                None => {
                    self.reads
                        .time(FORGE_READ, forge.unlanded_commits(repo, main, head))
                        .await
                }
            };
            range.map(Arc::new)
        })
        .await
        .cloned()
    }
}

async fn read_range(
    forge: &impl Forge,
    repo: &str,
    main: &str,
    head: &str,
    ranges: Option<&CommitRanges>,
) -> Result<CommitRange> {
    match ranges {
        Some(ranges) => ranges.read(forge, repo, main, head).await,
        None => forge.unlanded_commits(repo, main, head).await.map(Arc::new),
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
    order: &Preference,
) -> Result<Option<u64>> {
    predecessor_with_ranges(
        forge,
        repo,
        number,
        head,
        main,
        PredecessorContext { position, order },
        None,
    )
    .await
}

pub(crate) struct PredecessorContext<'a> {
    pub position: Option<&'a str>,
    pub order: &'a Preference,
}

pub(crate) async fn predecessor_with_ranges(
    forge: &impl Forge,
    repo: &str,
    number: u64,
    head: &str,
    main: &str,
    context: PredecessorContext<'_>,
    ranges: Option<&CommitRanges>,
) -> Result<Option<u64>> {
    let PredecessorContext { position, order } = context;
    let mut others = Vec::new();
    let open = match ranges {
        Some(ranges) => ranges.open_heads(forge, repo).await?,
        None => forge.open_pr_heads(repo).await?,
    };
    for pr in open {
        if pr.number == 0 {
            return Err(resp("open PRs", "invalid number"));
        }
        if pr.number != number {
            hgl_ai_proto::check_head(&pr.head).map_err(|_| resp("open PRs", "invalid head"))?;
            if pr.head != main {
                others.push(pr);
            }
        }
    }
    if others.is_empty() {
        return Ok(None);
    }
    let mine = read_range(forge, repo, main, head, ranges).await?;
    if mine.is_empty() {
        return Ok(None);
    }
    let mut histories = BTreeMap::new();
    for pr in &others {
        if pr.head != head {
            histories.insert(
                pr.head.clone(),
                read_range(forge, repo, main, &pr.head, ranges).await?,
            );
        }
    }
    histories.insert(head.to_owned(), mine);
    others.push(OpenPrHead {
        number,
        head: head.to_owned(),
    });
    let ranks = ranks(&others, &histories, order)?;
    others.sort_by_key(|p| ranks[&p.number].position);
    let mut ahead = None;
    for pr in others {
        if pr.number == number {
            break;
        }
        let other = pr.head.as_str();
        if !blocks(&pr, head, &histories, &ranks[&pr.number]) {
            continue;
        }
        if let Some(base) = position.filter(|base| *base != main) {
            if ahead.is_none() {
                ahead = Some(read_range(forge, repo, main, base, ranges).await?);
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
                predecessor(&forge, "r", 9, &head, &main, None, &Preference::default())
                    .await
                    .unwrap(),
                Some(4)
            );
            assert_eq!(
                predecessor(&forge, "r", 4, &peer, &main, None, &Preference::default())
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

    /// hgl-ai#2275: without a checkout, one Land check still reads each range once,
    /// and its candidates rank against the open-head list it was given.
    #[tokio::test]
    async fn one_land_check_reads_each_range_once_against_its_open_list() {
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
        let open = [
            OpenPrHead {
                number: 9,
                head: head.clone(),
            },
            OpenPrHead {
                number: 4,
                head: peer.clone(),
            },
        ];
        let ranges = CommitRanges::for_check(None, Some(&open), None);
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
            for (pr, candidate, expected) in [(9, &head, Some(4)), (4, &peer, None)] {
                let context = PredecessorContext {
                    position: None,
                    order: &Preference::default(),
                };
                assert_eq!(
                    predecessor_with_ranges(
                        &forge,
                        "r",
                        pr,
                        candidate,
                        &main,
                        context,
                        Some(&ranges)
                    )
                    .await
                    .unwrap(),
                    expected,
                );
            }
        })
        .await;
        let (reads, lists) = ranges.reads();
        assert_eq!((reads.local, reads.forge, lists), (0, 2, 0));
        let calls = fx.api.calls();
        for sha in [&head, &peer] {
            let route = format!("commits?sha={sha}");
            assert_eq!(calls.iter().filter(|c| c.url.contains(&route)).count(), 1);
        }
        assert!(!calls.iter().any(|c| c.url.contains("pulls?state=open")));
    }

    /// hgl-ai#2275: candidates that miss the same range at once share one read.
    #[tokio::test]
    async fn overlapping_misses_share_one_range_read() {
        let (main, head) = ("a".repeat(40), "b".repeat(40));
        let fx = Fixture::new(&["r"]);
        fx.api.set(|r| {
            r.main = main.clone();
            r.commit(&head, &main);
        });
        let (arrived, held) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        fx.api
            .on(Method::Get, "commits", 1, Hook::Hold(arrived, wait));
        let ranges = CommitRanges::for_check(None, Some(&[]), None);
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
            let (first, second, ()) = tokio::join!(
                ranges.read(&forge, "r", &main, &head),
                ranges.read(&forge, "r", &main, &head),
                async {
                    held.await.unwrap();
                    resume.send(()).unwrap();
                },
            );
            assert_eq!(first.unwrap(), second.unwrap());
        })
        .await;
        let (reads, _) = ranges.reads();
        assert_eq!((reads.local, reads.forge), (0, 1));
        let route = format!("commits?sha={head}");
        assert_eq!(
            fx.api
                .calls()
                .iter()
                .filter(|c| c.url.contains(&route))
                .count(),
            1
        );
    }

    /// hgl-ai#2275 r2: a range read cancelled while the forge holds it still counts,
    /// so a Land check its bound stops reports where the time went.
    #[tokio::test]
    async fn a_cancelled_range_read_still_counts() {
        let (main, head) = ("a".repeat(40), "b".repeat(40));
        let fx = Fixture::new(&["r"]);
        fx.api.set(|r| {
            r.main = main.clone();
            r.commit(&head, &main);
        });
        let (arrived, held) = tokio::sync::oneshot::channel();
        let (_resume, wait) = tokio::sync::oneshot::channel::<()>();
        fx.api
            .on(Method::Get, "commits", 1, Hook::Hold(arrived, wait));
        let ranges = CommitRanges::for_check(None, Some(&[]), None);
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
            let read = ranges.read(&forge, "r", &main, &head);
            tokio::select! {
                result = read => panic!("the held read finished: {:?}", result.err()),
                arrived = held => arrived.unwrap(),
            }
        })
        .await;
        let (reads, _) = ranges.reads();
        assert_eq!((reads.local, reads.forge), (0, 1));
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
                predecessor(&forge, "r", 9, &head, &main, None, &Preference::default())
                    .await
                    .is_err()
            );
        })
        .await;
    }
}
