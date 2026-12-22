//! What Git says of a head or a review base on one main. Commits never change, so a caller
//! that looks again keeps it (hgl-ai#3047). A failed read is not kept.
use std::path::Path;
use std::sync::Mutex;

use super::*;
use crate::forge::ChangedPath;

/// By main, then the head or base.
type Kept<T> = Mutex<BTreeMap<(String, String), T>>;

#[derive(Default)]
pub(crate) struct HeadGit {
    changes: Kept<Vec<ChangedPath>>,
    merges: Kept<Prediction>,
    on_main: Kept<bool>,
}

async fn keep<T: Clone>(
    kept: &Kept<T>,
    main: &str,
    commit: &str,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    let pair = (main.to_owned(), commit.to_owned());
    let found = kept
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pair)
        .cloned();
    if let Some(found) = found {
        return Ok(found);
    }
    let found = read.await?;
    kept.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pair, found.clone());
    Ok(found)
}

impl HeadGit {
    pub(super) async fn changes(
        &self,
        dir: &Path,
        main: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        keep(
            &self.changes,
            main,
            head,
            signoff::changes_in(dir, main, head),
        )
        .await
    }

    pub(super) async fn merge(&self, dir: &Path, main: &str, head: &str) -> Result<Prediction> {
        keep(
            &self.merges,
            main,
            head,
            history::merge_tree(dir, main, head),
        )
        .await
    }

    async fn on_main(&self, dir: &Path, main: &str, base: &str) -> Result<bool> {
        keep(&self.on_main, main, base, base_on_main(dir, base, main)).await
    }

    /// The review bases on `main`, and those that could not be read.
    pub(super) async fn bases_on_main(
        &self,
        dir: &Path,
        main: &str,
        evidence: &Evidence,
    ) -> (BTreeSet<String>, BTreeMap<String, String>) {
        let mut on_main = BTreeSet::new();
        let mut unread = BTreeMap::new();
        for base in review_bases(evidence) {
            match self.on_main(dir, main, base).await {
                Ok(true) => {
                    on_main.insert(base.clone());
                }
                Ok(false) => {}
                Err(e) => {
                    unread.insert(base.clone(), reason(&e));
                }
            }
        }
        (on_main, unread)
    }
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use super::*;
    use crate::testutil::forgejo::git::git;

    #[tokio::test]
    async fn a_second_look_reads_no_git_and_a_failed_read_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q", "-b", "main"]);
        let commit = |file: &str| {
            std::fs::write(repo.join(file), file).unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-q", "-m", file]);
            git(repo, &["rev-parse", "HEAD"])
        };
        let base = commit("a.txt");
        let main = commit("m.txt");
        git(repo, &["checkout", "-q", "-b", "side", &base]);
        let head = commit("s.txt");
        let held = repo.join(".git");
        let gone = held.join("gone");
        let kept = HeadGit::default();
        let look = async |at: &Path| {
            (
                kept.changes(at, &main, &head).await,
                kept.merge(at, &main, &head).await,
                kept.on_main(at, &main, &base).await,
            )
        };
        let (changes, merge, on_main) = look(&gone).await;
        assert!(changes.is_err() && merge.is_err() && on_main.is_err());
        for at in [&held, &gone] {
            let (changes, merge, on_main) = look(at).await;
            assert_eq!(changes.unwrap().len(), 1);
            assert!(matches!(merge.unwrap(), Prediction::Clean(_)));
            assert!(on_main.unwrap());
        }
        // Another main is another question.
        assert!(kept.merge(&gone, &base, &head).await.is_err());
    }
}
