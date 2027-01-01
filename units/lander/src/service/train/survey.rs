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

    /// Ask about `pulls`, each with its task, at the same time. The evidence is
    /// selected once for the whole `line` that is still to be judged: later groups
    /// then read only what the issues that they close add.
    pub(in crate::service) async fn read(
        &mut self,
        lander: &Lander,
        lane: &Lane,
        s: &Settings,
        pulls: impl Iterator<Item = (u64, u64)>,
        line: impl Iterator<Item = (u64, u64)>,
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
        let group: Vec<_> = pulls.collect();
        let pulls: BTreeSet<_> = group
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
        let risks = &self.risks;
        let subjects = |(pr, issue)| {
            let issues = risks
                .get(&pr)
                .map(|doc| risk::subjects(doc.as_ref(), &full, pr).0);
            (pr, issue, issues.unwrap_or_default())
        };
        let mut history = lander.history.lock().await;
        history.configure(&s.figures);
        let (group, line) = (group.into_iter().map(subjects), line.map(subjects));
        history
            .select_changes(&mut self.selected, &lane.repo, group, line)
            .await;
        Ok(())
    }
}
