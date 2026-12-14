//! The coordinator uses the same facts and judgement as land check. Cache only
//! immutable commits and retained notes. Re-evaluate seat roles and holds each look.
use std::sync::Arc;

use hgl_ai_proto::Kind;

use super::*;

#[derive(Default)]
pub struct Candidates {
    /// All open PRs at the last read, including those without a clean review.
    pub(crate) open: BTreeSet<u64>,
    stream: String,
    through: u64,
    notes: Vec<StreamNote>,
    git: BTreeMap<String, Checkout>,
}

struct Checkout {
    main: String,
    commits: Vec<String>,
    dir: Arc<tempfile::TempDir>,
    histories: BTreeMap<String, BTreeSet<String>>,
    landing_trees: BTreeMap<String, Option<String>>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Candidate {
    pub pr: u64,
    pub head: String,
    pub seq: u64,
    /// A duplicate receipt after upgrade must not hide a legacy return.
    pub earlier_clean: Vec<u64>,
    pub skip: bool,
    pub predecessors: BTreeSet<String>,
    author: Option<Seat>,
    branch: String,
}

impl Candidate {
    /// A carried review can precede a Ready on the merge head.
    pub(crate) async fn author(&self, bus: &Bus, repo: &str) -> Result<Option<Seat>> {
        if let Some(author) = &self.author {
            return Ok(Some(author.clone()));
        }
        let trees = bus.trees_strict().await?;
        let task = crate::state::pr_task(&trees, repo, &self.branch, self.pr);
        Ok(
            crate::state::current_seats(&trees, repo, &self.branch, task, &[], &[])
                .into_iter()
                .next(),
        )
    }
}

impl Candidates {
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
            forge,
            s,
            bus,
            repo,
            rules,
            main: Ok(main.into()),
            git: Ok(dir),
            trees: LandingTrees::for_repo(s, repo, forge.git_read_token()),
            evidence: &evidence,
        };
        let mut reasons = BTreeMap::new();
        for (pr, head) in heads {
            let pull = forge.land_pull(repo, *pr).await?;
            let facts =
                Box::pin(gather.facts(*pr, Some(head.clone()), Ok(pull), FactsScope::Ahead))
                    .await?;
            let (items, receipt) = decision(&facts, &shared);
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
                "waiting to join"
            };
            reasons.insert(*pr, reason);
        }
        Ok(reasons)
    }

    pub(crate) fn stream(&self) -> &str {
        &self.stream
    }

    /// An ejected PR must pass on its own. The candidate checkout already
    /// contains these pins and is invalidated whenever main or a head moves.
    pub(crate) async fn landing_tree(&mut self, repo: &str, head: &str) -> Result<Option<String>> {
        let git = self.git.get_mut(repo).expect("cached checkout");
        if let Some(tree) = git.landing_trees.get(head) {
            return Ok(tree.clone());
        }
        let tree = match history::merge_tree(git.dir.path(), &git.main, head).await? {
            history::Prediction::Clean(tree) => Some(tree),
            _ => None,
        };
        git.landing_trees.insert(head.to_owned(), tree.clone());
        Ok(tree)
    }

    async fn refresh(&mut self, bus: &Bus, s: &Settings) -> Result<()> {
        let (stream, first, last) = bus.notes_window().await?;
        if self.stream != stream {
            self.notes.clear();
            self.through = 0;
            self.stream = stream;
        }
        self.notes.retain(|n| n.seq >= first);
        let mut seats = vec![s.controller.clone()];
        if s.coord_seat != s.controller && !s.coord_seat.is_reserved() {
            seats.push(s.coord_seat.clone());
        }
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
    ) -> Result<Vec<Candidate>> {
        self.refresh(bus, s).await?;
        let hosts = bus.hosts().await?;
        let seats = Seats::from_hosts(&hosts);
        let key = repo_key(repo);
        let mut evidence = evidence(self.notes.iter().cloned(), &s.owner, &s.controller, &seats);
        evidence.retain(|(r, _), e| r == &key && e.reviews.iter().any(|r| r.clean));
        self.open.clear();
        if evidence.is_empty() {
            self.git.remove(repo);
            return Ok(Vec::new());
        }
        let mut open = forge.open_pr_heads(repo).await?;
        self.open.extend(open.iter().map(|p| p.number));
        let tips: BTreeSet<_> = open.iter().map(|p| p.head.clone()).collect();
        open.retain(|p| evidence.contains_key(&(key.clone(), p.number)));
        if open.is_empty() {
            self.git.remove(repo);
            return Ok(Vec::new());
        }
        let mut commits = vec![main.to_owned()];
        commits.extend(open.iter().map(|o| o.head.clone()));
        commits.sort_unstable();
        commits.dedup();
        let url = s.clone_url_for(repo);
        let git = match self.git.get(repo) {
            Some(cached) if cached.main == main && cached.commits == commits => cached.dir.clone(),
            _ => {
                let auth = crate::forge::fetch_auth(forge.git_read_token(), s, repo)?;
                let ids: Vec<_> = commits.iter().map(String::as_str).collect();
                let dir = Arc::new(history::fetch_commits_as(&url, &ids, auth.git_read()).await?);
                self.git.insert(
                    repo.to_owned(),
                    Checkout {
                        main: main.to_owned(),
                        commits,
                        dir: dir.clone(),
                        histories: BTreeMap::new(),
                        landing_trees: BTreeMap::new(),
                    },
                );
                dir
            }
        };
        let rules = s.gate_rules(repo);
        let shared = shared_facts(bus, s, repo, &rules, &hosts, Vec::new()).await?;
        let gather = Gather {
            forge,
            s,
            bus,
            repo,
            main: Ok(main.into()),
            git: Ok(git.path()),
            trees: LandingTrees::for_repo(s, repo, forge.git_read_token()),
            evidence: &evidence,
            rules,
        };
        let mut list = Vec::new();
        for p in open {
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
            if let Some(seq) = ahead_sequence(&facts, &shared) {
                let reviews = &facts.evidence.reviews;
                let selected = reviews
                    .iter()
                    .find(|r| r.seq == seq)
                    .expect("selected receipt");
                let earlier_clean = reviews
                    .iter()
                    .filter(|r| {
                        r.seq < seq
                            && r.clean
                            && r.head == selected.head
                            && r.family == selected.family
                            && r.review_base == selected.review_base
                    })
                    .map(|r| r.seq)
                    .collect();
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
                list.push(Candidate {
                    pr,
                    branch: facts.pull.expect("read pull").branch,
                    head: p.head,
                    seq,
                    earlier_clean,
                    skip: facts.comparison.is_ok_and(|paths| {
                        crate::gate::every_path_matches(&paths, &gather.rules.verdicts_skip_paths)
                    }),
                    predecessors: BTreeSet::new(),
                    author,
                });
            }
        }
        list.sort_by_key(|c| c.pr);
        if list.len() > 1 || (!list.is_empty() && tips.len() > 1) {
            self.git
                .get_mut(repo)
                .expect("cached checkout")
                .mark_stack(&mut list, &tips)
                .await?;
        }
        Ok(list)
    }
}

impl Checkout {
    /// Mark dependencies before the coordinator filters out failed cars.
    async fn mark_stack(&mut self, list: &mut [Candidate], tips: &BTreeSet<String>) -> Result<()> {
        let mut ranks = BTreeMap::new();
        for c in list.iter() {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.histories.entry(c.head.clone())
            {
                let out = history::run(
                    self.dir.path(),
                    &["rev-list", &c.head, "--not", &self.main, "--"],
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
            ranks.insert(c.pr, stack::rank(&self.histories[&c.head], tips, c.pr));
        }
        for i in 0..list.len() {
            let c = &list[i];
            // A strict ancestor is already known before it gets a receipt.
            // Do not let its descendant join ahead of it in the meantime.
            // Another PR at the same commit satisfies the same dependency.
            let ancestors = self.histories[&c.head]
                .intersection(tips)
                .filter(|head| *head != &c.head);
            list[i].predecessors = list
                .iter()
                .filter(|p| {
                    ranks[&p.pr] < ranks[&c.pr]
                        && !self.histories[&c.head].is_disjoint(&self.histories[&p.head])
                })
                .map(|p| &p.head)
                .chain(ancestors)
                .cloned()
                .collect();
        }
        Ok(())
    }
}
