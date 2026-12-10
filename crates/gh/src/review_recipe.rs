//! Authorize and store a review recipe: a task's current Forge PR head, or a named pull
//! request at a commit of its branch (hgl-ai#1550).

use hgl_ai_build::store::{self, ReviewSource};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{ImportedRecipe, ReviewRecipe};
use hgl_ai_proto::task_tree::TaskFile;
use hgl_ai_proto::{Kind, Note, Seat};
use sha2::{Digest, Sha256};

use crate::exec::{GhCli, GhLaunch};
use crate::forge::{self, Forge, PullSource};
use crate::{Settings, task_pr::task_branch_head};

/// Check a bridge-authenticated task against its signed handoff and the current Forge PR.
pub async fn import(
    notes: &Bus,
    writer: &Bus,
    settings: &Settings,
    assigners: &[String],
    task: &TaskFile,
    draft: ReviewRecipe,
) -> Result<ImportedRecipe, String> {
    if task.review {
        return Err("review recipe imports need an assigned implementor task".into());
    }
    let branch = task
        .branch
        .as_deref()
        .ok_or("the task has no assigned branch")?;
    let seq = task
        .handoff_seq
        .or(task.seq)
        .ok_or("the task has no signed handoff")?;
    let note = notes
        .signed_note(seq, assigners)
        .await
        .map_err(|_| "could not read the task handoff")?;
    if !note.is_some_and(|note| handoff_matches(&note, task, branch)) {
        return Err("the task handoff was not signed by a trusted assigner for this seat".into());
    }
    if settings.github_serves(&task.repo) {
        return Err("seat review imports require a Forge repository".into());
    }
    let gh = GhCli {
        launch: GhLaunch::NoGithub,
        ..GhCli::default()
    };
    let forge = forge::for_repo(&gh, settings, &task.repo)
        .map_err(|_| "could not connect to the task's Forge repository")?;
    publish(
        &forge,
        settings.owner_for(&task.repo),
        writer,
        task,
        branch,
        draft,
    )
    .await
}

fn handoff_matches(note: &Note, task: &TaskFile, branch: &str) -> bool {
    matches!(note.kind, Kind::Assign | Kind::Sendback)
        && note.recipient == task.seat
        && note.repo.as_deref() == Some(&task.repo)
        && note.issue == task.issue
        && note.branch.as_deref().is_none_or(|name| name == branch)
}

async fn publish(
    forge: &impl Forge,
    owner: &str,
    writer: &Bus,
    task: &TaskFile,
    branch: &str,
    draft: ReviewRecipe,
) -> Result<ImportedRecipe, String> {
    let repo = &task.repo;
    if draft
        .repo
        .as_ref()
        .is_some_and(|requested| requested != repo)
        || hgl_ai_proto::build::check_repo(repo).is_err()
    {
        return Err("review recipe must be for the assigned task repository".into());
    }
    if hgl_ai_proto::check_head(&draft.head).is_err() {
        return Err("review recipe needs a full commit ID".into());
    }
    let require_current_head = async || {
        let head = task_branch_head(forge, owner, repo, task.issue, branch)
            .await
            .map_err(|_| "could not verify the task's Forge pull request")?
            .ok_or("the task has no open Forge pull request for its assigned branch")?;
        if head != draft.head {
            return Err("the checkout is not at the current Forge pull request head");
        }
        Ok(())
    };
    require_current_head().await?;
    let file = forge
        .file_at(repo, &format!("recipes/{repo}.toml"), &draft.head)
        .await
        .map_err(|_| "could not read the recipe at the Forge pull request head")?
        .ok_or("the Forge pull request head has no recipe for this repository")?;
    if file.content.len() > hgl_ai_bus::MAX_VALUE_BYTES
        || hex::encode(Sha256::digest(&file.content)) != draft.digest
    {
        return Err(
            "the submitted file must match the recipe at the Forge pull request head".into(),
        );
    }
    let text = std::str::from_utf8(&file.content).map_err(|_| "the Forge recipe is not UTF-8")?;
    // Check again after the immutable file read, immediately before publishing it.
    require_current_head().await?;
    let source = ReviewSource {
        head: &draft.head,
        pr: None,
        source_repo: None,
    };
    let (repo, revision) = store::review_import(writer, text, repo, &task.seat, source)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ImportedRecipe { repo, revision })
}

/// A review recipe named by its pull request and a commit on it (hgl-ai#1550): no
/// checkout is needed, the recipe is read from the forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRecipe {
    /// Repository whose recipe will be staged.
    pub repo: String,
    /// Repository containing the pull request, when different from `repo`.
    pub source_repo: Option<String>,
    pub pr: u64,
    pub head: String,
}

impl PrRecipe {
    pub fn source_repo(&self) -> &str {
        self.source_repo.as_deref().unwrap_or(&self.repo)
    }
}

/// The forge reads [`read_pr_recipe`] makes.
pub trait PrReads: Sync {
    fn pull(&self, repo: &str, pr: u64) -> impl Future<Output = Result<PullSource, String>> + Send;
    fn main_head(&self, repo: &str) -> impl Future<Output = Result<String, String>> + Send;
    /// Whether `ancestor` is `descendant` or one of its ancestors.
    fn is_ancestor(
        &self,
        repo: &str,
        ancestor: &str,
        descendant: &str,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    /// `recipes/<repo>.toml` at `head` in `source_repo`, or `None` when absent.
    fn recipe_at(
        &self,
        source_repo: &str,
        repo: &str,
        head: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, String>> + Send;
}

impl<F: Forge> PrReads for F {
    async fn pull(&self, repo: &str, pr: u64) -> Result<PullSource, String> {
        self.pull_source(repo, pr)
            .await
            .map_err(|_| format!("could not read pull request #{pr} from the forge"))
    }

    async fn main_head(&self, repo: &str) -> Result<String, String> {
        Forge::main_head(self, repo)
            .await
            .map_err(|_| "could not read main from the forge".into())
    }

    async fn is_ancestor(
        &self,
        repo: &str,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, String> {
        Forge::is_ancestor(self, repo, ancestor, descendant)
            .await
            .map_err(|_| format!("could not find {ancestor} on the forge"))
    }

    async fn recipe_at(
        &self,
        source_repo: &str,
        repo: &str,
        head: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        self.file_at(source_repo, &format!("recipes/{repo}.toml"), head)
            .await
            .map(|file| file.map(|file| file.content))
            .map_err(|_| "could not read the recipe from the forge".into())
    }
}

/// Read `recipes/<repo>.toml` at `request.head` in the recipe-source repository owned by
/// `owner`. The head must be open pull request `request.pr`'s current head or an earlier
/// commit of its branch that `main` does not have.
pub async fn read_pr_recipe(
    forge: &impl PrReads,
    owner: &str,
    request: &PrRecipe,
) -> Result<String, String> {
    let PrRecipe { repo, pr, head, .. } = request;
    let source_repo = request.source_repo();
    let pr = *pr;
    if hgl_ai_proto::build::check_repo(repo).is_err()
        || hgl_ai_proto::build::check_repo(source_repo).is_err()
    {
        return Err("invalid repository name".into());
    }
    if pr == 0 {
        return Err("invalid pull request number".into());
    }
    if hgl_ai_proto::check_head(head).is_err() {
        return Err("a pull request's review recipe needs its full 40-character head".into());
    }
    require_on_pull(forge, owner, source_repo, pr, head).await?;
    let content = forge
        .recipe_at(source_repo, repo, head)
        .await?
        .ok_or_else(|| format!("{head} has no recipes/{repo}.toml"))?;
    if content.len() > hgl_ai_bus::MAX_VALUE_BYTES {
        return Err("the recipe is over the hub's size limit".into());
    }
    let text = String::from_utf8(content).map_err(|_| "the recipe is not UTF-8".to_string())?;
    // The file at a commit cannot change, but the pull request can close or drop the
    // commit meanwhile: check again immediately before the caller stores it.
    require_on_pull(forge, owner, source_repo, pr, head).await?;
    Ok(text)
}

/// `head` is a commit of open pull request `pr` of `owner/repo`.
async fn require_on_pull(
    forge: &impl PrReads,
    owner: &str,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<(), String> {
    let pull = forge.pull(repo, pr).await?;
    if pull.number != pr {
        return Err(format!(
            "the forge answered for another pull request than #{pr}"
        ));
    }
    if pull.state != "open" {
        return Err(format!("pull request #{pr} is not open"));
    }
    if pull
        .head_repo
        .as_deref()
        .is_some_and(|source| !source.eq_ignore_ascii_case(&format!("{owner}/{repo}")))
    {
        return Err(format!(
            "pull request #{pr}'s branch is in another repository"
        ));
    }
    if pull.head != head {
        let on_branch = forge.is_ancestor(repo, head, &pull.head).await?;
        let on_main = on_branch && {
            let main = forge.main_head(repo).await?;
            forge.is_ancestor(repo, head, &main).await?
        };
        if !on_branch || on_main {
            return Err(format!("{head} is not a commit of pull request #{pr}"));
        }
    }
    Ok(())
}

/// Stage the recipe [`read_pr_recipe`] reads as a review revision recording `seat`, the
/// full head and the pull request. Never the active recipe: activation stays with the
/// post-merge `build recipe activate`.
pub async fn stage_pr(
    forge: &impl PrReads,
    owner: &str,
    writer: &Bus,
    seat: &Seat,
    request: &PrRecipe,
) -> Result<ImportedRecipe, String> {
    let text = read_pr_recipe(forge, owner, request).await?;
    let source_repo = request.source_repo();
    let source = ReviewSource {
        head: &request.head,
        pr: Some(request.pr),
        source_repo: (source_repo != request.repo).then_some(source_repo),
    };
    let (repo, revision) = store::review_import(writer, &text, &request.repo, seat, source)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ImportedRecipe { repo, revision })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECIPE: &str = "repo = 'demo'\n[[step]]\nname = 't'\nrun = 'true'\n";

    fn sha(c: char) -> String {
        c.to_string().repeat(40)
    }

    /// PR 41's branch is `b` then `c` (its head) on top of `a`, which is on main.
    struct Fixture {
        pull: PullSource,
        main: String,
        recipe: Option<Vec<u8>>,
        /// The pull request once the recipe was read, when it changed meanwhile.
        after_read: Option<PullSource>,
        read: std::sync::atomic::AtomicBool,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                pull: PullSource {
                    number: 41,
                    state: "open".into(),
                    branch: "codex/q1-recipe".into(),
                    head: sha('c'),
                    head_repo: Some("fixture/demo".into()),
                },
                main: sha('a'),
                recipe: Some(RECIPE.as_bytes().to_vec()),
                after_read: None,
                read: Default::default(),
            }
        }
    }

    impl PrReads for Fixture {
        async fn pull(&self, _repo: &str, pr: u64) -> Result<PullSource, String> {
            let pull = match &self.after_read {
                Some(after) if self.read.load(std::sync::atomic::Ordering::SeqCst) => after,
                _ => &self.pull,
            };
            Ok(PullSource {
                number: if pr == 41 { 41 } else { pr + 1 },
                ..pull.clone()
            })
        }

        async fn main_head(&self, _repo: &str) -> Result<String, String> {
            Ok(self.main.clone())
        }

        async fn is_ancestor(
            &self,
            _: &str,
            ancestor: &str,
            descendant: &str,
        ) -> Result<bool, String> {
            let history = |tip: &str| match tip.chars().next() {
                Some('c') => vec![sha('a'), sha('b'), sha('c')],
                Some('a') => vec![sha('a')],
                _ => vec![],
            };
            if ancestor.starts_with('e') {
                return Err(format!("could not find {ancestor} on the forge"));
            }
            Ok(history(descendant).iter().any(|commit| commit == ancestor))
        }

        async fn recipe_at(
            &self,
            _source_repo: &str,
            _repo: &str,
            _head: &str,
        ) -> Result<Option<Vec<u8>>, String> {
            self.read.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(self.recipe.clone())
        }
    }

    #[tokio::test]
    async fn a_pull_request_closed_or_moved_off_the_head_during_the_read_is_refused() {
        // Closed while the recipe was read.
        let mut forge = Fixture::new();
        forge.after_read = Some(PullSource {
            state: "closed".into(),
            ..forge.pull.clone()
        });
        let closed = read(&forge, 41, &sha('c')).await.unwrap_err();
        assert!(closed.contains("is not open"), "{closed}");
        // Force-pushed to another branch tip that no longer holds the head.
        let mut forge = Fixture::new();
        forge.after_read = Some(PullSource {
            head: sha('d'),
            ..forge.pull.clone()
        });
        let moved = read(&forge, 41, &sha('c')).await.unwrap_err();
        assert!(
            moved.contains("is not a commit of pull request #41"),
            "{moved}"
        );
        // A push on top of the head keeps it on the branch.
        let mut forge = Fixture::new();
        forge.pull.head = sha('b');
        forge.after_read = Some(PullSource {
            head: sha('c'),
            ..forge.pull.clone()
        });
        assert_eq!(read(&forge, 41, &sha('b')).await.unwrap(), RECIPE);
    }

    fn request(pr: u64, head: &str) -> PrRecipe {
        PrRecipe {
            repo: "demo".into(),
            source_repo: None,
            pr,
            head: head.into(),
        }
    }

    async fn read(forge: &Fixture, pr: u64, head: &str) -> Result<String, String> {
        read_pr_recipe(forge, "fixture", &request(pr, head)).await
    }

    #[tokio::test]
    async fn the_current_head_or_an_earlier_branch_commit_reads_the_recipe() {
        let forge = Fixture::new();
        assert_eq!(read(&forge, 41, &sha('c')).await.unwrap(), RECIPE);
        assert_eq!(read(&forge, 41, &sha('b')).await.unwrap(), RECIPE);
    }

    #[tokio::test]
    async fn a_head_not_on_the_pull_requests_branch_is_refused() {
        let forge = Fixture::new();
        // On main, not the branch's own commit.
        let on_main = read(&forge, 41, &sha('a')).await.unwrap_err();
        assert!(
            on_main.contains("is not a commit of pull request #41"),
            "{on_main}"
        );
        // Another branch's commit.
        let other = read(&forge, 41, &sha('d')).await.unwrap_err();
        assert!(
            other.contains("is not a commit of pull request #41"),
            "{other}"
        );
        // Unknown to the forge.
        let unknown = read(&forge, 41, &sha('e')).await.unwrap_err();
        assert!(unknown.contains("could not find"), "{unknown}");
    }

    #[tokio::test]
    async fn a_short_head_bad_number_or_bad_repository_is_refused_before_the_forge() {
        let forge = Fixture::new();
        for (pr, head) in [(41, &sha('c')[..12]), (41, "HEAD"), (0, &sha('c'))] {
            assert!(read(&forge, pr, head).await.is_err(), "{pr} {head}");
        }
        let mut bad = request(41, &sha('c'));
        bad.repo = "../demo".into();
        assert!(read_pr_recipe(&forge, "fixture", &bad).await.is_err());
        let mut bad = request(41, &sha('c'));
        bad.source_repo = Some("../demo".into());
        assert!(read_pr_recipe(&forge, "fixture", &bad).await.is_err());
        let full = read(&forge, 41, &sha('c')[..39]).await.unwrap_err();
        assert!(full.contains("full 40-character head"), "{full}");
    }

    #[tokio::test]
    async fn a_closed_mismatched_or_forked_pull_request_is_refused() {
        let mut forge = Fixture::new();
        let mismatch = read(&forge, 42, &sha('c')).await.unwrap_err();
        assert!(mismatch.contains("another pull request"), "{mismatch}");
        forge.pull.head_repo = Some("someone/demo".into());
        let fork = read(&forge, 41, &sha('c')).await.unwrap_err();
        assert!(fork.contains("another repository"), "{fork}");
        forge.pull.head_repo = None;
        assert!(read(&forge, 41, &sha('c')).await.is_ok());
        forge.pull.state = "closed".into();
        let closed = read(&forge, 41, &sha('c')).await.unwrap_err();
        assert!(closed.contains("is not open"), "{closed}");
    }

    #[tokio::test]
    async fn a_missing_oversized_or_non_utf8_recipe_is_refused() {
        let mut forge = Fixture::new();
        forge.recipe = None;
        let missing = read(&forge, 41, &sha('c')).await.unwrap_err();
        assert!(missing.contains("has no recipes/demo.toml"), "{missing}");
        forge.recipe = Some(vec![b'#'; hgl_ai_bus::MAX_VALUE_BYTES + 1]);
        assert!(
            read(&forge, 41, &sha('c'))
                .await
                .unwrap_err()
                .contains("size limit")
        );
        forge.recipe = Some(vec![0xff, 0xfe]);
        assert!(
            read(&forge, 41, &sha('c'))
                .await
                .unwrap_err()
                .contains("UTF-8")
        );
    }
}
