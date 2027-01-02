//! Stage the exact merge on the mirror. Move main with a one-use mark.
//! A crash or ambiguous reply is settled only after fencing any delayed push.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{clock::Time, hub};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use crate::{
    attempt::{Answer, Attempt, By, Mark, Train, question},
    git::{CommitIdentity, GitEndpoint, GitWorkspace, MOST_LIST, Pushed, full_head},
    standing::gone,
};

pub const MARK: &str = "refs/lander/mark";
pub const MAIN: &str = "refs/heads/main";
const PROBE: &str = "refs/lander/probe/";

/// Whether the settings still allow what is about to be written.
pub type Allowed<'a> = dyn Fn() -> Result<()> + Sync + 'a;

pub struct Remotes {
    pub ws: GitWorkspace,
    pub forge: GitEndpoint,
    pub mirror: GitEndpoint,
}

/// The step that brought a head. This is solely for recognising an earlier
/// landing. It cannot be used to dispatch a member on its own.
pub(crate) struct Made {
    pub pr: u64,
    pub base: String,
    pub head: String,
    pub by: By,
    pub train: Vec<u64>,
}

impl Made {
    /// Forge can also report the tip for a prefix member. Keep all PRs
    /// together so the caller never records a second, by-hand landing.
    fn from_train(repo: &str, merge: &str, train: &Train) -> Result<Option<Self>> {
        let Some((base, member)) = train.steps().find(|(_, m)| m.merge == merge) else {
            return Ok(None);
        };
        train.check_repo(repo)?;
        Ok(Some(Self {
            pr: member.pr,
            base: base.into(),
            head: member.head.clone(),
            by: By::Rules,
            train: train.land.members.iter().map(|m| m.pr).collect(),
        }))
    }
}

#[test]
fn a_prior_landing_names_the_whole_train_at_each_merge() -> Result<()> {
    for text in [
        include_str!(
            "../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
        ),
        include_str!("../../../contracts/lander/landing-attempt.v7.examples/ok/units.json"),
    ] {
        let Mark::Train(train) = Mark::read(&format!("lander mark\n\n{text}"))? else {
            panic!("expected a train");
        };
        for (base, member) in train.steps() {
            let made = Made::from_train("demo", &member.merge, &train)?.unwrap();
            assert_eq!(made.pr, member.pr);
            assert_eq!(made.base, base);
            assert_eq!(made.head, member.head);
            assert_eq!(made.train, [12, 14]);
            assert!(Made::from_train("other", &member.merge, &train).is_err());
        }
        assert!(Made::from_train("demo", &train.land.base, &train)?.is_none());
    }
    let one =
        include_str!("../../../contracts/lander/landing-attempt.v9.examples/ok/one-member.json");
    let Mark::Train(one) = Mark::read(&format!("lander mark\n\n{one}"))? else {
        panic!("expected a train");
    };
    let made = Made::from_train("demo", &one.land.tip, &one)?.unwrap();
    assert_eq!((made.pr, made.train), (12, vec![12]));
    assert_eq!(made.base, one.land.base);
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    pub pr: u64,
    pub main: String,
    pub head: String,
    pub tree: String,
    pub merge: String,
}

/// Where the judge can verify a staged merge. Only singles use the mirror's
/// per-PR ref. In a train the member's first parent can differ from live main.
/// An unasked Ready head merges in the local workspace alone, without pushing
/// to the mirror.
#[derive(Clone, Copy)]
pub(crate) enum Stage<'a> {
    Single,
    Member { base: &'a str, merge: &'a str },
    Unasked { merge: &'a str },
}

/// The staged merge of pull request `number` on the second host (FORGE-15).
pub(crate) fn landing_ref(number: u64) -> String {
    format!("refs/landing/{number}")
}

const AHEAD: &str = "refs/landing/ahead/";

/// It moves with each deletion below [AHEAD], and first of all under each new lease. So an
/// earlier holder deletes nothing any more. The receiver takes no other ref with the mark.
const FENCE: &str = "refs/landing/ahead-fence";

/// The staged merge of the asks under a gate, on the forge (hgl-ai#4864). It is no branch,
/// as the forge writes on each issue that a commit pushed to a branch names. Its name has
/// the commit, so it never moves.
pub(crate) fn ahead_ref(base: &str) -> String {
    format!("{AHEAD}{base}")
}

/// The merge commit's author and committer.
pub fn lander_identity() -> CommitIdentity {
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
            ws: GitWorkspace::for_landing(&forge, &mirror).await?,
            forge,
            mirror,
        })
    }

    /// Ask the forge's receiver for its identity and, for a pull request, for
    /// its source branch and the forge's facts about it and `issues`. The
    /// question is a push that the receiver always refuses.
    pub async fn ask(&self, about: Option<(u64, &[u64])>) -> Result<Answer> {
        let name = format!("{PROBE}{}", hub::new_id());
        let object = self.empty_commit("lander question", &[]).await?;
        let options = about.map_or_else(Vec::new, |(pr, issues)| question(pr, issues));
        let moves = [(object.as_str(), name.as_str(), "")];
        let pushed = self.ws.push_together(&self.forge, &moves, &options).await?;
        if pushed.taken {
            self.ws.delete_ref(&self.forge, &name, &object).await?;
            anyhow::bail!("the forge has no receiver that checks a landing");
        }
        match Answer::read(&pushed.receiver, about.map(|(pr, _)| pr)) {
            Err(e) if e.is::<crate::attempt::NoAnswer>() => Err(e.context(pushed.output)),
            result => result,
        }
    }

    /// The identity of the forge's receiver. A copy of the repository or a
    /// restored backup has another.
    pub async fn identity(&self) -> Result<String> {
        Ok(self.ask(None).await?.receiver)
    }

    /// The empty tree is independent of any repository contents.
    async fn empty_commit(&self, message: &str, parents: &[&str]) -> Result<String> {
        let tree = self.ws.run_checked(&["mktree"], None, Some(b"")).await?;
        let (tree, who) = (tree.trim(), lander_identity());
        self.ws
            .commit_tree(tree, parents, message, &who, Time::UNIX_EPOCH)
            .await
    }

    /// The mark commit of an attempt, after the mark `previous`.
    pub async fn mark(&self, previous: &str, attempt: &Attempt) -> Result<String> {
        self.mark_message(previous, &attempt.message()?).await
    }

    pub(crate) async fn mark_message(&self, previous: &str, message: &str) -> Result<String> {
        let parents: &[&str] = if previous.is_empty() {
            &[]
        } else {
            &[previous]
        };
        self.empty_commit(message, parents).await
    }

    pub(crate) async fn required_main(&self) -> Result<String> {
        self.ws
            .fetch_ref_history(&self.forge, MAIN, "refs/hgl/main")
            .await?
            .context("main is absent")
    }

    pub(crate) async fn current_mark(&self) -> Result<Option<String>> {
        self.ws
            .fetch_ref_history(&self.forge, MARK, "refs/hgl/mark")
            .await
    }

    /// The attempts of this lander that the merge can be of, the newest first; none if it
    /// did not make it. v2's lander commits by the same address, so a mark on the forge has
    /// to state the attempt as well. The pull request that Forge names the merge for can be
    /// another one, whose head it brought.
    pub(crate) async fn made(&self, repo: &str, merge: &str) -> Result<Vec<Made>> {
        ensure!(full_head(merge), "invalid merge commit");
        let args = ["show", "-s", "--format=%ce", merge];
        let by = self.ws.run_checked(&args, None, None).await?;
        if by.trim() != lander_identity().email {
            return Ok(Vec::new());
        }
        let parents = self.ws.parents_of(merge).await?;
        let [base, head] = parents.as_slice() else {
            return Ok(Vec::new());
        };
        let Some(mark) = self.current_mark().await? else {
            return Ok(Vec::new());
        };
        let of = format!("--grep={head}");
        let args = ["log", "-z", "--format=%B", "--fixed-strings", &of, &mark];
        let marks = self.ws.run_checked(&args, None, None).await?;
        let mut lands = Vec::new();
        for text in marks.split_terminator('\0') {
            match Mark::read(text)? {
                Mark::Single(attempt) => {
                    if let Some(land) = attempt.land
                        && land.base == *base
                        && land.head == *head
                    {
                        ensure!(land.is_of(repo), "wrong landing repository");
                        lands.push(Made {
                            pr: land.pr,
                            base: land.base,
                            head: land.head,
                            by: land.by,
                            train: Vec::new(),
                        });
                    }
                }
                Mark::Train(train) => {
                    if let Some(made) = Made::from_train(repo, merge, &train)? {
                        let main = self.required_main().await?;
                        self.verify_train(&train, &main).await?;
                        lands.push(made);
                    }
                }
            }
        }
        Ok(lands)
    }

    /// A mark that reached the primary states an atomic landing. A missing
    /// tip or a partial chain cannot be recovered as a successful prefix.
    pub(crate) async fn verify_train(&self, train: &Train, main: &str) -> Result<()> {
        ensure!(
            self.ws.is_ancestor(&train.land.tip, main).await?,
            "train tip missing from primary"
        );
        for (parent, member) in train.steps() {
            let merge = &member.merge;
            let tree = self
                .ws
                .batch_tree(parent, &member.head)
                .await?
                .context("train member conflicts")?;
            let args = [
                "--no-replace-objects",
                "show",
                "-s",
                "--no-notes",
                "--format=%H%x00%P%x00%T%x00%s",
                merge,
                "--",
            ];
            let actual = self.ws.run_checked(&args, None, None).await?;
            let expected = format!(
                "{merge}\0{parent} {}\0{tree}\0Batch: merge #{} at {}\n",
                member.head, member.pr, member.head
            );
            ensure!(actual == expected, "train merge of #{} changed", member.pr);
            if merge == &train.land.tip {
                ensure!(tree == train.land.tree, "wrong train tree");
            }
        }
        Ok(())
    }

    /// The newest of these `main`s that `head` holds and `main` lacks: the
    /// head merged a newer `main` than this one. Call it after [Self::fetch_ends].
    pub(crate) async fn newer_main(
        &self,
        main: &str,
        head: &str,
        known: &BTreeSet<&str>,
    ) -> Result<Option<String>> {
        ensure!(full_head(main) && full_head(head), "not a full commit");
        let range = format!("{main}..{head}");
        let args = ["rev-list", "--topo-order", &range];
        let own = self
            .ws
            .run_checked_limited(&args, "the change's commit list", MOST_LIST)
            .await?;
        let newest = own.lines().find(|commit| known.contains(commit));
        Ok(newest.map(str::to_owned))
    }

    /// The first Git action on startup or takeover: no older push can land
    /// after it. Losing the CAS means the caller must stop and reacquire
    /// before attempting any recovery.
    pub async fn advance_mark(&self) -> Result<String> {
        self.advance_mark_if(&|| Ok(())).await
    }

    /// [Self::advance_mark], where `allowed` is asked last before the push.
    pub(crate) async fn advance_mark_if(&self, allowed: &Allowed<'_>) -> Result<String> {
        let receiver = self.identity().await?;
        let previous = self.current_mark().await?.unwrap_or_default();
        self.advance_from(&receiver, &previous, allowed).await
    }

    pub(crate) async fn advance_from(
        &self,
        receiver: &str,
        previous: &str,
        allowed: &Allowed<'_>,
    ) -> Result<String> {
        let fence = Attempt::new(receiver, &hub::new_id(), None);
        let next = self.mark(previous, &fence).await?;
        allowed()?;
        self.ws
            .push_ref(&self.forge, &next, MARK, Some(previous))
            .await?;
        Ok(next)
    }

    /// Every recovery read and write uses `forge`, so ask that endpoint.
    pub(crate) async fn require(&self, primary: &str) -> Result<()> {
        ensure!(
            self.identity().await? == primary,
            "attempt is not bound to this primary"
        );
        Ok(())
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
        self.fetch_ends(pr, main, head).await?;
        self.stage_fetched(pr, main, head, now).await
    }

    /// Fetch `main` and the pull request's head, which have to be these.
    pub(crate) async fn fetch_ends(&self, pr: u64, main: &str, head: &str) -> Result<()> {
        ensure!(
            pr > 0 && full_head(main) && full_head(head),
            "invalid target"
        );
        if head == main {
            return Err(gone("BLOCKED", "already on main"));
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
        Ok(())
    }

    /// Merge the ends that [Self::fetch_ends] fetched, on the second host.
    pub(crate) async fn stage_fetched(
        &self,
        pr: u64,
        main: &str,
        head: &str,
        now: Time,
    ) -> Result<Staged> {
        if self.ws.is_ancestor(head, main).await? {
            return Err(gone("BLOCKED", "already on main"));
        }
        let Some(tree) = self.ws.merge_tree(main, head).await? else {
            return Err(gone("CONFLICT", "the head conflicts with main"));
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

    /// Merge the ends that [Self::fetch_ends] fetched, in the workspace alone.
    /// Used to judge a Ready head without a land ask; never pushes to the mirror.
    pub(crate) async fn preview_fetched(&self, pr: u64, main: &str, head: &str) -> Result<Staged> {
        if self.ws.is_ancestor(head, main).await? {
            return Err(gone("BLOCKED", "already on main"));
        }
        let Some(tree) = self.ws.merge_tree(main, head).await? else {
            return Err(gone("CONFLICT", "the head conflicts with main"));
        };
        let message = format!("Merge pull request #{pr}\n\nHead: {head}\nBase: {main}\n");
        let merge = self
            .ws
            .commit_tree(
                &tree,
                &[main, head],
                &message,
                &lander_identity(),
                Time::UNIX_EPOCH,
            )
            .await?;
        Ok(Staged {
            pr,
            main: main.to_owned(),
            head: head.to_owned(),
            tree,
            merge,
        })
    }

    /// `main`, and then the merge of each of these heads in this order. The commits are in
    /// the workspace alone. The same parents give the same commit, so a restart makes it
    /// again. `Err`: the pull request that conflicts with those before it.
    pub(crate) async fn stacked(
        &self,
        main: &str,
        under: &[(u64, &str)],
    ) -> Result<std::result::Result<Vec<String>, u64>> {
        let mut bases = vec![main.to_owned()];
        for (pr, below) in under {
            let base = bases.last().expect("main");
            let Some(tree) = self.ws.merge_tree(base, below).await? else {
                return Ok(Err(*pr));
            };
            let message = format!("Staged merge of pull request {pr}\n");
            let merge = self
                .ws
                .commit_tree(
                    &tree,
                    &[base, below],
                    &message,
                    &lander_identity(),
                    Time::UNIX_EPOCH,
                )
                .await?;
            bases.push(merge);
        }
        Ok(Ok(bases))
    }

    /// The last of [Self::stacked], and the tree of `head` on that. `Err`: the pull request
    /// that something conflicts with.
    pub(crate) async fn stack(
        &self,
        main: &str,
        under: &[(u64, &str)],
        head: &str,
    ) -> Result<std::result::Result<(String, String), u64>> {
        let bases = match self.stacked(main, under).await? {
            Ok(bases) => bases,
            Err(pr) => return Ok(Err(pr)),
        };
        let base = bases.last().expect("main");
        if let Some(tree) = self.ws.merge_tree(base, head).await? {
            return Ok(Ok((base.clone(), tree)));
        }
        for ((pr, _), base) in under.iter().zip(&bases[1..]) {
            if self.ws.merge_tree(base, head).await?.is_none() {
                return Ok(Err(*pr));
            }
        }
        anyhow::bail!("the head conflicts with main")
    }

    /// Each staged merge that the forge keeps for a gate.
    pub(crate) async fn kept_ahead(&self) -> Result<BTreeSet<String>> {
        let refs = self
            .ws
            .remote_refs(&self.forge, &format!("{AHEAD}*"))
            .await?;
        let own = refs.into_iter().filter(|(name, at)| *name == ahead_ref(at));
        Ok(own.map(|(_, commit)| commit).collect())
    }

    /// Have the forge keep this staged merge, which it does not have yet.
    pub(crate) async fn keep_ahead(&self, base: &str) -> Result<()> {
        self.ws
            .push_ref(&self.forge, base, &ahead_ref(base), Some(""))
            .await
    }

    async fn next_fence(&self) -> Result<String> {
        self.empty_commit(&format!("lander fence {}", hub::new_id()), &[])
            .await
    }

    /// Move the fence from wherever it is. It holds for a lease that is confirmed after this.
    pub(crate) async fn fence_ahead(&self) -> Result<String> {
        let last = self.ws.remote_ref(&self.forge, FENCE).await?;
        let next = self.next_fence().await?;
        let last = last.unwrap_or_default();
        self.ws
            .push_ref(&self.forge, &next, FENCE, Some(&last))
            .await?;
        Ok(next)
    }

    /// Delete this staged merge, only while the fence is still this one. Gives the next fence.
    /// After an error it is not known where the fence is.
    pub(crate) async fn drop_ahead(&self, base: &str, fence: &str) -> Result<String> {
        let (next, name) = (self.next_fence().await?, ahead_ref(base));
        let moves = [(next.as_str(), FENCE, fence), ("", name.as_str(), base)];
        let pushed = self.ws.push_together(&self.forge, &moves, &[]).await?;
        ensure!(pushed.taken, "{name} is not deleted: {}", pushed.output);
        Ok(next)
    }

    /// Bring a kept staged merge into the workspace, which is empty after a restart. One
    /// that is gone from the forge cannot be compared, so its gate does not count. The same
    /// goes for a saved row that names no commit: it holds up nothing.
    pub(crate) async fn fetch_ahead(&self, base: &str) -> Result<()> {
        if full_head(base) && !self.ws.commit_exists(base).await? {
            self.ws
                .fetch_ref_history(&self.forge, &ahead_ref(base), "refs/hgl/ahead")
                .await?;
        }
        Ok(())
    }

    /// Delete the staged ref of a change that landed, unless it holds another
    /// merge by now.
    pub async fn unstage(&self, staged: &Staged) -> Result<()> {
        self.unstage_pair(staged.pr, &staged.merge).await
    }

    pub(crate) async fn unstage_pair(&self, pr: u64, merge: &str) -> Result<()> {
        ensure!(pr > 0 && full_head(merge), "invalid staged ref");
        let name = landing_ref(pr);
        let there = self.ws.remote_ref(&self.mirror, &name).await?;
        if there.as_deref() != Some(merge) {
            return Ok(());
        }
        self.ws.delete_ref(&self.mirror, &name, merge).await
    }

    /// What can be checked before the evidence is read for the last time.
    pub async fn ready(&self, staged: &Staged, mark: &str) -> Result<()> {
        ensure!(
            full_head(mark)
                && full_head(&staged.merge)
                && full_head(&staged.main)
                && full_head(&staged.head)
                && staged.pr > 0,
            "invalid attempt"
        );
        self.verify_merge(staged).await?;
        ensure!(
            self.current_mark().await?.as_deref() == Some(mark),
            "mark moved"
        );
        let pull = pull_ref(staged.pr);
        let head = self.ws.remote_ref(&self.forge, &pull).await?;
        ensure!(head.as_ref() == Some(&staged.head), "head moved");
        Ok(())
    }

    /// The one push of an attempt: `main` to the staged merge and the mark
    /// from `mark` to `next`, together. The receiver checks what `next`
    /// states. An error never says that `main` did not move.
    pub async fn land(&self, staged: &Staged, mark: &str, next: &str) -> Result<Pushed> {
        let moves = [
            (staged.merge.as_str(), MAIN, staged.main.as_str()),
            (next, MARK, mark),
        ];
        self.ws.push_together(&self.forge, &moves, &[]).await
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
        self.require(primary).await?;
        let current = self.bound(mark).await?;
        let new_mark = self.advance_from(primary, &current, &|| Ok(())).await?;
        Ok((new_mark, self.on_primary(staged).await?))
    }

    /// Fence any late train push first, including after a lost reply to a
    /// previous fence. Only the direct successor could have used this mark.
    pub(crate) async fn fence_train(&self, previous: &str, train: &Train) -> Result<bool> {
        self.require(&train.receiver).await?;
        let current = self.bound(previous).await?;
        let fence = self
            .advance_from(&train.receiver, &current, &|| Ok(()))
            .await?;
        self.accepted_train(previous, &fence, train).await
    }

    /// The same for a single landing whose whole mark was saved before its push.
    pub(crate) async fn fence_single(&self, previous: &str, attempt: &Attempt) -> Result<bool> {
        self.require(&attempt.receiver).await?;
        let current = self.bound(previous).await?;
        let fence = self
            .advance_from(&attempt.receiver, &current, &|| Ok(()))
            .await?;
        self.accepted_single(previous, &fence, attempt).await
    }

    /// Read the direct successor without advancing the mark again when
    /// replaying a confirmed landing.
    pub(crate) async fn accepted_train(
        &self,
        previous: &str,
        fence: &str,
        train: &Train,
    ) -> Result<bool> {
        let same = |found: &Mark| matches!(found, Mark::Train(t) if t == train);
        self.accepted(previous, fence, &train.nonce, same).await
    }

    pub(crate) async fn accepted_single(
        &self,
        previous: &str,
        fence: &str,
        attempt: &Attempt,
    ) -> Result<bool> {
        let same = |found: &Mark| matches!(found, Mark::Single(a) if a == attempt);
        self.accepted(previous, fence, &attempt.nonce, same).await
    }

    async fn accepted(
        &self,
        previous: &str,
        fence: &str,
        nonce: &str,
        same: impl Fn(&Mark) -> bool,
    ) -> Result<bool> {
        let range = format!("{previous}..{fence}");
        let args = [
            "log",
            "--topo-order",
            "--first-parent",
            "--reverse",
            "--format=%H",
            &range,
        ];
        let commits = self.ws.run_checked(&args, None, None).await?;
        let next = commits.lines().next().context("missing mark fence")?;
        ensure!(
            full_head(next) && self.ws.parents_of(next).await? == [previous],
            "invalid mark chain"
        );
        let message = self
            .ws
            .run_checked(
                &["show", "-s", "--no-notes", "--format=%B", next],
                None,
                None,
            )
            .await?;
        let found = Mark::read(&message)?;
        if found.nonce() != nonce {
            return Ok(false);
        }
        ensure!(same(&found), "accepted mark differs from saved decision");
        Ok(true)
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
        let main = self.required_main().await?;
        ensure!(full_head(&staged.merge), "invalid staged merge");
        if !self.ws.is_ancestor(&staged.merge, &main).await? {
            return Ok(false);
        }
        self.verify_merge(staged).await?;
        Ok(true)
    }

    /// Bring `main` of the second host up to a merge that landed on `primary`. Nothing
    /// waits for it: that landing is stated by then. Where the forge has another identity
    /// or another `main` since, there is nothing to bring, and the next landing does it.
    pub async fn mirror_main(&self, merge: &str, primary: &str) -> Result<()> {
        ensure!(full_head(merge), "invalid merge commit");
        if self.identity().await? != primary {
            return Ok(());
        }
        let main = self.required_main().await?;
        if !self.ws.is_ancestor(merge, &main).await? {
            return Ok(());
        }
        self.advance_mirror(merge).await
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
