//! What the stale-tree report and the clean-only removal ask of the forge (hgl-ai#1224):
//! whether a task's issue or pull request is closed, a pull request's state, and the merged
//! pull requests holding a commit. Each repository is asked through the port
//! ([`forge::for_repo`]), on its own provider; an error is the caller's "cannot tell", which
//! keeps the tree.

use crate::exec::Gh;
use crate::forge::{self, Forge, MergedPull};
use crate::{Result, Settings, invalid};

/// A pull request's state, with its final head once merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullState {
    Open,
    Merged { head: String },
    Closed,
}

/// Whether issue `number` of `repo` (pull request, when `pull_request`) is closed.
pub async fn is_closed<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
    pull_request: bool,
) -> Result<bool> {
    let forge = forge::for_repo(gh, s, repo)?;
    let state = if pull_request {
        forge.pull_source(repo, number).await?.state
    } else {
        forge
            .issue(repo, number)
            .await?
            .ok_or_else(|| invalid(format!("no issue #{number}")))?
            .state
    };
    match state.as_str() {
        "open" => Ok(false),
        "closed" => Ok(true),
        _ => Err(invalid("issue state neither open nor closed")),
    }
}

/// The state of pull request `number` of `repo`.
pub async fn pull_state<G: Gh>(gh: &G, s: &Settings, repo: &str, number: u64) -> Result<PullState> {
    let pr = forge::for_repo(gh, s, repo)?.fetch_pr(repo, number).await?;
    Ok(match (pr.state.as_str(), pr.merged) {
        (_, true) => PullState::Merged { head: pr.head },
        ("closed", false) => PullState::Closed,
        ("open", false) => PullState::Open,
        _ => return Err(invalid("pull request state neither open nor closed")),
    })
}

/// The merged pull requests of `repo` holding commit `sha` ([`Forge::merged_pulls_holding`]).
pub async fn merged_pulls_holding<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    sha: &str,
) -> Result<Vec<MergedPull>> {
    forge::for_repo(gh, s, repo)?
        .merged_pulls_holding(repo, sha)
        .await
}

#[cfg(test)]
mod tests;
