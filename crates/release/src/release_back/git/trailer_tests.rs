//! Check the decision that must succeed before any record or public ref write.
use std::ops::Deref;

use super::{GitEndpoint, GitWorkspace, ReleaseWorkspace, Result};
use crate::release_back::{History, evaluate_baseline};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const M: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const R: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TREE: &str = "dddddddddddddddddddddddddddddddddddddddd";

// Only baseline reads are scripted. Other operations (including pushes)
// require a real workspace and panic in these tests.
pub(super) enum Workspace {
    Real(GitWorkspace),
    Scripted(String),
}

impl Deref for Workspace {
    type Target = GitWorkspace;

    fn deref(&self) -> &GitWorkspace {
        match self {
            Self::Real(ws) => ws,
            Self::Scripted(_) => panic!("unexpected Git operation"),
        }
    }
}

impl Workspace {
    pub(super) async fn run_checked(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let Self::Scripted(trailers) = self else {
            return self.deref().run_checked(args, endpoint, stdin).await;
        };
        match args {
            ["ls-remote", "--heads", "--", "archive", "refs/heads/main"] => {
                Ok(format!("{A}\trefs/heads/main\n"))
            }
            [
                "fetch",
                "--quiet",
                "--no-tags",
                "--",
                "archive",
                "+refs/heads/main:refs/remotes/archive/main",
            ] => Ok(String::new()),
            [
                "log",
                "-1",
                "--format=%(trailers:key=Fork-Commit,unfold)",
                A | R,
            ] => Ok(trailers.clone()),
            _ => panic!("unexpected Git command {args:?}"),
        }
    }

    pub(super) async fn resolve_commit(&self, rev: &str) -> Result<String> {
        match self {
            Self::Real(ws) => ws.resolve_commit(rev).await,
            Self::Scripted(_) => {
                assert_eq!(rev, "refs/remotes/archive/main");
                Ok(A.into())
            }
        }
    }

    pub(super) async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        match self {
            Self::Real(ws) => ws.is_ancestor(ancestor, descendant).await,
            Self::Scripted(_) => {
                assert_eq!(descendant, M);
                assert!(matches!(ancestor, A | M | R));
                Ok(ancestor != R)
            }
        }
    }

    pub(super) async fn tree_of(&self, commit: &str) -> Result<String> {
        match self {
            Self::Real(ws) => ws.tree_of(commit).await,
            Self::Scripted(_) => {
                assert!(matches!(commit, R | M));
                Ok(TREE.into())
            }
        }
    }

    pub(super) async fn parents_of(&self, commit: &str) -> Result<Vec<String>> {
        match self {
            Self::Real(ws) => ws.parents_of(commit).await,
            Self::Scripted(_) => {
                assert_eq!(commit, R);
                Ok(vec![A.into(), M.into()])
            }
        }
    }
}

fn scripted(trailers: impl Into<String>) -> ReleaseWorkspace {
    ReleaseWorkspace {
        inner: Workspace::Scripted(trailers.into()),
    }
}

#[tokio::test]
async fn legacy_bootstrap_requires_absence_before_planning_either_write() {
    // Git filters out the adjacent Release-Attempt: 1 in both cases.
    let evaluate = |ws: ReleaseWorkspace| async move {
        evaluate_baseline(&ws, "alpha", A, M, None, None, Some("archive")).await
    };
    let err = evaluate(scripted("Fork-Commit: \n\n")).await.unwrap_err();
    assert!(
        err.to_string().contains("legacy bootstrap refused"),
        "{err}"
    );

    let state = evaluate(scripted("\n")).await.unwrap();
    assert_eq!(state.write_record.unwrap().baseline.as_deref(), Some(A));
    assert_eq!(state.update_public, Some((String::new(), A.into())));
}

#[tokio::test]
async fn lost_record_recovery_requires_exactly_one_valid_fork_commit() {
    let evaluate = |ws: ReleaseWorkspace| async move {
        evaluate_baseline(&ws, "alpha", R, M, Some(R), None, None).await
    };
    let err = evaluate(scripted("Fork-Commit:\n\n")).await.unwrap_err();
    assert!(
        err.to_string().contains("invalid Fork-Commit trailer"),
        "{err}"
    );

    let valid = format!("Fork-Commit: {M}\n");
    for output in [
        format!("{valid}Fork-Commit: \n\n"),
        format!("Fork-Commit:\n{valid}\n"),
    ] {
        let err = evaluate(scripted(output)).await.unwrap_err();
        assert!(
            err.to_string().contains("multiple Fork-Commit trailers"),
            "{err}"
        );
    }

    let state = evaluate(scripted(format!("{valid}\n"))).await.unwrap();
    let confirmed = state.write_record.unwrap().confirmed.unwrap();
    assert_eq!(confirmed.fork_commit, M);
    assert_eq!(confirmed.release_commit, R);
    assert_eq!(confirmed.history, History::Full);
    assert!(state.update_public.is_none());
}
