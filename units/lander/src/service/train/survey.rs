//! Only the speculative judgement shares these reads. Settlement, dispatch
//! and the journal's proof before a push still use the live peers.
use super::*;
use crate::{journal::Survey, landing::MARK};

impl Survey {
    pub(in crate::service) async fn start(
        lander: &Lander,
        lane: &mut Lane,
        pulls: impl Iterator<Item = u64>,
    ) -> Result<Self> {
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let mut scan = Self::default();
        let names: Vec<_> = pulls.map(pull_ref).collect();
        // Bound the argument vector even with a long backlog.
        for chunk in names.chunks(1024) {
            let mut args = vec!["ls-remote", "--", &remote.forge.url, MAIN, MARK];
            args.extend(chunk.iter().map(String::as_str));
            let out = remote
                .ws
                .run_checked(&args, Some(&remote.forge), None)
                .await?;
            for row in out.lines() {
                let (id, name) = row.split_once('\t').context("invalid forge refs")?;
                ensure!(full_head(id), "invalid forge ref");
                if let Some(old) = scan.refs.insert(name.into(), id.into()) {
                    ensure!(old == id, "forge refs moved during formation");
                }
            }
        }
        Box::pin(
            lane.mains
                .read(lander.hub.as_ref(), &lane.repo, &lander.mended),
        )
        .await?;
        Ok(scan)
    }

    /// Read the evidence that these changes need. Ask for the whole look at once: a page
    /// can have facts of many changes, and is read again for each later call.
    #[inline(never)]
    pub(in crate::service) fn select<'f>(
        &'f mut self,
        lander: &'f Lander,
        repo: &'f str,
        changes: impl Iterator<Item = (u64, u64, risk::Issues)> + Send + 'f,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.select_inner(lander, repo, changes))
    }

    async fn select_inner(
        &mut self,
        lander: &Lander,
        repo: &str,
        changes: impl Iterator<Item = (u64, u64, risk::Issues)>,
    ) -> Result<()> {
        let known = std::mem::take(&mut self.selected);
        let mut history = lander.evidence.read();
        self.selected = history.select_changes(known, repo, changes).await;
        Ok(())
    }

    #[inline(never)]
    pub(in crate::service) fn read<'f>(
        &'f mut self,
        lander: &'f Lander,
        lane: &'f Lane,
        s: &'f Settings,
        pulls: impl Iterator<Item = (u64, u64)> + Send + 'f,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.read_inner(lander, lane, s, pulls))
    }

    async fn read_inner(
        &mut self,
        lander: &Lander,
        lane: &Lane,
        s: &Settings,
        pulls: impl Iterator<Item = (u64, u64)>,
    ) -> Result<()> {
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let full = s.full(&lane.repo);
        let read = async |pr| {
            let key = risk::key(&lane.repo, pr)?;
            let doc = lander.hub.doc_get(&key).await?;
            let (_, own) = risk::subjects(doc.as_ref(), &full, pr);
            let named: Vec<_> = own.into_iter().collect();
            let answer = remote
                .ask(Some((pr, &named)))
                .await
                .map_err(|e| format!("{e:#}"));
            Ok::<_, anyhow::Error>((pr, doc, answer))
        };
        let changes: Vec<_> = pulls.collect();
        let pulls: BTreeSet<_> = changes
            .iter()
            .map(|&(pr, _)| pr)
            .filter(|pr| !self.answers.contains_key(pr))
            .collect();
        let replies = crate::git::preview(join_all(pulls.into_iter().map(read))).await;
        for reply in replies {
            let (pr, doc, answer) = reply?;
            self.risks.insert(pr, doc);
            self.answers.insert(pr, answer);
        }
        let subjects = changes.into_iter().map(|(pr, issue)| {
            let (issues, _) = risk::subjects(self.risks[&pr].as_ref(), &full, pr);
            (pr, issue, issues)
        });
        let subjects: Vec<_> = subjects.collect();
        self.select(lander, &lane.repo, subjects.into_iter()).await
    }
}
