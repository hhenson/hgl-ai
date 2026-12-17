//! The write half of the forge port (docs/design.md §12, FORGE-2).
//!
//! Each entry is a result: what is to be true afterwards, at which exact head, or why not.
//! Entries name no request path, flag or transport. A provider owns how it gets there,
//! including the reads it needs to answer. Who may call an entry (who may resolve a thread,
//! who may approve) is checked above the port, and so is the once-only record around it
//! (lease, intent, read-back). The port itself keeps two promises:
//!
//! - **Fence.** An entry that reads and then writes, or writes more than once, takes a
//!   [`Guard`] and checks it right before each write. [`Guarded`] supplies its own.
//! - **Exact head.** An entry that depends on a head names it and reports `HeadMoved`
//!   (nothing written) when the forge holds another before the write. Thread writes read the
//!   head again afterwards: a move then is [`crate::Error::ThreadWriteHeadMoved`], which says
//!   the write was made. Neither forge makes that check and write atomic.
//!
//! A write whose answer cannot be trusted is an error, never a partial result: a missing
//! number, a commit ID that is not 40 hex digits.
//!
//! Release, `bump` and `tap` writes stay inside the GitHub provider (FORGE-12).
//! `docs/design.md` says a provider that cannot meet an entry returns `Error::Unsupported`.

use std::future::Future;

use chrono::{DateTime, Utc};

use super::{Adapter, Forge, Guarded, PullReview};
use crate::Result;
use crate::exec::Gh;
use crate::guard::Guard;

/// The checks made right before each write of an entry that reads first or writes more than
/// once: every guard in it must pass, each time. A caller passes the guard of the landing or
/// operation it runs in; [`Guarded`] adds its own, so neither is replaced by the other.
#[derive(Clone, Default)]
pub struct Fence<'a> {
    guards: Vec<Guard<'a>>,
}

impl<'a> Fence<'a> {
    /// Nothing to check (a dry run, or a write outside a landing).
    pub fn none() -> Fence<'static> {
        Fence { guards: Vec::new() }
    }

    pub fn new(guard: Guard<'a>) -> Fence<'a> {
        Fence {
            guards: vec![guard],
        }
    }

    /// This fence and `guard` too.
    pub fn with<'b>(&self, guard: Guard<'b>) -> Fence<'b>
    where
        'a: 'b,
    {
        let mut guards: Vec<Guard<'b>> = self.guards.to_vec();
        guards.push(guard);
        Fence { guards }
    }

    /// The guards, for a write made by a process that checks them itself.
    pub(crate) fn guards(&self) -> &[Guard<'a>] {
        &self.guards
    }

    /// Right before the write `before`: each guard's lease confirmed ours, then its hold read.
    pub async fn check(&self, before: &str) -> Result<()> {
        for guard in &self.guards {
            guard.check(before).await?;
        }
        Ok(())
    }
}

/// A comment the forge accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedComment {
    /// When the forge recorded it, as it reported (RFC 3339), if it reported one.
    pub created_at: Option<String>,
}

/// The result of asking for a comment on behalf of an identity the forge may refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentOutcome {
    Posted(PostedComment),
    /// The forge declined this identity's comment (no right to it, or the item is gone).
    /// Nothing was written.
    Declined,
}

/// A pull request to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPullRequest {
    pub title: String,
    pub body: String,
    /// The branch holding the change, in the repository itself.
    pub branch: String,
    pub base: String,
    pub draft: bool,
}

/// A pull request the forge opened, at the head it observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedPullRequest {
    pub number: u64,
    /// The head the new pull request holds (40 hex digits). A caller that opened it for a
    /// commit compares this with the commit it meant.
    pub head: String,
}

/// A submodule path that holds `commit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gitlink {
    pub path: String,
    pub commit: String,
}

/// One commit on `branch` that changes only gitlinks, on top of `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlinkCommit {
    pub branch: String,
    /// The commit on `main` it is made on (its only parent).
    pub main: String,
    pub message: String,
    pub gitlinks: Vec<Gitlink>,
}

/// What a branch holds after [`ForgeWrite::publish_gitlink_commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedBranch {
    /// The branch's tip: the commit asked for (40 hex digits).
    pub head: String,
    /// The branch already held that commit from an earlier attempt; nothing was made.
    pub reused: bool,
}

/// Merge `commit` into `branch`, which must hold `expected_head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchMerge {
    pub branch: String,
    /// The head the branch must hold. A merge made on another head is never reported as done.
    pub expected_head: String,
    pub commit: String,
    pub message: String,
}

/// What a branch merge did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchMergeOutcome {
    /// The branch now ends in this merge commit, whose parents are exactly the expected head
    /// and the merged commit.
    Merged { commit: String },
    /// The forge would not make the merge (a conflict, or a branch or commit that is gone).
    /// Nothing was written.
    Refused,
    /// The branch held another head than expected, before or during the merge. The branch
    /// was not changed: the update to it is conditional on the expected head.
    Moved,
}

/// What resolving a review thread did. The thread is named by its [`super::ReviewThread::id`]
/// (a thread of another pull request is not found), and the pull request must hold the head
/// the finding was judged at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadResolution {
    Resolved,
    /// A retry: the thread was already resolved. Nothing was written.
    AlreadyResolved,
    /// The pull request holds another head. Nothing was written.
    HeadMoved {
        head: String,
    },
    /// No such thread on this pull request. Nothing was written.
    NotFound,
}

/// What replying to a review thread did (named as for [`ThreadResolution`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadReply {
    Posted(PostedComment),
    /// A verified disposition. Pass this provider receipt back as the opaque
    /// read when closing so the closure requires exactly this reply.
    Disposition {
        seen: String,
    },
    HeadMoved {
        head: String,
    },
    NotFound,
}

/// A disposition is idempotent only for the conversation the caller authorized.
#[derive(Clone, Copy)]
pub struct ReviewReply<'a> {
    pub body: &'a str,
    pub seen: Option<&'a str>,
}

/// The verdict of a pull request review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approve,
    RequestChanges,
    Comment,
}

/// What submitting a review at an exact head did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewSubmission {
    /// Recorded at the expected head.
    Submitted(PullReview),
    /// The pull request holds another head. Nothing was written.
    HeadMoved { head: String },
}

/// An issue to open once. `key` names the operation, and a retry passes the same one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIssue {
    /// Stable identity of this operation (1 to 128 of letters, digits and `._:/-`).
    pub key: String,
    /// A time at or before the first attempt, so a retry can find what an attempt made.
    pub first_attempt: DateTime<Utc>,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

/// The issue an operation key stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedIssue {
    pub number: u64,
    /// `false` when an earlier attempt had made it: nothing was written now.
    pub created: bool,
}

/// What asking for a check to run again did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rerun {
    Requested,
    /// The latest run of that name has not finished. Nothing was written.
    AlreadyRunning,
    /// The latest run is a plain status, which cannot be run again. Nothing was written.
    NotRerunnable,
    /// No check of that name at that commit.
    NotFound,
}

/// The write half of the forge port.
pub trait ForgeWrite: Forge {
    /// Merge a commit into a branch that holds `merge.expected_head`, or say why not. The
    /// result is [`BranchMergeOutcome::Merged`] only for a merge on that head.
    fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<BranchMergeOutcome>> + Send;

    /// The login this client's writes are made as: the identity of its own credential, not of
    /// whichever one a caller's executor happens to hold.
    fn writer_login(&self) -> impl Future<Output = Result<String>> + Send;

    /// The credential a Git push of `repo`'s branches to `url` is made with: this client's own,
    /// the principal of its API writes and of [`ForgeWrite::writer_login`] (`None`: the
    /// executor's ambient one, which those writes use too). [`crate::Error::Unsupported`]
    /// (cannot satisfy) when no push to `url` can be made as that principal: another remote,
    /// or a provider whose branches this client does not push with Git.
    fn push_credential(&self, repo: &str, url: &str) -> Result<Option<&str>>;

    /// Remove what a merge of this operation left behind, if it is still the operation's own
    /// (a conditional removal: a replacement made meanwhile survives). Recovery calls it after
    /// settling a merge it did not see finish, so nothing stays behind a merge that was
    /// published and then interrupted.
    fn finish_branch_merge(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Post a comment, or report that the forge declined this identity (nothing written).
    /// Any other failure is an error that leaves the outcome unknown: the comment may be
    /// stored. Once-only is the caller's: a retry reads the comments back first.
    ///
    /// What settles `Posted` is the provider's (hgl-ai#1838). Forgejo's success status does,
    /// so a body that then does not read is `Posted` with no time. GitHub's answer is read
    /// through `gh`, so one that does not read is an error. A transport lost after the write
    /// is an error on both.
    fn post_comment_unless_declined(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> impl Future<Output = Result<CommentOutcome>> + Send;

    /// Make `label` present on issue or pull request `number`.
    fn add_label(
        &self,
        repo: &str,
        number: u64,
        label: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Make `label` absent from issue or pull request `number`.
    fn remove_label(
        &self,
        repo: &str,
        number: u64,
        label: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Every label name defined in `repo`, complete or an error.
    fn repo_label_names(&self, repo: &str) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Rename the label object `from` to `to` in `repo`, keeping what carries it.
    fn rename_label(
        &self,
        repo: &str,
        from: &str,
        to: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Open a pull request; its number and the head it holds.
    fn open_pull_request(
        &self,
        repo: &str,
        request: &NewPullRequest,
    ) -> impl Future<Output = Result<OpenedPullRequest>> + Send;

    /// Change the title of pull request `number`.
    fn retitle_pull_request(
        &self,
        repo: &str,
        number: u64,
        title: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Make `commit.branch` hold exactly one commit on `commit.main` that sets the gitlinks.
    /// A branch an earlier attempt left holding that very commit is reused. One that holds
    /// anything else is moved only as a fast-forward, never forced; if it cannot be, the
    /// error says so and the branch is not overwritten. The commit ID returned is checked.
    fn publish_gitlink_commit(
        &self,
        repo: &str,
        commit: &GitlinkCommit,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<PublishedBranch>> + Send;

    /// Mark a review thread resolved at `expected_head`. The provider reads the pull request
    /// head and returns [`ThreadResolution::HeadMoved`] before writing when it differs, then
    /// reads it again after the mutation. A move after the mutation is
    /// [`crate::Error::ThreadWriteHeadMoved`]: the resolution was written and is never reported
    /// as success. The check and mutation are not atomic. A retry on a resolved thread writes
    /// nothing. Who may resolve is the caller's to check.
    fn resolve_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<ThreadResolution>> + Send;

    /// [`Self::resolve_review_thread`] for the thread as the caller read it: `seen` is the
    /// [`super::ReviewThread::seen`] of that read. A provider that keeps the resolution
    /// itself closes the thread only as far as `seen`, and refuses (nothing written) when
    /// the thread holds a later comment than `seen` that is not its own reply: a question
    /// asked after the read is never closed with it. A provider whose resolution is the
    /// forge's own ignores `seen`.
    fn resolve_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        seen: Option<&str>,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<ThreadResolution>> + Send {
        let _ = seen;
        self.resolve_review_thread(repo, number, expected_head, thread, fence)
    }

    /// Reply on a review thread at `expected_head`, with the same pre-write and post-write
    /// head checks as [`Self::resolve_review_thread`]. A post-write move returns the typed
    /// error naming the reply as written, never [`ThreadReply::Posted`].
    fn reply_to_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        body: &str,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<ThreadReply>> + Send {
        self.reply_to_review_thread_as_read(
            repo,
            number,
            expected_head,
            thread,
            ReviewReply { body, seen: None },
            fence,
        )
    }

    /// Use the same opaque version as the subsequent resolution.
    fn reply_to_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        reply: ReviewReply<'_>,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<ThreadReply>> + Send;

    /// Record a review of the pull request at `expected_head`, or say it moved. A review the
    /// forge records on another commit is an error.
    fn submit_review(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        verdict: ReviewVerdict,
        body: &str,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<ReviewSubmission>> + Send;

    /// Open an issue for an operation key, or find the one an earlier attempt opened.
    fn create_issue(
        &self,
        repo: &str,
        issue: &NewIssue,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<CreatedIssue>> + Send;

    /// Ask for the latest run of check `name` at `head` to run again.
    fn rerun_check(
        &self,
        repo: &str,
        head: &str,
        name: &str,
        fence: &Fence<'_>,
    ) -> impl Future<Output = Result<Rerun>> + Send;
}

impl<G: Gh> ForgeWrite for Adapter<'_, G> {
    async fn writer_login(&self) -> Result<String> {
        match self {
            Self::Github(f) => f.writer_login().await,
            Self::Forgejo(f) => f.writer_login().await,
        }
    }

    fn push_credential(&self, repo: &str, url: &str) -> Result<Option<&str>> {
        match self {
            Self::Github(f) => f.push_credential(repo, url),
            Self::Forgejo(f) => f.push_credential(repo, url),
        }
    }

    async fn finish_branch_merge(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<()> {
        match self {
            Self::Github(f) => f.finish_branch_merge(repo, merge, fence).await,
            Self::Forgejo(f) => f.finish_branch_merge(repo, merge, fence).await,
        }
    }

    async fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<BranchMergeOutcome> {
        match self {
            Self::Github(f) => f.merge_into_branch(repo, merge, fence).await,
            Self::Forgejo(f) => f.merge_into_branch(repo, merge, fence).await,
        }
    }

    async fn post_comment_unless_declined(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<CommentOutcome> {
        match self {
            Self::Github(f) => f.post_comment_unless_declined(repo, number, body).await,
            Self::Forgejo(f) => f.post_comment_unless_declined(repo, number, body).await,
        }
    }

    async fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        match self {
            Self::Github(f) => f.add_label(repo, number, label).await,
            Self::Forgejo(f) => f.add_label(repo, number, label).await,
        }
    }

    async fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        match self {
            Self::Github(f) => f.remove_label(repo, number, label).await,
            Self::Forgejo(f) => f.remove_label(repo, number, label).await,
        }
    }

    async fn repo_label_names(&self, repo: &str) -> Result<Vec<String>> {
        match self {
            Self::Github(f) => f.repo_label_names(repo).await,
            Self::Forgejo(f) => f.repo_label_names(repo).await,
        }
    }

    async fn rename_label(&self, repo: &str, from: &str, to: &str) -> Result<()> {
        match self {
            Self::Github(f) => f.rename_label(repo, from, to).await,
            Self::Forgejo(f) => f.rename_label(repo, from, to).await,
        }
    }

    async fn open_pull_request(
        &self,
        repo: &str,
        request: &NewPullRequest,
    ) -> Result<OpenedPullRequest> {
        match self {
            Self::Github(f) => f.open_pull_request(repo, request).await,
            Self::Forgejo(f) => f.open_pull_request(repo, request).await,
        }
    }

    async fn retitle_pull_request(&self, repo: &str, number: u64, title: &str) -> Result<()> {
        match self {
            Self::Github(f) => f.retitle_pull_request(repo, number, title).await,
            Self::Forgejo(f) => f.retitle_pull_request(repo, number, title).await,
        }
    }

    async fn publish_gitlink_commit(
        &self,
        repo: &str,
        commit: &GitlinkCommit,
        fence: &Fence<'_>,
    ) -> Result<PublishedBranch> {
        match self {
            Self::Github(f) => f.publish_gitlink_commit(repo, commit, fence).await,
            Self::Forgejo(f) => f.publish_gitlink_commit(repo, commit, fence).await,
        }
    }

    async fn resolve_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        match self {
            Self::Github(f) => {
                f.resolve_review_thread(repo, number, expected_head, thread, fence)
                    .await
            }
            Self::Forgejo(f) => {
                f.resolve_review_thread(repo, number, expected_head, thread, fence)
                    .await
            }
        }
    }

    async fn resolve_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        seen: Option<&str>,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        match self {
            Self::Github(f) => {
                f.resolve_review_thread_as_read(repo, number, expected_head, thread, seen, fence)
                    .await
            }
            Self::Forgejo(f) => {
                f.resolve_review_thread_as_read(repo, number, expected_head, thread, seen, fence)
                    .await
            }
        }
    }

    async fn reply_to_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        reply: ReviewReply<'_>,
        fence: &Fence<'_>,
    ) -> Result<ThreadReply> {
        match self {
            Self::Github(f) => {
                f.reply_to_review_thread_as_read(repo, number, expected_head, thread, reply, fence)
                    .await
            }
            Self::Forgejo(f) => {
                f.reply_to_review_thread_as_read(repo, number, expected_head, thread, reply, fence)
                    .await
            }
        }
    }

    async fn submit_review(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        verdict: ReviewVerdict,
        body: &str,
        fence: &Fence<'_>,
    ) -> Result<ReviewSubmission> {
        match self {
            Self::Github(f) => {
                f.submit_review(repo, number, expected_head, verdict, body, fence)
                    .await
            }
            Self::Forgejo(f) => {
                f.submit_review(repo, number, expected_head, verdict, body, fence)
                    .await
            }
        }
    }

    async fn create_issue(
        &self,
        repo: &str,
        issue: &NewIssue,
        fence: &Fence<'_>,
    ) -> Result<CreatedIssue> {
        match self {
            Self::Github(f) => f.create_issue(repo, issue, fence).await,
            Self::Forgejo(f) => f.create_issue(repo, issue, fence).await,
        }
    }

    async fn rerun_check(
        &self,
        repo: &str,
        head: &str,
        name: &str,
        fence: &Fence<'_>,
    ) -> Result<Rerun> {
        match self {
            Self::Github(f) => f.rerun_check(repo, head, name, fence).await,
            Self::Forgejo(f) => f.rerun_check(repo, head, name, fence).await,
        }
    }
}

/// [`Guarded`] checks the lease and hold at entry and hands its own guard to the provider
/// with the caller's fence, so the provider checks both right before each write of an entry
/// that reads first or writes more than once; neither guard replaces the other.
impl<F: ForgeWrite> ForgeWrite for Guarded<'_, F> {
    async fn writer_login(&self) -> Result<String> {
        self.guard().check("reading the writer").await?;
        self.forge().writer_login().await
    }

    fn push_credential(&self, repo: &str, url: &str) -> Result<Option<&str>> {
        self.forge().push_credential(repo, url)
    }

    async fn finish_branch_merge(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<()> {
        fence.check("finishing a branch merge").await?;
        self.guard().check("finishing a branch merge").await?;
        self.forge()
            .finish_branch_merge(repo, merge, &fence.with(*self.guard()))
            .await
    }

    async fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
        fence: &Fence<'_>,
    ) -> Result<BranchMergeOutcome> {
        fence.check("merging into branch").await?;
        self.guard().check("merging into branch").await?;
        self.forge()
            .merge_into_branch(repo, merge, &fence.with(*self.guard()))
            .await
    }

    async fn post_comment_unless_declined(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<CommentOutcome> {
        self.guard().check("posting comment").await?;
        self.forge()
            .post_comment_unless_declined(repo, number, body)
            .await
    }

    async fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        self.guard().check("adding label").await?;
        self.forge().add_label(repo, number, label).await
    }

    async fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        self.guard().check("removing label").await?;
        self.forge().remove_label(repo, number, label).await
    }

    async fn repo_label_names(&self, repo: &str) -> Result<Vec<String>> {
        self.guard().check("reading labels").await?;
        self.forge().repo_label_names(repo).await
    }

    async fn rename_label(&self, repo: &str, from: &str, to: &str) -> Result<()> {
        self.guard().check("renaming label").await?;
        self.forge().rename_label(repo, from, to).await
    }

    async fn open_pull_request(
        &self,
        repo: &str,
        request: &NewPullRequest,
    ) -> Result<OpenedPullRequest> {
        self.guard().check("opening pull request").await?;
        self.forge().open_pull_request(repo, request).await
    }

    async fn retitle_pull_request(&self, repo: &str, number: u64, title: &str) -> Result<()> {
        self.guard().check("retitling pull request").await?;
        self.forge().retitle_pull_request(repo, number, title).await
    }

    async fn publish_gitlink_commit(
        &self,
        repo: &str,
        commit: &GitlinkCommit,
        fence: &Fence<'_>,
    ) -> Result<PublishedBranch> {
        fence.check("publishing branch commit").await?;
        self.guard().check("publishing branch commit").await?;
        self.forge()
            .publish_gitlink_commit(repo, commit, &fence.with(*self.guard()))
            .await
    }

    async fn resolve_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        fence.check("resolving review thread").await?;
        self.guard().check("resolving review thread").await?;
        self.forge()
            .resolve_review_thread(
                repo,
                number,
                expected_head,
                thread,
                &fence.with(*self.guard()),
            )
            .await
    }

    async fn resolve_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        seen: Option<&str>,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        fence.check("resolving review thread").await?;
        self.guard().check("resolving review thread").await?;
        self.forge()
            .resolve_review_thread_as_read(
                repo,
                number,
                expected_head,
                thread,
                seen,
                &fence.with(*self.guard()),
            )
            .await
    }

    async fn reply_to_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        reply: ReviewReply<'_>,
        fence: &Fence<'_>,
    ) -> Result<ThreadReply> {
        fence.check("replying on review thread").await?;
        self.guard().check("replying on review thread").await?;
        self.forge()
            .reply_to_review_thread_as_read(
                repo,
                number,
                expected_head,
                thread,
                reply,
                &fence.with(*self.guard()),
            )
            .await
    }

    async fn submit_review(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        verdict: ReviewVerdict,
        body: &str,
        fence: &Fence<'_>,
    ) -> Result<ReviewSubmission> {
        fence.check("submitting review").await?;
        self.guard().check("submitting review").await?;
        self.forge()
            .submit_review(
                repo,
                number,
                expected_head,
                verdict,
                body,
                &fence.with(*self.guard()),
            )
            .await
    }

    async fn create_issue(
        &self,
        repo: &str,
        issue: &NewIssue,
        fence: &Fence<'_>,
    ) -> Result<CreatedIssue> {
        fence.check("creating issue").await?;
        self.guard().check("creating issue").await?;
        self.forge()
            .create_issue(repo, issue, &fence.with(*self.guard()))
            .await
    }

    async fn rerun_check(
        &self,
        repo: &str,
        head: &str,
        name: &str,
        fence: &Fence<'_>,
    ) -> Result<Rerun> {
        fence.check("re-running check").await?;
        self.guard().check("re-running check").await?;
        self.forge()
            .rerun_check(repo, head, name, &fence.with(*self.guard()))
            .await
    }
}

#[cfg(any(test, feature = "test-util"))]
pub mod conformance;
