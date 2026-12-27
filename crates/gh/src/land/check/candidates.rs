//! The coordinator uses the same facts and judgement as land check. Cache only
//! immutable commits and retained notes. Re-evaluate seat roles and holds each look.
use hgl_ai_proto::Kind;

use super::*;
use crate::builds::{PairReads, ahead::Walked};

/// A clean, ready PR the coordinator has not yet projected.
pub(crate) const WAITING_TO_JOIN: &str = "waiting to join";

#[derive(Default)]
pub struct Candidates {
    /// All open PRs at the last read, including those without a clean review.
    pub(crate) open: BTreeSet<u64>,
    stream: String,
    through: u64,
    notes: Vec<StreamNote>,
    git: BTreeMap<String, Checkout>,
}

/// Kept while its repository has a queue. A commit is fetched once; what depends on main
/// goes when main moves.
struct Checkout {
    main: String,
    /// Main and every open head at the last read.
    commits: Vec<String>,
    /// Every commit fetched, also of heads since replaced.
    held: BTreeSet<String>,
    fetches: usize,
    walked: Walked,
    dir: Arc<tempfile::TempDir>,
    histories: BTreeMap<String, BTreeSet<String>>,
    kept: Arc<HeadGit>,
    pairs: Arc<PairReads>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Candidate {
    pub pr: u64,
    pub head: String,
    pub seq: u64,
    pub skip: bool,
    pub predecessors: BTreeSet<String>,
    author: Option<Seat>,
    branch: String,
}

impl Candidate {
    /// A carried review can precede a Ready on the merge head.
    pub(crate) async fn author(&self, bus: &Bus, repo: &str, prefix: &str) -> Result<Option<Seat>> {
        if let Some(author) = &self.author {
            return Ok(Some(author.clone()));
        }
        let trees = bus.trees_strict().await?;
        let task = crate::state::pr_task(&trees, repo, &self.branch, self.pr, prefix);
        Ok(
            crate::state::current_seats(&trees, repo, &self.branch, task, &[], &[])
                .into_iter()
                .next(),
        )
    }
}

impl Candidates {
    /// The current heads and main, already fetched for this look.
    pub(crate) fn checkout(&self, repo: &str) -> Option<&std::path::Path> {
        self.git.get(repo).map(|git| git.dir.path())
    }

    /// Use the queue's own judgement for a manual gate's explanation, including
    /// carried receipts, owner questions and holds beyond the PR labels.
    pub(crate) async fn outside(
        forge: &impl Forge,
        s: &Settings,
        bus: &Bus,
        repo: &str,
        main: &str,
        dir: &std::path::Path,
        heads: &[(u64, String)],
    ) -> Result<BTreeMap<u64, &'static str>> {
        let hosts = bus.hosts().await?;
        let evidence = read_evidence(bus, s, &Seats::from_hosts(&hosts)).await?;
        let rules = s.gate_rules(repo);
        let shared = shared_facts(bus, s, repo, &rules, &hosts, Vec::new()).await?;
        let gather = Gather {
            preference: &Preference::default(),
            forge,
            s,
            bus,
            repo,
            rules,
            main: Ok(main.into()),
            git: Ok(dir),
            trees: LandingTrees::for_repo(s, repo, forge.git_read_token()),
            kept: Arc::default(),
            stack_ranges: stack::CommitRanges::default(),
            phases: Phases::default(),
            registry: Default::default(),
            evidence: &evidence,
        };
        let mut reasons = BTreeMap::new();
        for (pr, head) in heads {
            let pull = forge.land_pull(repo, *pr).await?;
            let facts =
                Box::pin(gather.facts(*pr, Some(head.clone()), Ok(pull), FactsScope::Ahead))
                    .await?;
            let (items, receipt) = reviewed_decision(&facts, &shared);
            let reason = if items
                .iter()
                .any(|l| l.item == 7 && l.status != Status::Holds)
            {
                "held"
            } else if receipt.is_none() {
                "no clean receipt for this head"
            } else if !ready_items(&items, false) {
                "waiting for landing prerequisites"
            } else {
                WAITING_TO_JOIN
            };
            reasons.insert(*pr, reason);
        }
        Ok(reasons)
    }

    /// The checkout, with the queue places already walked in it on this main.
    pub(crate) fn walked(&mut self, repo: &str) -> Option<(Arc<tempfile::TempDir>, &mut Walked)> {
        let git = self.git.get_mut(repo)?;
        Some((git.dir.clone(), &mut git.walked))
    }

    pub(crate) fn stream(&self) -> &str {
        &self.stream
    }

    /// An ejected PR must pass on its own. The candidate checkout already
    /// contains these pins and is invalidated whenever main or a head moves.
    pub(crate) async fn landing_tree(&self, repo: &str, head: &str) -> Result<Option<String>> {
        let git = self.git.get(repo).expect("cached checkout");
        let merge = git.kept.merge(git.dir.path(), &git.main, head).await?;
        Ok(match merge {
            history::Prediction::Clean(tree) => Some(tree),
            _ => None,
        })
    }

    /// Whether `head` landing on the checkout's main is a release cut under the recipe
    /// `recipe` (hgl-ai#2441), read from the candidate checkout.
    pub(crate) async fn cut(
        &self,
        bus: &Bus,
        repo: &str,
        head: &str,
        recipe: u64,
    ) -> Result<crate::gate::release::Cut> {
        let git = self.git.get(repo).expect("cached checkout");
        let trees = git.trees(LandingTrees::local(String::new()));
        crate::gate::release::cut_of(bus, &trees, repo, head, &git.main, Some(recipe)).await
    }

    /// Landing trees that read what the checkout holds there, and once.
    pub(crate) fn trees(&self, repo: &str, remote: LandingTrees) -> LandingTrees {
        match self.git.get(repo) {
            Some(git) => git.trees(remote),
            None => remote,
        }
    }

    async fn refresh(&mut self, bus: &Bus, s: &Settings) -> Result<()> {
        let (stream, first, last) = bus.notes_window().await?;
        if self.stream != stream {
            self.notes.clear();
            self.through = 0;
            self.stream = stream;
        }
        self.notes.retain(|n| n.seq >= first);
        let seats = s.review_inboxes();
        while self.through < last {
            let (page, end) = bus.read_page(&seats, self.through + 1, PAGE).await?;
            self.notes.extend(page.into_iter().filter(|n| {
                matches!(n.note.kind, Kind::Receipt | Kind::Ready) || plain(&n.note).is_some()
            }));
            self.through = end.unwrap_or(last);
        }
        Ok(())
    }

    pub(crate) async fn read(
        &mut self,
        forge: &impl Forge,
        s: &Settings,
        bus: &Bus,
        repo: &str,
        main: &str,
        order: &Preference,
    ) -> Result<Vec<Candidate>> {
        self.refresh(bus, s).await?;
        let hosts = bus.hosts().await?;
        let seats = Seats::from_hosts(&hosts);
        let key = repo_key(repo);
        let mut evidence = evidence(self.notes.iter().cloned(), &s.owner, &s.controller, &seats);
        // The controller's explicit order also supplies members, so a car
        // whose receipt the queue cannot read still stacks (hgl-ai#2617).
        // Keep a member's findings: they still exclude it.
        evidence.retain(|(r, pr), e| {
            r == &key && (e.reviews.iter().any(|r| r.clean) || order.prs.contains(pr))
        });
        self.open.clear();
        if evidence.is_empty() && order.prs.is_empty() {
            self.git.remove(repo);
            return Ok(Vec::new());
        }
        let open = forge.open_pr_heads(repo).await?;
        self.open.extend(open.iter().map(|p| p.number));
        let reviewed: Vec<_> = open
            .iter()
            .filter(|p| {
                evidence.contains_key(&(key.clone(), p.number)) || order.prs.contains(&p.number)
            })
            .collect();
        if reviewed.is_empty() {
            self.git.remove(repo);
            return Ok(Vec::new());
        }
        let mut commits = vec![main.to_owned()];
        commits.extend(open.iter().map(|o| o.head.clone()));
        commits.sort_unstable();
        commits.dedup();
        let url = s.clone_url_for(repo);
        let current = self
            .git
            .get(repo)
            .is_some_and(|git| git.main == main && git.commits == commits);
        if !current {
            let auth = crate::forge::fetch_auth(forge.git_read_token(), s, repo)?;
            // Out of the map while it changes: a failed fetch starts again.
            let git = match self.git.remove(repo) {
                Some(mut git) if git.fetches < Checkout::FETCHES => {
                    git.update(&url, main, commits, auth.git_read()).await?;
                    git
                }
                _ => Checkout::fetch(&url, main, commits, auth.git_read()).await?,
            };
            self.git.insert(repo.to_owned(), git);
        }
        let git = &self.git[repo];
        let dir = git.dir.clone();
        let rules = s.gate_rules(repo);
        let shared = shared_facts(bus, s, repo, &rules, &hosts, Vec::new()).await?;
        let gather = Gather {
            preference: order,
            forge,
            s,
            bus,
            repo,
            main: Ok(main.into()),
            git: Ok(dir.path()),
            trees: git.trees(LandingTrees::for_repo(s, repo, forge.git_read_token())),
            kept: git.kept.clone(),
            stack_ranges: stack::CommitRanges::default(),
            phases: Phases::default(),
            registry: Default::default(),
            evidence: &evidence,
            rules,
        };
        let mut list = Vec::new();
        for p in reviewed {
            let pr = p.number;
            let pull = forge.land_pull(repo, pr).await?;
            if pull.head != p.head {
                return Err(Error::Locked(format!(
                    "{repo} #{pr}: head changed during land check"
                )));
            }
            let facts =
                Box::pin(gather.facts(pr, Some(p.head.clone()), Ok(pull), FactsScope::Ahead))
                    .await?;
            let seq = ahead_sequence(&facts, &shared)
                .or_else(|| ordered_sequence(&facts, &shared).filter(|_| order.prs.contains(&pr)));
            if !order.dropped(pr, &p.head)
                && let Some(seq) = seq
            {
                let author = self
                    .notes
                    .iter()
                    .rev()
                    .map(|n| &n.note)
                    .find(|n| {
                        n.kind == Kind::Ready
                            && n.issue == pr
                            && n.repo.as_deref().map(repo_key).as_ref() == Some(&key)
                            && n.head.as_ref() == Some(&p.head)
                            && !n.sender.is_reserved()
                    })
                    .map(|n| n.sender.clone());
                // A release cut is gated on the nightly's steps whatever the exemption
                // (hgl-ai#2441).
                let exempt = facts.comparison.is_ok_and(|paths| {
                    crate::gate::every_path_matches(&paths, &gather.rules.verdicts_skip_paths)
                }) && !crate::gate::release::precedes_exemption(
                    Some(bus),
                    &gather.trees,
                    repo,
                    &p.head,
                    main,
                    None,
                )
                .await;
                list.push(Candidate {
                    pr,
                    branch: facts.pull.expect("read pull").branch,
                    head: p.head.clone(),
                    seq,
                    skip: exempt,
                    predecessors: BTreeSet::new(),
                    author,
                });
            }
        }
        list.sort_by_key(|c| c.pr);
        if !list.is_empty() && open.len() > 1 {
            self.git
                .get_mut(repo)
                .expect("cached checkout")
                .mark_stack(&mut list, &open, order)
                .await?;
        }
        Ok(list)
    }
}

impl Checkout {
    /// Each fetch adds a pack and replaced heads stay. Then clone again.
    const FETCHES: usize = 256;

    async fn fetch(
        url: &str,
        main: &str,
        commits: Vec<String>,
        auth: history::GitRead<'_>,
    ) -> Result<Self> {
        let ids: Vec<_> = commits.iter().map(String::as_str).collect();
        let dir = Arc::new(history::fetch_commits_as(url, &ids, auth).await?);
        Ok(Self {
            main: main.to_owned(),
            held: commits.iter().cloned().collect(),
            commits,
            fetches: 1,
            walked: Walked::default(),
            dir,
            histories: BTreeMap::new(),
            kept: Arc::default(),
            pairs: Arc::default(),
        })
    }

    fn trees(&self, remote: LandingTrees) -> LandingTrees {
        remote.within(self.dir.clone(), self.held.clone(), self.pairs.clone())
    }

    /// Fetch only the commits not held, and drop only what the change makes stale.
    async fn update(
        &mut self,
        url: &str,
        main: &str,
        commits: Vec<String>,
        auth: history::GitRead<'_>,
    ) -> Result<()> {
        let missing: Vec<_> = commits
            .iter()
            .filter(|sha| !self.held.contains(*sha))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            let have: Vec<_> = self.commits.iter().map(String::as_str).collect();
            history::fetch_into(self.dir.path(), url, &missing, &have, auth).await?;
            self.fetches += 1;
            self.held.extend(missing.into_iter().map(str::to_owned));
        }
        if self.main == main {
            self.histories.retain(|head, _| commits.contains(head));
        } else {
            self.histories.clear();
            self.kept = Arc::default();
            self.pairs = Arc::default();
            self.walked = Walked::default();
            self.main = main.to_owned();
        }
        self.commits = commits;
        Ok(())
    }

    /// Rank every open branch, including those awaiting review. Otherwise a
    /// later receipt for a winning sibling could displace an existing prefix.
    async fn mark_stack(
        &mut self,
        list: &mut [Candidate],
        open: &[crate::forge::OpenPrHead],
        order: &Preference,
    ) -> Result<()> {
        for c in open {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.histories.entry(c.head.clone())
            {
                let out = history::run(
                    self.dir.path(),
                    &[
                        "rev-list",
                        "--topo-order",
                        &c.head,
                        "--not",
                        &self.main,
                        "--",
                    ],
                    None,
                )
                .await?;
                if !out.status.success() {
                    return Err(Error::Invalid("cannot read queue ancestry".into()));
                }
                let text = String::from_utf8(out.stdout)
                    .map_err(|_| Error::Invalid("invalid queue ancestry".into()))?;
                entry.insert(text.lines().map(str::to_owned).collect());
            }
        }
        let ranks = stack::ranks(open, &self.histories, order)?;
        for c in list {
            // At the same commit the preferred PR (then lower number) wins.
            // A descendant needs only one copy of that commit in its prefix.
            c.predecessors = open
                .iter()
                .filter(|p| {
                    let rank = &ranks[&p.number];
                    rank.position < ranks[&c.pr].position
                        && stack::blocks(p, &c.head, &self.histories, rank)
                })
                .map(|p| p.head.clone())
                .collect();
        }
        Ok(())
    }
}
