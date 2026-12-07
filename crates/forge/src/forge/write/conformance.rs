//! The conformance cases of the write half of the forge port (FORGE-2, hgl-ai#831).
//!
//! The cases state results, not requests: each starts a provider that answers as a
//! [`Fact`] says, calls the port, and checks the result and how much was written. A
//! provider supplies a [`Harness`] that turns each fact into what its own transport would
//! answer, and runs [`all`] unchanged. The GitHub provider's harness is in
//! `tests/forge/write_tests.rs` (over the scripted executor); a second provider adds its own and
//! must pass the same cases.

use chrono::{TimeZone, Utc};

use super::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, Fence, Forge as _, ForgeWrite, Gitlink,
    GitlinkCommit, NewIssue, NewPullRequest, Rerun, ReviewSubmission, ReviewVerdict, ThreadReply,
    ThreadResolution,
};
use crate::Error;

pub const REPO: &str = "alpha";
pub const NUMBER: u64 = 7;
/// The head pull request [`NUMBER`] holds, unless a fact says another.
pub const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
pub const OTHER: &str = "2222222222222222222222222222222222222222";
pub const MAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const BRANCH: &str = "codex/pins-compiler-cccccccc";
pub const MERGE_BRANCH: &str = "codex/q1-x";
/// The head [`MERGE_BRANCH`] holds, unless a fact says another.
pub const BRANCH_HEAD: &str = "3333333333333333333333333333333333333333";
pub const KEY: &str = "q831/operation-1";
pub const CHECK: &str = "build";

pub fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

/// What the forge is to answer. Each names a result of the world, not a request.
#[derive(Debug, Clone)]
pub enum Fact {
    CommentAccepted(Option<&'static str>),
    /// The forge refuses the identity's comment (no right to it, or the item is gone).
    CommentRefused,
    CommentFails,
    LabelsAccepted,
    RepoLabels(&'static [&'static str]),
    RepoLabelsMalformed,
    PullOpened {
        number: u64,
        head: String,
    },
    PullOpenedWithoutNumber,
    PullOpenedWithoutHead,
    /// No branch yet; the forge makes the commit with this ID.
    BranchNew {
        made: String,
    },
    /// The branch holds the commit a publication would make.
    BranchHoldsWanted {
        tip: String,
    },
    /// The branch holds an older commit; the new one fast-forwards it.
    BranchBehind {
        made: String,
    },
    /// The branch holds a commit the new one cannot fast-forward.
    BranchCannotFastForward {
        made: String,
    },
    /// The forge makes a commit and answers with no usable ID.
    BranchMadeNoCommitId,
    MergeClean {
        commit: String,
    },
    MergeRefused,
    MergeDestinationMoved,
    /// A push comes after the branch was read and before the merge is applied to it: the
    /// branch then holds something the merge does not contain.
    MergeDestinationMovesDuringMerge,
    /// The branch is set back to an ancestor of the expected head after it was read: a plain
    /// fast-forward to the merge would still be accepted, the conditional update is not.
    MergeDestinationRewoundDuringMerge,
    /// The update of the branch failed and the branch still holds the expected head.
    MergeUpdateFailsDestinationUnchanged,
    /// Making the operation's temporary branch is forbidden.
    MergeTemporaryBranchForbidden,
    /// A branch of the operation's name exists and holds something else.
    MergeTemporaryBranchIsForeign,
    /// The destination was updated and the process stopped before cleaning up; the retry
    /// finds it moved, and the operation's branch still there.
    MergeReplayAfterPublication,
    /// As a replay, but the branch under the operation's name holds something that is not
    /// this operation's.
    MergeReplayFindsAnotherBranch,
    /// The destination already holds exactly the merge when the update is made.
    MergeDestinationAlreadyHoldsResult,
    /// The temporary branch was replaced between being read and being removed.
    MergeTemporaryBranchReplacedBeforeRemoval,
    /// Nothing of an earlier attempt is left.
    MergeNothingLeftBehind,
    MergeAnsweredWithoutCommit,
    ThreadOpen,
    ThreadResolved,
    ThreadMissing,
    /// The thread is open and the pull request holds [`OTHER`].
    PullHoldsAnotherHead,
    /// A push lands after the thread write and before the confirming head read.
    ThreadHeadMovesAfterWrite,
    /// The forge records the review as asked.
    ReviewRecorded(ReviewVerdict),
    /// The forge records an approval whatever was asked.
    ReviewRecordedAsApproval,
    /// The forge records the review on another commit than asked.
    ReviewRecordedElsewhere,
    /// The forge answers with a review that is still pending.
    ReviewRecordedPending,
    IssueNew {
        number: u64,
    },
    /// An earlier attempt with the same key made this issue.
    IssueEarlier {
        number: u64,
    },
    /// Another author's issue carries the same marker line.
    IssueEarlierByAnotherAuthor {
        number: u64,
    },
    /// The writer's issue quotes the marker inside a sentence, not on a line of its own.
    IssueQuotingTheMarker {
        number: u64,
    },
    /// The writer's issue quotes this key's marker on an earlier line and ends with the
    /// footer of another key.
    IssueFooterOfAnotherKey {
        number: u64,
    },
    IssueAnsweredWithoutNumber,
    CheckFinished,
    CheckRunning,
    CheckIsStatus,
    CheckMissing,
}

/// One scripted provider and what it was asked to write.
pub trait Run {
    type F<'a>: ForgeWrite
    where
        Self: 'a;
    fn forge(&self) -> Self::F<'_>;
    /// Requests that change something the forge holds, made so far.
    fn writes(&self) -> usize;
    /// Of those, requests that make or move a branch.
    fn branch_moves(&self) -> usize;
    /// Requests that changed the merge destination ([`MERGE_BRANCH`]) and were accepted.
    fn destination_updates(&self) -> usize;
    /// Writes of a thread resolution, including one whose confirming head read failed.
    fn resolution_writes(&self) -> usize {
        self.writes()
    }
    /// Requests that removed a branch.
    fn removals(&self) -> usize;
    /// The ID of an open or resolved thread of pull request [`NUMBER`] (`ReviewThread::id`).
    fn thread(&self) -> String;
    /// A thread ID that no thread of pull request [`NUMBER`] has (another pull request's).
    fn foreign_thread(&self) -> String;
}

pub trait Harness {
    type R: Run;
    fn run(&self, fact: Fact) -> Self::R;
}

fn none() -> Fence<'static> {
    Fence::none()
}

fn new_pull() -> NewPullRequest {
    NewPullRequest {
        title: "Pin".into(),
        body: "body".into(),
        branch: BRANCH.into(),
        base: "main".into(),
        draft: false,
    }
}

fn gitlinks() -> GitlinkCommit {
    GitlinkCommit {
        branch: BRANCH.into(),
        main: MAIN.into(),
        message: "Pin the compiler".into(),
        gitlinks: vec![
            Gitlink {
                path: "libs/alpha".into(),
                commit: sha('c'),
            },
            Gitlink {
                path: "libs/beta".into(),
                commit: sha('5'),
            },
        ],
    }
}

fn merge() -> BranchMerge {
    BranchMerge {
        branch: MERGE_BRANCH.into(),
        expected_head: BRANCH_HEAD.into(),
        commit: sha('9'),
        message: "Train merge".into(),
    }
}

fn issue() -> NewIssue {
    NewIssue {
        key: KEY.into(),
        first_attempt: Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap(),
        title: "Follow up".into(),
        body: "body".into(),
        labels: vec!["priority".into()],
    }
}

pub async fn all<H: Harness>(h: &H) {
    comments(h).await;
    labels(h).await;
    pull_requests(h).await;
    branch_commits(h).await;
    branch_merges(h).await;
    threads(h).await;
    reviews(h).await;
    issues(h).await;
    reruns(h).await;
}

pub async fn comments<H: Harness>(h: &H) {
    let run = h.run(Fact::CommentAccepted(Some("2026-12-03T10:00:00Z")));
    let posted = run
        .forge()
        .post_comment_unless_declined(REPO, NUMBER, "findings")
        .await
        .unwrap();
    assert!(
        matches!(&posted, CommentOutcome::Posted(p) if p.created_at.as_deref() == Some("2026-12-03T10:00:00Z")),
        "{posted:?}"
    );
    assert_eq!(run.writes(), 1, "one comment, written once");

    // A forge that gives no time gives none: the caller decides what that means.
    let run = h.run(Fact::CommentAccepted(None));
    let posted = run
        .forge()
        .post_comment_unless_declined(REPO, NUMBER, "x")
        .await
        .unwrap();
    assert!(matches!(posted, CommentOutcome::Posted(p) if p.created_at.is_none()));
    run.forge().post_comment(REPO, NUMBER, "x").await.unwrap();

    let run = h.run(Fact::CommentRefused);
    let outcome = run
        .forge()
        .post_comment_unless_declined(REPO, NUMBER, "findings")
        .await
        .unwrap();
    assert_eq!(outcome, CommentOutcome::Declined);
    assert!(run.writes() <= 1, "a refusal is not retried");

    let run = h.run(Fact::CommentFails);
    assert!(
        run.forge()
            .post_comment_unless_declined(REPO, NUMBER, "findings")
            .await
            .is_err()
    );
    assert!(run.forge().post_comment(REPO, NUMBER, "x").await.is_err());
}

pub async fn labels<H: Harness>(h: &H) {
    let run = h.run(Fact::LabelsAccepted);
    let forge = run.forge();
    forge.add_label(REPO, NUMBER, "tier-2").await.unwrap();
    forge.remove_label(REPO, NUMBER, "tier-1").await.unwrap();
    forge.rename_label(REPO, "codex", "Up next").await.unwrap();
    assert_eq!(run.writes(), 3);
    // A name that would change which request is made is refused before any is.
    let run = h.run(Fact::LabelsAccepted);
    let forge = run.forge();
    for bad in ["", "a/b", "a?b", "a#b", "a%2Fb", "..", ".", "a\nb", "a\\b"] {
        assert!(forge.add_label(REPO, NUMBER, bad).await.is_err(), "{bad:?}");
        assert!(
            forge.remove_label(REPO, NUMBER, bad).await.is_err(),
            "{bad:?}"
        );
        assert!(forge.rename_label(REPO, bad, "x").await.is_err(), "{bad:?}");
    }
    assert_eq!(run.writes(), 0);

    let run = h.run(Fact::RepoLabels(&["A", "b c"]));
    assert_eq!(
        run.forge().repo_label_names(REPO).await.unwrap(),
        ["A", "b c"]
    );
    let run = h.run(Fact::RepoLabelsMalformed);
    assert!(
        run.forge().repo_label_names(REPO).await.is_err(),
        "a part of the list is not the list"
    );
}

pub async fn pull_requests<H: Harness>(h: &H) {
    let run = h.run(Fact::PullOpened {
        number: 42,
        head: sha('c'),
    });
    let opened = run
        .forge()
        .open_pull_request(REPO, &new_pull())
        .await
        .unwrap();
    assert_eq!(
        (opened.number, opened.head.as_str()),
        (42, sha('c').as_str())
    );
    assert_eq!(run.writes(), 1);
    run.forge()
        .retitle_pull_request(REPO, 42, "Batch 1")
        .await
        .unwrap();
    assert_eq!(run.writes(), 2);

    for fact in [Fact::PullOpenedWithoutNumber, Fact::PullOpenedWithoutHead] {
        let run = h.run(fact.clone());
        let e = run
            .forge()
            .open_pull_request(REPO, &new_pull())
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Response { .. }), "{fact:?}: {e}");
    }
}

pub async fn branch_commits<H: Harness>(h: &H) {
    let run = h.run(Fact::BranchNew { made: sha('e') });
    let published = run
        .forge()
        .publish_gitlink_commit(REPO, &gitlinks(), &none())
        .await
        .unwrap();
    assert_eq!(
        (published.head.as_str(), published.reused),
        (sha('e').as_str(), false)
    );
    assert_eq!(run.branch_moves(), 1);

    // Once only: a branch an earlier attempt left holding that very commit is reused and
    // no commit is made, nor the branch moved.
    let run = h.run(Fact::BranchHoldsWanted { tip: sha('f') });
    let published = run
        .forge()
        .publish_gitlink_commit(REPO, &gitlinks(), &none())
        .await
        .unwrap();
    assert_eq!(
        (published.head.as_str(), published.reused),
        (sha('f').as_str(), true)
    );
    assert_eq!(run.branch_moves(), 0);

    // An older commit on the branch is fast-forwarded, never forced.
    let run = h.run(Fact::BranchBehind { made: sha('e') });
    let published = run
        .forge()
        .publish_gitlink_commit(REPO, &gitlinks(), &none())
        .await
        .unwrap();
    assert_eq!(published.head, sha('e'));
    assert_eq!(run.branch_moves(), 1);

    // One that cannot be: refused, not overwritten.
    let run = h.run(Fact::BranchCannotFastForward { made: sha('e') });
    assert!(
        run.forge()
            .publish_gitlink_commit(REPO, &gitlinks(), &none())
            .await
            .is_err()
    );

    // A commit with no usable ID is an error before the branch is touched.
    let run = h.run(Fact::BranchMadeNoCommitId);
    assert!(
        run.forge()
            .publish_gitlink_commit(REPO, &gitlinks(), &none())
            .await
            .is_err()
    );
    assert_eq!(run.branch_moves(), 0, "no branch pointed at a malformed ID");

    // Inputs that are not commit IDs are refused before anything is written.
    let run = h.run(Fact::BranchNew { made: sha('e') });
    let mut bad = gitlinks();
    bad.gitlinks[0].commit = "not-a-commit".into();
    assert!(
        run.forge()
            .publish_gitlink_commit(REPO, &bad, &none())
            .await
            .is_err()
    );
    assert_eq!(run.writes(), 0);
}

pub async fn branch_merges<H: Harness>(h: &H) {
    let run = h.run(Fact::MergeClean { commit: sha('e') });
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Merged { commit: sha('e') });
    assert_eq!(run.destination_updates(), 1);
    assert_eq!(run.removals(), 1, "the operation's own branch is removed");

    let run = h.run(Fact::MergeRefused);
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Refused);
    assert_eq!(run.destination_updates(), 0);

    // The branch moved before the merge: nothing is written to it.
    let run = h.run(Fact::MergeDestinationMoved);
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Moved);
    assert_eq!(run.destination_updates(), 0);

    // A push came after the branch was read, to another commit or back to an ancestor of the
    // expected head (which a plain fast-forward would accept): the update of the branch names
    // the head it must still hold, so the branch is left as it is.
    for fact in [
        Fact::MergeDestinationMovesDuringMerge,
        Fact::MergeDestinationRewoundDuringMerge,
    ] {
        let run = h.run(fact.clone());
        let outcome = run
            .forge()
            .merge_into_branch(REPO, &merge(), &none())
            .await
            .unwrap();
        assert_eq!(outcome, BranchMergeOutcome::Moved, "{fact:?}");
        assert_eq!(run.destination_updates(), 0, "{fact:?}");
    }
    // A failed update of a branch that was not moved is an error, not a moved branch.
    let run = h.run(Fact::MergeUpdateFailsDestinationUnchanged);
    assert!(
        run.forge()
            .merge_into_branch(REPO, &merge(), &none())
            .await
            .is_err()
    );

    // Ownership of the operation's temporary branch: nothing is removed that was not made
    // here or left by this operation, and a failed making is not cleaned up after.
    let run = h.run(Fact::MergeTemporaryBranchForbidden);
    assert!(
        run.forge()
            .merge_into_branch(REPO, &merge(), &none())
            .await
            .is_err()
    );
    assert_eq!(run.removals(), 0);
    let run = h.run(Fact::MergeTemporaryBranchIsForeign);
    assert!(
        run.forge()
            .merge_into_branch(REPO, &merge(), &none())
            .await
            .is_err()
    );
    assert_eq!(run.removals(), 0);
    assert_eq!(run.destination_updates(), 0);
    // A replay after the destination was published: it is Moved, and the branch the earlier
    // attempt left is removed.
    let run = h.run(Fact::MergeReplayAfterPublication);
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Moved);
    assert_eq!(run.removals(), 1);
    // The same, with a branch of that name that is not this operation's: left alone.
    let run = h.run(Fact::MergeReplayFindsAnotherBranch);
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Moved);
    assert_eq!(run.removals(), 0);

    // Another writer already set the branch to this very merge: not this call's update.
    let run = h.run(Fact::MergeDestinationAlreadyHoldsResult);
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Moved);
    assert_eq!(run.destination_updates(), 0);

    // The removal of the operation's branch is conditional on what was seen; one that was
    // replaced meanwhile survives, and the merge that was made still stands.
    let run = h.run(Fact::MergeTemporaryBranchReplacedBeforeRemoval);
    let outcome = run
        .forge()
        .merge_into_branch(REPO, &merge(), &none())
        .await
        .unwrap();
    assert_eq!(outcome, BranchMergeOutcome::Merged { commit: sha('e') });

    // Recovery that settled a published merge removes what it left, only if it is ours.
    for (fact, removed) in [
        (Fact::MergeReplayAfterPublication, 1),
        (Fact::MergeReplayFindsAnotherBranch, 0),
        (Fact::MergeNothingLeftBehind, 0),
    ] {
        let run = h.run(fact.clone());
        run.forge()
            .finish_branch_merge(REPO, &merge(), &none())
            .await
            .unwrap();
        assert_eq!(run.removals(), removed, "{fact:?}");
    }

    let run = h.run(Fact::MergeAnsweredWithoutCommit);
    assert!(
        run.forge()
            .merge_into_branch(REPO, &merge(), &none())
            .await
            .is_err()
    );
    assert_eq!(run.destination_updates(), 0);

    let run = h.run(Fact::MergeClean { commit: sha('e') });
    let mut bad = merge();
    bad.expected_head = "short".into();
    assert!(
        run.forge()
            .merge_into_branch(REPO, &bad, &none())
            .await
            .is_err()
    );
    assert_eq!(run.writes(), 0);
}

fn assert_written_on_moved_head<T: std::fmt::Debug>(r: &crate::Result<T>, operation: &'static str) {
    assert!(
        matches!(
            r,
            Err(Error::ThreadWriteHeadMoved {
                operation: got,
                head,
            }) if *got == operation && head == OTHER
        ),
        "{operation}: {r:?}"
    );
}

pub async fn threads<H: Harness>(h: &H) {
    let run = h.run(Fact::ThreadOpen);
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadResolution::Resolved);
    assert_eq!(run.resolution_writes(), 1);

    // A retry on a resolved thread writes nothing.
    let run = h.run(Fact::ThreadResolved);
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadResolution::AlreadyResolved);
    assert_eq!(run.writes(), 0);

    let run = h.run(Fact::ThreadMissing);
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadResolution::NotFound);
    assert_eq!(run.writes(), 0);

    // A thread of another pull request is not this one's to resolve.
    let run = h.run(Fact::ThreadOpen);
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.foreign_thread(), &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadResolution::NotFound);
    assert_eq!(run.writes(), 0);
    assert!(
        run.forge()
            .resolve_review_thread(REPO, NUMBER, "short", &run.thread(), &none())
            .await
            .is_err()
    );
    assert_eq!(run.writes(), 0);

    // A head that differs before the write writes nothing.
    let run = h.run(Fact::PullHoldsAnotherHead);
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadResolution::HeadMoved { head: OTHER.into() });
    assert_eq!(run.writes(), 0);
    let r = run
        .forge()
        .reply_to_review_thread(REPO, NUMBER, HEAD, &run.thread(), "fixed", &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadReply::HeadMoved { head: OTHER.into() });
    assert_eq!(run.writes(), 0);

    let run = h.run(Fact::ThreadOpen);
    let r = run
        .forge()
        .reply_to_review_thread(REPO, NUMBER, HEAD, &run.thread(), "fixed", &none())
        .await
        .unwrap();
    assert!(matches!(r, ThreadReply::Posted(_)), "{r:?}");
    assert_eq!(run.writes(), 1);
    let run = h.run(Fact::ThreadMissing);
    let r = run
        .forge()
        .reply_to_review_thread(REPO, NUMBER, HEAD, &run.thread(), "fixed", &none())
        .await
        .unwrap();
    assert_eq!(r, ThreadReply::NotFound);
    assert_eq!(run.writes(), 0);

    // The check and write are not atomic. A push after the write is a typed error naming the
    // write that was made, never a successful result.
    let run = h.run(Fact::ThreadHeadMovesAfterWrite);
    let r = run
        .forge()
        .resolve_review_thread(REPO, NUMBER, HEAD, &run.thread(), &none())
        .await;
    assert_written_on_moved_head(&r, "resolve_review_thread");
    assert_eq!(run.resolution_writes(), 1, "the resolution was written");

    let run = h.run(Fact::ThreadHeadMovesAfterWrite);
    let r = run
        .forge()
        .reply_to_review_thread(REPO, NUMBER, HEAD, &run.thread(), "fixed", &none())
        .await;
    assert_written_on_moved_head(&r, "reply_to_review_thread");
    assert_eq!(run.writes(), 1, "the reply was written");
}

pub async fn reviews<H: Harness>(h: &H) {
    for (verdict, body) in [
        (ReviewVerdict::Approve, "clean"),
        (ReviewVerdict::RequestChanges, "findings"),
        (ReviewVerdict::Comment, "note"),
    ] {
        let run = h.run(Fact::ReviewRecorded(verdict));
        let r = run
            .forge()
            .submit_review(REPO, NUMBER, HEAD, verdict, body, &none())
            .await
            .unwrap();
        assert!(
            matches!(&r, ReviewSubmission::Submitted(v) if v.commit.as_deref() == Some(HEAD) && v.id != 0),
            "{verdict:?}: {r:?}"
        );
        assert_eq!(run.writes(), 1);
    }
    // A pending review is not a published comment.
    let run = h.run(Fact::ReviewRecordedPending);
    assert!(
        run.forge()
            .submit_review(REPO, NUMBER, HEAD, ReviewVerdict::Comment, "note", &none())
            .await
            .is_err()
    );
    // What was recorded is what was asked for: an approval is not a request for changes.
    for verdict in [ReviewVerdict::RequestChanges, ReviewVerdict::Comment] {
        let run = h.run(Fact::ReviewRecordedAsApproval);
        assert!(
            run.forge()
                .submit_review(REPO, NUMBER, HEAD, verdict, "findings", &none())
                .await
                .is_err(),
            "{verdict:?} recorded as an approval is not submitted"
        );
    }
    let run = h.run(Fact::ReviewRecordedElsewhere);
    assert!(
        run.forge()
            .submit_review(REPO, NUMBER, HEAD, ReviewVerdict::Approve, "clean", &none())
            .await
            .is_err(),
        "a review at another commit is not the one asked for"
    );
    let run = h.run(Fact::PullHoldsAnotherHead);
    let r = run
        .forge()
        .submit_review(REPO, NUMBER, HEAD, ReviewVerdict::Approve, "clean", &none())
        .await
        .unwrap();
    assert_eq!(r, ReviewSubmission::HeadMoved { head: OTHER.into() });
    assert_eq!(run.writes(), 0);
}

pub async fn issues<H: Harness>(h: &H) {
    let run = h.run(Fact::IssueNew { number: 9 });
    let made = run
        .forge()
        .create_issue(REPO, &issue(), &none())
        .await
        .unwrap();
    assert_eq!((made.number, made.created), (9, true));
    assert_eq!(run.writes(), 1);

    // Once only: a retry with the same key finds the issue an earlier attempt made.
    let run = h.run(Fact::IssueEarlier { number: 9 });
    let made = run
        .forge()
        .create_issue(REPO, &issue(), &none())
        .await
        .unwrap();
    assert_eq!((made.number, made.created), (9, false));
    assert_eq!(run.writes(), 0);

    // But only one this writer made, with the marker on a line of its own: another author's
    // issue, or a quotation of the marker, is not an earlier attempt.
    for fact in [
        Fact::IssueEarlierByAnotherAuthor { number: 9 },
        Fact::IssueQuotingTheMarker { number: 9 },
        Fact::IssueFooterOfAnotherKey { number: 9 },
    ] {
        let run = h.run(fact.clone());
        let made = run
            .forge()
            .create_issue(REPO, &issue(), &none())
            .await
            .unwrap();
        assert!(made.created, "{fact:?}");
        assert_eq!(run.writes(), 1, "{fact:?}");
    }

    let run = h.run(Fact::IssueAnsweredWithoutNumber);
    assert!(
        run.forge()
            .create_issue(REPO, &issue(), &none())
            .await
            .is_err()
    );

    let run = h.run(Fact::IssueNew { number: 9 });
    let mut bad = issue();
    bad.key = "has space".into();
    assert!(run.forge().create_issue(REPO, &bad, &none()).await.is_err());
    assert_eq!(run.writes(), 0);
}

pub async fn reruns<H: Harness>(h: &H) {
    for (fact, want, writes) in [
        (Fact::CheckFinished, Rerun::Requested, 1),
        (Fact::CheckRunning, Rerun::AlreadyRunning, 0),
        (Fact::CheckIsStatus, Rerun::NotRerunnable, 0),
        (Fact::CheckMissing, Rerun::NotFound, 0),
    ] {
        let run = h.run(fact.clone());
        let got = run
            .forge()
            .rerun_check(REPO, HEAD, CHECK, &none())
            .await
            .unwrap();
        assert_eq!(got, want, "{fact:?}");
        assert_eq!(run.writes(), writes, "{fact:?}");
    }
}
