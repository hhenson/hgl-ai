//! The write half of the forge port against a live hub (hgl-ai#831, FORGE-2): while
//! `HGL_STATE/hold` holds, no write entry reaches the forge, and a hold raised after an
//! entry's first read stops its next write. The lease check shares `Guard::check` with the
//! landing tests. Scope: live NATS JetStream, scripted executor.

use super::*;
use crate::exec::{Gh, Output};
use crate::forge::write::conformance::{BRANCH_HEAD, Fact, HEAD, MERGE_BRANCH, NUMBER, REPO, sha};
use crate::forge::write::tests::{FLEET_USER, GithubRun};
use crate::forge::{
    BranchMerge, Fence, ForgeWrite, Gitlink, GitlinkCommit, Guarded, NewIssue, NewPullRequest,
    ReviewVerdict, github::GithubForge,
};
use crate::guard::Guard;

/// A scripted executor that raises the hold once a call matching `after` has been answered:
/// a hold raised between an entry's read and its write.
struct HoldAfter<'a> {
    gh: FakeGh,
    bus: &'a Bus,
    after: &'static str,
}

impl Gh for HoldAfter<'_> {
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        let joined = args.join(" ");
        let out = self.gh.exec(args, stdin).await;
        if joined.contains(self.after) {
            store::put_latest(self.bus, state::KEY_HOLD, "2100-01-01T00:00:00Z").await?;
        }
        out
    }

    /// The conditional update: the hold rises while the commit is being fetched, before the
    /// guards are checked again inside the update.
    async fn update_branch_if(
        &self,
        update: &crate::exec::BranchUpdate<'_>,
        guards: &[Guard<'_>],
    ) -> crate::Result<crate::exec::BranchUpdated> {
        store::put_latest(self.bus, state::KEY_HOLD, "2100-01-01T00:00:00Z").await?;
        self.gh.update_branch_if(update, guards).await
    }
}

fn none() -> Fence<'static> {
    Fence::none()
}

/// Every write entry of the port, once, through `forge`.
async fn every_write(forge: &impl ForgeWrite) -> Vec<crate::Result<()>> {
    let pull = NewPullRequest {
        title: "t".into(),
        body: "b".into(),
        branch: "codex/x".into(),
        base: "main".into(),
        draft: false,
    };
    let commit = GitlinkCommit {
        branch: "codex/x".into(),
        main: sha('a'),
        message: "m".into(),
        gitlinks: vec![Gitlink {
            path: "p".into(),
            commit: sha('c'),
        }],
    };
    let merge = BranchMerge {
        branch: MERGE_BRANCH.into(),
        expected_head: BRANCH_HEAD.into(),
        commit: sha('9'),
        message: "m".into(),
    };
    let issue = NewIssue {
        key: "k".into(),
        first_attempt: chrono::Utc::now(),
        title: "t".into(),
        body: "b".into(),
        labels: vec![],
    };
    let thread = "T55".to_string();
    let f = none();
    vec![
        forge.post_comment(REPO, 7, "body").await.map(|_| ()),
        forge
            .post_comment_unless_declined(REPO, 7, "body")
            .await
            .map(|_| ()),
        forge.add_label(REPO, 7, "tier-2").await,
        forge.remove_label(REPO, 7, "tier-1").await,
        forge.repo_label_names(REPO).await.map(|_| ()),
        forge.rename_label(REPO, "a", "b").await,
        forge.open_pull_request(REPO, &pull).await.map(|_| ()),
        forge.retitle_pull_request(REPO, 7, "t").await,
        forge
            .publish_gitlink_commit(REPO, &commit, &f)
            .await
            .map(|_| ()),
        forge.merge_into_branch(REPO, &merge, &f).await.map(|_| ()),
        forge
            .resolve_review_thread(REPO, 7, HEAD, &thread, &f)
            .await
            .map(|_| ()),
        forge
            .reply_to_review_thread(REPO, 7, HEAD, &thread, "x", &f)
            .await
            .map(|_| ()),
        forge
            .submit_review(REPO, 7, HEAD, ReviewVerdict::Approve, "x", &f)
            .await
            .map(|_| ()),
        forge.create_issue(REPO, &issue, &f).await.map(|_| ()),
        forge.rerun_check(REPO, HEAD, "build", &f).await.map(|_| ()),
    ]
}

#[tokio::test]
async fn a_hold_stops_every_write_entry_before_it_reaches_the_forge() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = FakeGh::default();
    let forge = GithubForge::new(&gh, FLEET_USER);
    let guarded = Guarded::new(&forge, Guard::new(Some(&b), None));
    let results = every_write(&guarded).await;
    assert!(
        results.iter().all(|r| matches!(r, Err(Error::Held { .. }))),
        "{results:?}"
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    // Lifted: the same entries reach the forge (the scripted executor has no answers, so
    // they fail there, but a call was made for each).
    b.state_del(state::KEY_HOLD).await.unwrap();
    let results = every_write(&guarded).await;
    assert!(
        results
            .iter()
            .all(|r| !matches!(r, Err(Error::Held { .. }))),
        "{results:?}"
    );
    // Each entry reached the forge, but the two thread mutations, which GitHub refuses
    // before any request (it cannot hold the head there).
    let refused = results
        .iter()
        .filter(|r| matches!(r, Err(Error::Unsupported(_))))
        .count();
    assert_eq!(refused, 2, "{results:?}");
    assert!(
        gh.calls().len() >= results.len() - refused,
        "{:?}",
        gh.calls()
    );
}

/// The guard is checked right before each write of an entry that reads first or writes more
/// than once, not once at entry; and the guard a caller supplies is checked as well as the
/// wrapper's, each time.
#[tokio::test]
async fn a_hold_raised_between_an_entrys_read_and_its_write_stops_the_write() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    // (what the forge says, the call after which the hold rises, the write that must not
    // follow, which operation, whether the wrapper's guard is empty and the caller's holds)
    let cases: [(Fact, &'static str, &'static str, usize, bool); 6] = [
        (
            Fact::BranchNew { made: sha('e') },
            "-X POST repos/hhenson/alpha/git/commits",
            "git/refs",
            0,
            false,
        ),
        (
            Fact::MergeClean { commit: sha('e') },
            "git/ref/heads/codex/q1-x",
            "git/refs",
            1,
            false,
        ),
        (
            Fact::MergeClean { commit: sha('e') },
            "-X POST repos/hhenson/alpha/git/refs",
            "/merges",
            1,
            false,
        ),
        (
            Fact::MergeClean { commit: sha('e') },
            "-X POST repos/hhenson/alpha/merges",
            "git-push-if",
            1,
            false,
        ),
        (
            Fact::ReviewRecorded(ReviewVerdict::Approve),
            "repos/hhenson/alpha/pulls/7",
            "/reviews",
            2,
            false,
        ),
        // The wrapper's guard sees nothing; the one the caller supplied sees the hold.
        (
            Fact::MergeClean { commit: sha('e') },
            "git/ref/heads/codex/q1-x",
            "git/refs",
            1,
            true,
        ),
    ];
    for (i, (fact, after, stopped, op, caller_only)) in cases.into_iter().enumerate() {
        b.state_del(state::KEY_HOLD).await.unwrap();
        let run = GithubRun::new(&fact);
        let gh = HoldAfter {
            gh: run.gh,
            bus: &b,
            after,
        };
        let forge = GithubForge::new(&gh, FLEET_USER);
        let bus_guard = Guard::new(Some(&b), None);
        let (wrapper, supplied) = if caller_only {
            (Guard::new(None, None), Fence::new(bus_guard))
        } else {
            (bus_guard, Fence::none())
        };
        let guarded = Guarded::new(&forge, wrapper);
        let result: crate::Result<()> = match op {
            0 => guarded
                .publish_gitlink_commit(
                    REPO,
                    &GitlinkCommit {
                        branch: "codex/pins-compiler-cccccccc".into(),
                        main: sha('a'),
                        message: "m".into(),
                        gitlinks: vec![Gitlink {
                            path: "p".into(),
                            commit: sha('c'),
                        }],
                    },
                    &supplied,
                )
                .await
                .map(|_| ()),
            1 => guarded
                .merge_into_branch(
                    REPO,
                    &BranchMerge {
                        branch: MERGE_BRANCH.into(),
                        expected_head: BRANCH_HEAD.into(),
                        commit: sha('9'),
                        message: "m".into(),
                    },
                    &supplied,
                )
                .await
                .map(|_| ()),
            _ => guarded
                .submit_review(REPO, NUMBER, HEAD, ReviewVerdict::Approve, "ok", &supplied)
                .await
                .map(|_| ()),
        };
        assert!(
            matches!(result, Err(Error::Held { .. })),
            "case {i}: {result:?}"
        );
        let calls = gh.gh.calls();
        assert!(
            calls.iter().any(|c| c.contains(after)),
            "case {i}: the read happened: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .skip_while(|c| !c.contains(after))
                .skip(1)
                .any(|c| c.contains(stopped) && (c.contains("-X ") || c.starts_with("git-push-if"))),
            "case {i}: no write after the hold: {calls:?}"
        );
    }
}

/// Review finding 5 on #869: the guards are checked again inside the conditional update, after
/// the commit was fetched, so a hold that rises during the fetch stops the push that the
/// check before it had authorized.
#[tokio::test]
async fn a_hold_that_rises_while_the_commit_is_fetched_stops_the_push() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    b.state_del(state::KEY_HOLD).await.unwrap();
    let run = GithubRun::new(&Fact::MergeClean { commit: sha('e') });
    let gh = HoldAfter {
        gh: run.gh,
        bus: &b,
        after: "never",
    };
    let forge = GithubForge::new(&gh, FLEET_USER);
    let guarded = Guarded::new(&forge, Guard::new(Some(&b), None));
    let result = guarded
        .merge_into_branch(
            REPO,
            &BranchMerge {
                branch: MERGE_BRANCH.into(),
                expected_head: BRANCH_HEAD.into(),
                commit: sha('9'),
                message: "m".into(),
            },
            &none(),
        )
        .await;
    assert!(matches!(result, Err(Error::Held { .. })), "{result:?}");
    let calls = gh.gh.calls();
    assert!(
        calls.iter().any(|c| c.contains("/merges")),
        "the merge was made on the temporary branch: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("git-push-if")),
        "the destination was not pushed to: {calls:?}"
    );
}
