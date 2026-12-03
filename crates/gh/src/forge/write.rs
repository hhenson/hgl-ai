//! The write half of the forge port (docs/design.md §12, FORGE-2).
//!
//! Each entry is a result: what is to be true afterwards, or why not. Entries name no REST
//! path, flag or transport. A provider owns how it gets there, including the reads it needs
//! to answer. Who may call an entry, and the once-only record around it (lease, intent,
//! read-back), stays above the port; [`super::Guarded`] adds the lease and hold check right
//! before each entry.
//!
//! Release, `bump` and `tap` writes stay inside the GitHub provider (FORGE-12).

use std::future::Future;

use super::{Adapter, Forge, Guarded};
use crate::Result;
use crate::exec::Gh;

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
    /// The branch's tip: the commit asked for.
    pub head: String,
    /// The branch already held that commit from an earlier attempt; nothing was made.
    pub reused: bool,
}

/// Merge `commit` into the head of `branch` (a merge commit on that branch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchMerge {
    pub branch: String,
    pub commit: String,
    pub message: String,
}

/// What a branch merge did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchMergeOutcome {
    /// The branch now ends in this merge commit.
    Merged { commit: String },
    /// The forge would not make the merge (a conflict, or a branch or commit that is gone).
    /// Nothing was written.
    Refused,
}

/// Resolve one review thread of pull request `number` while its head is `head`, replying
/// `reply` on the thread (FORGE-5). `thread` is the ID of the thread's first comment
/// ([`super::ReviewThreadComment::id`]). Who may ask (the thread's opener, the owner or
/// the controller) is checked above the port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadResolution {
    pub number: u64,
    pub thread: u64,
    pub head: String,
    pub reply: String,
}

/// What [`ForgeWrite::resolve_thread`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadResolveOutcome {
    /// The reply is on the thread and the thread is resolved.
    Resolved,
    /// The thread was already resolved; nothing was written.
    AlreadyResolved,
    /// The pull request's head is not the one asked for; nothing was written.
    HeadMoved { head: String },
    /// The pull request has no thread with that first comment; nothing was written.
    NoSuchThread,
}

/// The write half of the forge port.
pub trait ForgeWrite: Forge {
    /// Resolve a review thread at the pull request's exact head, with a reply on it. Once
    /// across a restart: a retry finds its own reply and does not post a second.
    fn resolve_thread(
        &self,
        repo: &str,
        resolution: &ThreadResolution,
    ) -> impl Future<Output = Result<ThreadResolveOutcome>> + Send;

    /// Merge a commit into a branch, or report that the forge refused (nothing written).
    /// Any other failure is an error.
    fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
    ) -> impl Future<Output = Result<BranchMergeOutcome>> + Send;

    /// Post a comment, or report that the forge declined this identity (nothing written).
    /// Any other failure is an error. Once-only is the caller's: it reads the comments back.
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

    /// Open a pull request; its number.
    fn open_pull_request(
        &self,
        repo: &str,
        request: &NewPullRequest,
    ) -> impl Future<Output = Result<u64>> + Send;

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
    /// error says so and the branch is not overwritten.
    fn publish_gitlink_commit(
        &self,
        repo: &str,
        commit: &GitlinkCommit,
    ) -> impl Future<Output = Result<PublishedBranch>> + Send;
}

impl<G: Gh> ForgeWrite for Adapter<'_, G> {
    async fn resolve_thread(
        &self,
        repo: &str,
        resolution: &ThreadResolution,
    ) -> Result<ThreadResolveOutcome> {
        match self {
            Self::Github(f) => f.resolve_thread(repo, resolution).await,
            Self::Forgejo(f) => f.resolve_thread(repo, resolution).await,
        }
    }

    async fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
    ) -> Result<BranchMergeOutcome> {
        match self {
            Self::Github(f) => f.merge_into_branch(repo, merge).await,
            Self::Forgejo(f) => f.merge_into_branch(repo, merge).await,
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

    async fn open_pull_request(&self, repo: &str, request: &NewPullRequest) -> Result<u64> {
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
    ) -> Result<PublishedBranch> {
        match self {
            Self::Github(f) => f.publish_gitlink_commit(repo, commit).await,
            Self::Forgejo(f) => f.publish_gitlink_commit(repo, commit).await,
        }
    }
}

impl<F: ForgeWrite> ForgeWrite for Guarded<'_, F> {
    async fn resolve_thread(
        &self,
        repo: &str,
        resolution: &ThreadResolution,
    ) -> Result<ThreadResolveOutcome> {
        self.guard().check("resolving review thread").await?;
        self.forge().resolve_thread(repo, resolution).await
    }

    async fn merge_into_branch(
        &self,
        repo: &str,
        merge: &BranchMerge,
    ) -> Result<BranchMergeOutcome> {
        self.guard().check("merging into branch").await?;
        self.forge().merge_into_branch(repo, merge).await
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

    async fn open_pull_request(&self, repo: &str, request: &NewPullRequest) -> Result<u64> {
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
    ) -> Result<PublishedBranch> {
        self.guard().check("publishing branch commit").await?;
        self.forge().publish_gitlink_commit(repo, commit).await
    }
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
