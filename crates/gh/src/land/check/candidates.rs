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
    git: BTreeMap<String, (Vec<String>, Arc<tempfile::TempDir>)>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Candidate {
    pub pr: u64,
    pub head: String,
    pub seq: u64,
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
    pub(crate) fn stream(&self) -> &str {
        &self.stream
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
            Some((cached, dir)) if *cached == commits => dir.clone(),
            _ => {
                let auth = crate::forge::fetch_auth(forge.git_read_token(), s, repo)?;
                let ids: Vec<_> = commits.iter().map(String::as_str).collect();
                let dir = Arc::new(history::fetch_commits_as(&url, &ids, auth.git_read()).await?);
                self.git.insert(repo.to_owned(), (commits, dir.clone()));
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
                    author,
                });
            }
        }
        list.sort_by_key(|c| c.seq);
        Ok(list)
    }
}
