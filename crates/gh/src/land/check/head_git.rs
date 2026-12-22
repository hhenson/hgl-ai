//! What Git and the forge say of exact commits of one repository. Commits never change, so a
//! caller that looks again keeps it (hgl-ai#3047). A failed read is not kept.
use std::path::Path;
use std::sync::Mutex;

use super::*;
use crate::forge::ChangedPath;

/// By two commits, in the order they were asked for.
type Kept<T> = Mutex<BTreeMap<(String, String), T>>;

#[derive(Default)]
pub(crate) struct HeadGit {
    changes: Kept<Vec<ChangedPath>>,
    merges: Kept<Prediction>,
    on_main: Kept<bool>,
    pub(crate) compared: Compared,
}

/// The forge's comparisons. What a rule makes of them is not kept: policy, receipts and
/// holds are read fresh each time.
#[derive(Default)]
pub(crate) struct Compared {
    ancestry: Kept<bool>,
    unlanded: Kept<BTreeSet<String>>,
    files: Kept<Vec<String>>,
    changes: Kept<Vec<ChangedPath>>,
}

impl Compared {
    pub async fn is_ancestor(
        &self,
        forge: &impl Forge,
        repo: &str,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool> {
        let read = forge.is_ancestor(repo, ancestor, descendant);
        // `false` is also the answer for a commit the forge does not have yet.
        keep_if(&self.ancestry, ancestor, descendant, read, |yes| *yes).await
    }

    pub async fn unlanded_commits(
        &self,
        forge: &impl Forge,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<BTreeSet<String>> {
        let read = forge.unlanded_commits(repo, base, head);
        keep(&self.unlanded, base, head, read).await
    }

    pub async fn files(
        &self,
        forge: &impl Forge,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>> {
        let read = forge.compare_files(repo, base, head);
        keep(&self.files, base, head, read).await
    }

    pub async fn changes(
        &self,
        forge: &impl Forge,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        let read = forge.compare_changes(repo, base, head);
        keep(&self.changes, base, head, read).await
    }
}

async fn keep<T: Clone>(
    kept: &Kept<T>,
    from: &str,
    to: &str,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    keep_if(kept, from, to, read, |_| true).await
}

async fn keep_if<T: Clone>(
    kept: &Kept<T>,
    from: &str,
    to: &str,
    read: impl Future<Output = Result<T>>,
    lasting: impl Fn(&T) -> bool,
) -> Result<T> {
    let pair = (from.to_owned(), to.to_owned());
    let found = kept
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pair)
        .cloned();
    if let Some(found) = found {
        return Ok(found);
    }
    let found = read.await?;
    if lasting(&found) {
        kept.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pair, found.clone());
    }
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
