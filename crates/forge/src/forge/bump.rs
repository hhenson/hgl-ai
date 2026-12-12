//! Stage the version change on the working forge. Only after journalling its head
//! may the caller make the branch visible.
use super::{Adapter, Fence, git::GitWorkspace, version_only::Release};
use crate::{Result, exec::Gh, invalid};

pub struct VersionChange<'a> {
    pub release: &'a Release,
    pub base: &'a str,
    pub current: &'a str,
    pub next: &'a str,
    pub author: &'a str,
    pub created: &'a str,
}

pub struct StagedVersion {
    pub(super) head: String,
    pub(super) workspace: Option<GitWorkspace>,
}

impl StagedVersion {
    pub fn head(&self) -> &str {
        &self.head
    }
}

/// A public App client must never authenticate to the working fork. The
/// latter has its own role credential, independent of the public executor.
pub fn working<'a, G: Gh>(
    gh: &'a G,
    s: &'a crate::Settings,
    repo: &str,
    fork: bool,
) -> Result<Adapter<'a, G>> {
    if fork {
        super::for_resolved(None, s.resolved_repo(repo), s.role_credential_for(repo))
    } else {
        super::for_repo(gh, s, repo)
    }
}

impl<G: Gh> Adapter<'_, G> {
    pub async fn check_release_blockers(&self, repo: &str) -> Result<()> {
        if self.release_blocked(repo).await? {
            return Err(invalid(
                "open release-blocker issue or PR; land or resolve it before release",
            ));
        }
        Ok(())
    }

    /// Every tag name, or an error if the listing was incomplete.
    pub async fn version_tags(&self, repo: &str) -> Result<Vec<String>> {
        match self {
            Self::Github(f) => f.version_tags(repo).await,
            Self::Forgejo(f) => f.version_tags(repo).await,
        }
    }

    /// A bounded UTF-8 file at one immutable revision.
    pub async fn version_file(&self, repo: &str, at: &str, path: &str) -> Result<String> {
        hgl_ai_proto::check_head(at)?;
        match self {
            Self::Github(f) => f.version_file(repo, at, path).await,
            Self::Forgejo(f) => f.version_file(repo, at, path).await,
        }
    }

    /// An open release blocker on the working forge.
    pub async fn release_blocked(&self, repo: &str) -> Result<bool> {
        match self {
            Self::Github(f) => f.release_blocked(repo).await,
            Self::Forgejo(f) => f.release_blocked(repo).await,
        }
    }

    /// Rebuild from the durable intent, never from a remote branch.
    pub async fn stage_version(
        &self,
        repo: &str,
        change: &VersionChange<'_>,
        fence: &Fence<'_>,
    ) -> Result<StagedVersion> {
        hgl_ai_proto::check_head(change.base)?;
        change.release.validate()?;
        match self {
            Self::Github(f) => f.stage_version(repo, change, fence).await,
            Self::Forgejo(f) => f.stage_version(repo, change).await,
        }
    }

    /// Create only if absent, then prove the exact head, even on a retry.
    pub async fn publish_version_branch(
        &self,
        repo: &str,
        branch: &str,
        staged: &StagedVersion,
        fence: &Fence<'_>,
    ) -> Result<()> {
        hgl_ai_proto::check_branch(branch)?;
        if !branch.starts_with("release-bump/") {
            return Err(invalid("invalid version branch"));
        }
        match self {
            Self::Github(f) => f.publish_version_branch(repo, branch, staged, fence).await,
            Self::Forgejo(f) => f.publish_version_branch(repo, branch, staged, fence).await,
        }
    }
}
