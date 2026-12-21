//! Stage the exact merge on the mirror. Move main with a one-use mark.
//! A crash or ambiguous reply is settled only after fencing any delayed push.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{clock::Time, hub};
use serde::{Deserialize, Serialize};

use crate::git::{CommitIdentity, GitEndpoint, GitWorkspace};

pub const MARK: &str = "refs/lander/mark";
pub const MAIN: &str = "refs/heads/main";

pub struct Remotes {
    pub ws: GitWorkspace,
    pub forge: GitEndpoint,
    pub mirror: GitEndpoint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    pub pr: u64,
    pub main: String,
    pub head: String,
    pub tree: String,
    pub merge: String,
}

/// The staged merge of pull request `number` on the second host (FORGE-15).
pub(crate) fn landing_ref(number: u64) -> String {
    format!("refs/landing/{number}")
}

/// The merge commit's author and committer.
fn lander_identity() -> CommitIdentity {
    CommitIdentity {
        name: "hgl-ai lander".into(),
        email: "lander@hgl-ai.invalid".into(),
    }
}
pub(crate) fn pull_ref(number: u64) -> String {
    format!("refs/pull/{number}/head")
}

impl Remotes {
    pub async fn new(forge: GitEndpoint, mirror: GitEndpoint) -> Result<Self> {
        ensure!(forge.url != mirror.url, "landing requires a second host");
        Ok(Self {
            ws: GitWorkspace::for_landing().await?,
            forge,
            mirror,
        })
    }

    /// The empty tree and previous mark are independent of any repository
    /// contents. Use a distinct nonce even on retries with the same parent.
    async fn next_mark(&self, previous: &str) -> Result<String> {
        let tree = self.ws.run_checked(&["mktree"], None, Some(b"")).await?;
        self.ws
            .commit_tree(
                tree.trim(),
                &[],
                &format!("lander {} after {previous}", hub::new_id()),
                &lander_identity(),
                Time::UNIX_EPOCH,
            )
            .await
    }

    /// The first Git action on startup or takeover. Losing the CAS means
    /// the caller must stop and reacquire before attempting any recovery.
    pub async fn advance_mark(&self) -> Result<String> {
        let previous = self
            .ws
            .remote_ref(&self.forge, MARK)
            .await?
            .unwrap_or_default();
        let next = self.next_mark(&previous).await?;
        self.ws
            .push_ref(&self.forge, &next, MARK, Some(&previous))
            .await?;
        Ok(next)
    }

    pub async fn stage(&self, pr: u64, main: &str, head: &str, now: Time) -> Result<Staged> {
        ensure!(
            pr > 0 && hub::is_head(main) && hub::is_head(head) && head != main,
            "invalid target"
        );
        let at_main = self
            .ws
            .fetch_ref_history(&self.forge, MAIN, "refs/hgl/main")
            .await?;
        let at_head = self
            .ws
            .fetch_ref_history(&self.forge, &pull_ref(pr), "refs/hgl/head")
            .await?;
        ensure!(
            at_main.as_deref() == Some(main) && at_head.as_deref() == Some(head),
            "head or main moved"
        );
        ensure!(!self.ws.is_ancestor(head, main).await?, "already on main");
        let tree = self
            .ws
            .merge_tree(main, head)
            .await?
            .context("the head conflicts with main")?;
        let staged_ref = landing_ref(pr);
        let staged = self
            .ws
            .fetch_ref_history(&self.mirror, &staged_ref, "refs/hgl/staged")
            .await?;
        let merge = match &staged {
            Some(m) if self.matches_merge(m, main, head, &tree).await? => m.clone(),
            _ => {
                let message = format!("Merge pull request #{pr}\n\nHead: {head}\nBase: {main}\n");
                let merge = self
                    .ws
                    .commit_tree(&tree, &[main, head], &message, &lander_identity(), now)
                    .await?;
                self.ws
                    .push_ref(
                        &self.mirror,
                        &merge,
                        &staged_ref,
                        Some(staged.as_deref().unwrap_or("")),
                    )
                    .await?;
                merge
            }
        };
        ensure!(
            self.ws
                .remote_ref(&self.mirror, &staged_ref)
                .await?
                .as_ref()
                == Some(&merge),
            "mirror did not take staged merge"
        );
        Ok(Staged {
            pr,
            main: main.to_owned(),
            head: head.to_owned(),
            tree,
            merge,
        })
    }

    /// Called once for a persisted attempt. Never send again on a lost
    /// response, even if the remote still shows the old main.
    pub async fn push_ref_fenced(&self, staged: &Staged, expected_mark: &str) -> Result<String> {
        ensure!(
            hub::is_head(expected_mark)
                && hub::is_head(&staged.merge)
                && hub::is_head(&staged.main)
                && hub::is_head(&staged.head)
                && staged.pr > 0,
            "invalid attempt"
        );
        self.verify_merge(staged).await?;
        let next = self.next_mark(expected_mark).await?;
        let target_lease = format!("--force-with-lease={MAIN}:{}", staged.main);
        let epoch_lease = format!("--force-with-lease={MARK}:{expected_mark}");
        let target_refspec = format!("{}:{MAIN}", staged.merge);
        let epoch_refspec = format!("{next}:{MARK}");
        ensure!(
            self.ws
                .remote_ref(&self.forge, &pull_ref(staged.pr))
                .await?
                .as_ref()
                == Some(&staged.head),
            "head moved"
        );
        self.ws
            .run_checked(
                &[
                    "push",
                    "--quiet",
                    "--atomic",
                    &target_lease,
                    &epoch_lease,
                    "--",
                    &self.forge.url,
                    &target_refspec,
                    &epoch_refspec,
                ],
                Some(&self.forge),
                None,
            )
            .await?;
        Ok(next)
    }

    /// A positive answer may be an ancestor: the owner may already have
    /// advanced main. No mirror or hub read can settle a primary move.
    pub async fn resume(&self, staged: &Staged) -> Result<(String, bool)> {
        let new_mark = self.advance_mark().await?;
        let landed = self.on_primary(staged).await?;
        if landed {
            self.advance_mirror(&staged.merge).await?;
        }
        Ok((new_mark, landed))
    }

    pub(crate) async fn matches_merge(
        &self,
        merge: &str,
        main: &str,
        head: &str,
        tree: &str,
    ) -> Result<bool> {
        ensure!(hub::is_head(merge), "invalid merge commit");
        Ok(self.ws.parents_of(merge).await? == [main, head]
            && self.ws.tree_of(merge).await? == tree)
    }

    async fn verify_merge(&self, staged: &Staged) -> Result<()> {
        ensure!(
            self.matches_merge(&staged.merge, &staged.main, &staged.head, &staged.tree)
                .await?,
            "staged merge changed"
        );
        Ok(())
    }

    pub(crate) async fn on_primary(&self, staged: &Staged) -> Result<bool> {
        let main = self
            .ws
            .fetch_ref_history(&self.forge, MAIN, "refs/hgl/main")
            .await?
            .context("main is absent")?;
        ensure!(hub::is_head(&staged.merge), "invalid staged merge");
        if !self.ws.is_ancestor(&staged.merge, &main).await? {
            return Ok(false);
        }
        self.verify_merge(staged).await?;
        Ok(true)
    }

    async fn advance_mirror(&self, merge: &str) -> Result<()> {
        let shown = self
            .ws
            .fetch_ref_history(&self.mirror, MAIN, "refs/hgl/mirror")
            .await?;
        let old = match &shown {
            Some(m) if m == merge || self.ws.is_ancestor(merge, m).await? => return Ok(()),
            Some(m) if self.ws.is_ancestor(m, merge).await? => m,
            Some(_) => anyhow::bail!("second host diverged from main"),
            None => "",
        };
        self.ws
            .push_ref(&self.mirror, merge, MAIN, Some(old))
            .await?;
        let observed = self
            .ws
            .fetch_ref_history(&self.mirror, MAIN, "refs/hgl/mirror")
            .await?
            .context("mirror main is absent")?;
        ensure!(
            self.ws.is_ancestor(merge, &observed).await?,
            "mirror did not take main"
        );
        Ok(())
    }
}
