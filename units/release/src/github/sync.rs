//! Bringing GitHub's `main` up to the forge's (hgl-ai#4350; the design on hgl-ai#4341,
//! section 2): one commit with the forge's tree and both as its parents, pushed only
//! forward and only from where GitHub's `main` was seen. No repository is made, and none
//! changes its visibility.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, bail};

use super::{Client, Session, Step};
use crate::sources::{At, Extra, Foreign, wrong_by};

/// The first commit of GitHub's `main` that is not an earlier sync commit. `extra` is all
/// that the forge's `main` lacks, the oldest first. A sync commit has the tree of its second
/// parent, which the forge's `main` holds, so it adds nothing.
pub fn foreign(extra: &[Extra]) -> Option<Foreign> {
    let lacking: BTreeSet<&str> = extra.iter().map(|e| e.commit.as_str()).collect();
    let is_sync = |e: &&Extra| {
        let second = e.second.as_ref();
        second.is_some_and(|(at, tree)| *tree == e.tree && !lacking.contains(at.as_str()))
    };
    extra.iter().find(|e| !is_sync(e)).map(|e| Foreign {
        commit: e.commit.clone(),
        at: e.at,
    })
}

fn message(main: &str) -> String {
    format!(
        "Sync from the forge\n\nBrings main up to {main}, the second parent, and has its tree.\n"
    )
}

impl Session<'_> {
    async fn main_at(&self) -> Result<String> {
        let main = self.at("heads/main").await?;
        // One that is not there is not made: its repository was not set up for this.
        main.ok_or_else(|| {
            let why = format!(
                "GitHub's {} has no main, and the unit makes none",
                self.repo
            );
            wrong_by("no_main", None, why)
        })
    }

    /// GitHub's `main`, at `at`, has to have the tree that the copy has under the forge's
    /// `main`. Trying again does not mend one that has not, unless it is the merge of a later
    /// commit than that `main`: then another sync brought it there, and the forge has to be
    /// looked at again.
    async fn same_tree(&self, at: &str, main: &str) -> Result<()> {
        let held = self.get(&["git", "commits", at], &[]).await?;
        let held = held.context("GitHub does not have the commit of its main")?;
        let ours = self.client.git.tree(&self.repo, main).await?;
        if held["tree"]["sha"] == ours.as_str() {
            return Ok(());
        }
        let why = format!(
            "GitHub's main of {} is at {at}, and its tree is not that of the forge's {main}",
            self.repo
        );
        if let Some(second) = super::parents(&held).get(1)
            && second != main
            && self.behind(second, main).await?
        {
            bail!(
                "{why}: it brings in {second}, which follows that, so the forge is looked at again"
            );
        }
        let why = format!("{why}: a sync went wrong, or somebody pushed there");
        Err(wrong_by("other_tree", Some(at), why))
    }
}

impl Client {
    /// See [`crate::sources::Github::is_synced`].
    pub(super) async fn synced(&self, repo: &str, main: &str) -> Result<bool> {
        let read = self.step(repo, Step::Read).await?;
        let there = read.main_at().await?;
        if !At::Range.of(read.behind(&there, main).await)? {
            return Ok(false);
        }
        if there != main {
            At::Tree.of(read.same_tree(&there, main).await)?;
        }
        Ok(true)
    }

    pub(super) async fn sync(&self, repo: &str, main: &str, by: &str) -> Result<String> {
        let sync = self.step(repo, Step::Sync).await?;
        let git = &self.git;
        // Before anything is fetched: a repository without a `main` stops here.
        sync.main_at().await?;
        let seen = git.fetch(repo, &sync.remote().await?).await?;
        // Synced since the caller looked, maybe to a later one. That is no commit of its
        // own, and its tree must not go back.
        if git.beyond(repo, main, &seen).await?.is_empty() {
            return Ok(seen);
        }
        if let Some(foreign) = foreign(&git.beyond(repo, &seen, main).await?) {
            return Err(foreign.into());
        }
        let commit = git.join(repo, &seen, main, by, &message(main)).await;
        let commit = At::Push.of(commit)?;
        At::Push.of(sync.put("heads/main", &commit, Some(&seen)).await)?;
        // Also where there is none now: it took the push.
        let there = sync.main_at().await.context(At::After)?;
        At::After.of(sync.same_tree(&there, main).await)?;
        Ok(there)
    }

    pub(super) async fn take(&self, repo: &str) -> Result<String> {
        let read = self.step(repo, Step::Read).await?;
        read.main_at().await?;
        let remote = At::Fetch.of(read.remote().await)?;
        At::Fetch.of(self.git.fetch(repo, &remote).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extra(commit: &str, tree: &str, second: Option<(&str, &str)>) -> Extra {
        Extra {
            commit: commit.into(),
            tree: tree.into(),
            at: chrono::DateTime::UNIX_EPOCH,
            second: second.map(|(at, tree)| (at.into(), tree.into())),
        }
    }

    #[test]
    fn only_a_commit_that_adds_nothing_is_a_sync_commit() {
        let first = |extra: &[Extra]| foreign(extra).map(|f| f.commit);
        let s1 = extra("s1", "t1", Some(("m1", "t1")));
        let s2 = extra("s2", "t2", Some(("m2", "t2")));
        assert_eq!(first(&[]), None);
        assert_eq!(first(&[s1.clone(), s2.clone()]), None);
        // An ordinary commit; a merge that changes something; and one whose second parent
        // the forge lacks too, which is then the first that is named.
        let own = extra("own", "t9", None);
        let changed = extra("changed", "t9", Some(("m1", "t1")));
        let of_own = extra("of-own", "t9", Some(("own", "t9")));
        assert_eq!(first(&[s1.clone(), changed, s2]).unwrap(), "changed");
        assert_eq!(first(&[s1, own, of_own.clone()]).unwrap(), "own");
        assert_eq!(first(std::slice::from_ref(&of_own)), None);
        assert_eq!(
            first(&[extra("own", "t9", Some(("m1", "t9"))), of_own]).unwrap(),
            "of-own"
        );
    }
}
