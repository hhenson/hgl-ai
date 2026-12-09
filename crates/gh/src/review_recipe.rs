//! Authorize and store a review recipe for a task's current Forge PR head.

use hgl_ai_build::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{ImportedRecipe, ReviewRecipe};
use hgl_ai_proto::task_tree::TaskFile;
use hgl_ai_proto::{Kind, Note};
use sha2::{Digest, Sha256};

use crate::exec::{GhCli, GhLaunch};
use crate::forge::{self, Forge};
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
    let (repo, revision) = store::recipe_import(writer, text, Some(repo), Some(&task.seat))
        .await
        .map_err(|e| e.to_string())?;
    Ok(ImportedRecipe { repo, revision })
}
