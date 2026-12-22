//! Stage the exact merge on the mirror. Move main with a one-use mark.
//! A crash or ambiguous reply is settled only after fencing any delayed push.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{clock::Time, hub};
use serde::{Deserialize, Serialize};

use crate::{
    git::{CommitIdentity, GitEndpoint, GitWorkspace, full_head},
    standing::{Status, blocked, ends},
};

pub const MARK: &str = "refs/lander/mark";
pub const MAIN: &str = "refs/heads/main";

pub struct Remotes {
    pub ws: GitWorkspace,
    pub forge: GitEndpoint,
    pub mirror: GitEndpoint,
    #[cfg(feature = "integration")]
    receiver: Option<Simulation>,
}

/// One PR in a disposable repository. The fixture supplies the source
/// binding and the visit that earned the evidence. Neither is inferred
/// from the current pull ref or added to the shared contracts (#2962).
#[cfg(feature = "integration")]
struct Simulation {
    primary: std::sync::Arc<GitWorkspace>,
    prs: Vec<u64>,
    visit: String,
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
            #[cfg(feature = "integration")]
            receiver: None,
        })
    }

    #[cfg(feature = "integration")]
    pub const TEST_SOURCE: &str = "refs/heads/author";
    #[cfg(feature = "integration")]
    pub const TEST_VISIT: &str = "refs/test/visit";

    /// Played forge. Keep the original visit across restart, even if
    /// the source has since returned to its previous SHA.
    #[cfg(feature = "integration")]
    pub async fn simulated(
        primary: std::sync::Arc<GitWorkspace>,
        mirror: GitEndpoint,
        pr: u64,
        visit: String,
    ) -> Result<Self> {
        ensure!(pr > 0 && full_head(&visit), "invalid simulated binding");
        let forge = GitEndpoint::unauthenticated(primary.path().to_str().context("primary path")?);
        let mut remotes = Self::new(forge, mirror).await?;
        remotes.receiver = Some(Simulation {
            primary,
            prs: vec![pr],
            visit,
        });
        Ok(remotes)
    }

    /// The played forge can take this pull request too. The one visit it
    /// guards belongs to the first.
    #[cfg(feature = "integration")]
    pub fn also_simulates(&mut self, pr: u64) {
        self.receiver.as_mut().expect("simulation").prs.push(pr);
    }

    /// The empty tree is independent of any repository contents. Each mark
    /// descends from the previous one, so the chain identifies the primary
    /// without naming a host or path. Use a distinct nonce even on retries
    /// with the same parent.
    async fn next_mark(&self, previous: &str) -> Result<String> {
        let tree = self.ws.run_checked(&["mktree"], None, Some(b"")).await?;
        let parents: &[&str] = if previous.is_empty() {
            &[]
        } else {
            &[previous]
        };
        self.ws
            .commit_tree(
                tree.trim(),
                parents,
                &format!("lander {} after {previous}", hub::new_id()),
                &lander_identity(),
                Time::UNIX_EPOCH,
            )
            .await
    }

    async fn current_mark(&self) -> Result<Option<String>> {
        self.ws
            .fetch_ref_history(&self.forge, MARK, "refs/hgl/mark")
            .await
    }

    /// The first Git action on startup or takeover. Losing the CAS means
    /// the caller must stop and reacquire before attempting any recovery.
    pub async fn advance_mark(&self) -> Result<String> {
        let previous = self.current_mark().await?.unwrap_or_default();
        self.advance_from(&previous).await
    }

    async fn advance_from(&self, previous: &str) -> Result<String> {
        let next = self.next_mark(previous).await?;
        self.ws
            .push_ref(&self.forge, &next, MARK, Some(previous))
            .await?;
        Ok(next)
    }

    /// The primary that took `mark` still holds it or a later mark. Check
    /// this before any recovery ref operation. Another primary, even with
    /// the same base, head and PR, leaves the attempt pending.
    pub async fn bound(&self, mark: &str) -> Result<String> {
        ensure!(full_head(mark), "invalid mark");
        let current = self
            .current_mark()
            .await?
            .context("attempt is not bound to this primary")?;
        ensure!(
            current == mark || self.ws.is_ancestor(mark, &current).await?,
            "attempt is not bound to this primary"
        );
        Ok(current)
    }

    pub async fn stage(&self, pr: u64, main: &str, head: &str, now: Time) -> Result<Staged> {
        ensure!(
            pr > 0 && full_head(main) && full_head(head),
            "invalid target"
        );
        if head == main {
            return Err(blocked("already on main"));
        }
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
        if self.ws.is_ancestor(head, main).await? {
            return Err(blocked("already on main"));
        }
        let Some(tree) = self.ws.merge_tree(main, head).await? else {
            let why = "the head conflicts with main";
            return Err(ends(Status::Fails, "blocked", "CONFLICT", why));
        };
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

    #[cfg(feature = "integration")]
    pub async fn push_ref_fenced(&self, staged: &Staged, expected_mark: &str) -> Result<String> {
        self.accept(staged, expected_mark, async || Ok(())).await
    }

    // #2962. Never create a recovery obligation for an endpoint that
    // cannot compare the PR head as part of accepting main and the mark.
    pub(crate) fn receiver(&self, pr: u64) -> Result<(&GitWorkspace, &str)> {
        ensure!(pr > 0, "invalid PR");
        #[cfg(feature = "integration")]
        if let Some(sim) = &self.receiver {
            ensure!(
                self.forge.url == sim.primary.path().to_str().context("primary path")?
                    && sim.prs.contains(&pr),
                "wrong receiver"
            );
            return Ok((&sim.primary, &sim.visit));
        }
        anyhow::bail!("forge lacks atomic PR head verification")
    }

    /// Whether the forge can accept a landing at all (#2962).
    pub fn accepts(&self) -> bool {
        self.primary_id().is_ok()
    }

    /// The authoritative primary's own identity, which a copy of its refs
    /// does not share. Only the receiver can supply it (#2962).
    /// Every recovery read and write uses `forge`, so bind the identity to
    /// that endpoint rather than only to the simulator.
    pub(crate) fn primary_id(&self) -> Result<&str> {
        #[cfg(feature = "integration")]
        if let Some(sim) = &self.receiver {
            ensure!(
                self.forge.url == sim.primary.path().to_str().context("primary path")?,
                "endpoint is not bound to this primary"
            );
            return Ok(sim.primary.repository_id());
        }
        anyhow::bail!("forge lacks atomic PR head verification")
    }

    /// A normal push omits an unchanged PR ref. Until the forge can check
    /// the authoritative head in the acceptance transaction, refuse live
    /// moves. A lost response still requires recovery, never a resend.
    pub(crate) async fn accept(
        &self,
        staged: &Staged,
        expected_mark: &str,
        fence: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<String> {
        #[cfg(not(feature = "integration"))]
        {
            let _ = (staged, expected_mark, fence);
            anyhow::bail!("forge lacks atomic PR head verification");
        }
        #[cfg(feature = "integration")]
        {
            let (primary, visit) = self.receiver(staged.pr)?;
            ensure!(
                full_head(expected_mark)
                    && full_head(&staged.merge)
                    && full_head(&staged.main)
                    && full_head(&staged.head)
                    && staged.pr > 0,
                "invalid attempt"
            );
            self.verify_merge(staged).await?;
            ensure!(
                self.current_mark().await?.as_deref() == Some(expected_mark),
                "mark moved"
            );
            let next = self.next_mark(expected_mark).await?;
            let pull = pull_ref(staged.pr);
            ensure!(
                self.ws.remote_ref(&self.forge, &pull).await?.as_ref() == Some(&staged.head),
                "head moved"
            );
            // Transfer objects without changing any refs. The receiver
            // verifies the source, visit and pull ref without writing them.
            let source = self.ws.path().to_str().context("workspace path")?;
            primary
                .run_checked(
                    &[
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        "--no-write-fetch-head",
                        "--",
                        source,
                        &staged.merge,
                        &next,
                    ],
                    None,
                    None,
                )
                .await?;
            let transaction = format!(
                "verify {pull} {head}\nverify {branch} {head}\nverify {guard} {visit}\n\
                 update {MAIN} {merge} {base}\nupdate {MARK} {next} {expected_mark}\n",
                head = staged.head,
                branch = Self::TEST_SOURCE,
                guard = Self::TEST_VISIT,
                merge = staged.merge,
                base = staged.main
            );
            fence().await?;
            primary
                .run_checked(
                    &["update-ref", "--no-deref", "--stdin"],
                    None,
                    Some(transaction.as_bytes()),
                )
                .await?;
            Ok(next)
        }
    }

    /// A positive answer may be an ancestor: the owner may already have
    /// advanced main. No mirror or hub read can settle a primary move.
    /// `primary` is the saved identity: this mutating entry point checks
    /// it itself, before any ref operation, as the journal does.
    pub async fn resume(
        &self,
        staged: &Staged,
        mark: &str,
        primary: &str,
    ) -> Result<(String, bool)> {
        ensure!(
            self.primary_id()? == primary,
            "attempt is not bound to this primary"
        );
        let current = self.bound(mark).await?;
        let new_mark = self.advance_from(&current).await?;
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
        ensure!(full_head(merge), "invalid merge commit");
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
        ensure!(full_head(&staged.merge), "invalid staged merge");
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
