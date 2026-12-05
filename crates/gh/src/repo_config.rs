//! Activate reviewed repository configuration from the confirmed merge.

use hgl_ai_build::recipe::Recipe;
use hgl_ai_bus::{Bus, MAX_VALUE_BYTES};

use crate::forge::Forge;
use crate::gate::LandedMerge;
use crate::lock::LandLock;
use crate::{Result, Settings, invalid, release};

#[derive(Clone, Copy)]
enum ConfigFile {
    Recipe,
    Release,
}

impl ConfigFile {
    fn location(self, repo: &str) -> (String, String) {
        match self {
            Self::Recipe => (
                format!("recipes/{repo}.toml"),
                hgl_ai_proto::build::recipe_key(repo),
            ),
            Self::Release => ("release.toml".into(), release::config_key(repo)),
        }
    }

    fn validate(self, repo: &str, text: &str) -> Result<()> {
        match self {
            Self::Recipe => {
                let recipe =
                    Recipe::parse(text).map_err(|_| invalid("invalid landed build recipe"))?;
                if recipe.repo != repo {
                    return Err(invalid("landed build recipe names a different repository"));
                }
            }
            Self::Release => {
                release::Config::parse(repo, text)?;
            }
        }
        Ok(())
    }
}

async fn first_parent<F: Forge>(forge: &F, repo: &str, merge: &str) -> Result<String> {
    forge
        .config_commit_parents(repo, merge)
        .await?
        .into_iter()
        .next()
        .filter(|parent| hgl_ai_proto::check_head(parent).is_ok())
        .ok_or_else(|| invalid("merge commit has no valid first parent"))
}

/// A different file may be a later change, or the forge may still show pre-merge main.
async fn superseded<F: Forge>(
    forge: &F,
    settings: &Settings,
    repo: &str,
    merge: &str,
    main: &str,
) -> Result<()> {
    if forge.moved_past(repo, merge, main).await? {
        return Ok(());
    }
    Err(invalid(format!(
        "{} main does not yet show the landed configuration",
        settings.resolved_repo(repo).provider.display_name()
    )))
}

/// Compare the merge against its first parent, then import only content still on main.
/// An hgl-ai merge also activates configured and currently active repositories' recipes
/// kept in its `recipes/` directory. Missing files leave existing hub configuration in place.
/// Every read is the repository's forge's (FORGE-13, #926).
pub(crate) async fn activate<F: Forge>(
    forge: &F,
    settings: &Settings,
    bus: &Bus,
    lock: &LandLock,
    repo: &str,
    merge: &LandedMerge,
) -> Result<Vec<(String, u64)>> {
    let mut parent = None;
    let mut imports = Vec::new();
    let mut target_repos = vec![repo.to_string()];
    if repo == "hgl-ai" {
        target_repos.extend(
            settings
                .repos
                .iter()
                .filter(|configured| *configured != repo)
                .cloned(),
        );
        for key in bus.build_keys("recipe.").await? {
            let active = &key["recipe.".len()..];
            if hgl_ai_proto::build::check_repo(active).is_ok()
                && !target_repos.iter().any(|repo| repo == active)
            {
                target_repos.push(active.to_string());
            }
        }
    }
    let configs = target_repos
        .into_iter()
        .map(|repo| (repo, ConfigFile::Recipe))
        .chain(std::iter::once((repo.to_string(), ConfigFile::Release)));
    for (target_repo, config) in configs {
        let (path, key) = config.location(&target_repo);
        let Some(file) = forge.file_at(repo, &path, merge.merge()).await? else {
            continue;
        };
        let parent = match &parent {
            Some(parent) => parent,
            None => parent.insert(first_parent(forge, repo, merge.merge()).await?),
        };
        if forge
            .file_at(repo, &path, parent)
            .await?
            .is_some_and(|old| old.blob == file.blob)
        {
            continue;
        }
        // Read the KV revision before checking main. A writer that wins while we
        // check the forge cannot then be overwritten from this snapshot.
        let active = bus.build_get(&key).await?;
        let main = forge.config_main_head(repo).await?;
        if main != merge.merge()
            && !forge
                .file_at(repo, &path, &main)
                .await?
                .is_some_and(|tip| tip.blob == file.blob)
        {
            superseded(forge, settings, repo, merge.merge(), &main).await?;
            continue;
        }
        let bytes = file.content;
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(invalid(format!(
                "{path} exceeds the configuration size limit"
            )));
        }
        let text =
            std::str::from_utf8(&bytes).map_err(|_| invalid(format!("{path} is not UTF-8")))?;
        config.validate(&target_repo, text)?;
        lock.confirm("activating the landed repository configuration")
            .await?;
        let revision = if let Some(entry) = active.as_ref().filter(|entry| entry.value == bytes) {
            // A retry may find the write already durable. Verify the revision is
            // still active before recording it as the result of this landing.
            if !bus
                .build_get(&key)
                .await?
                .is_some_and(|latest| latest.revision == entry.revision)
            {
                return Err(hgl_ai_bus::BusError::Conflict {
                    key,
                    expected: entry.revision,
                }
                .into());
            }
            entry.revision
        } else {
            bus.build_update(&key, &bytes, active.map_or(0, |entry| entry.revision))
                .await?
        };
        imports.push((key, revision));
    }
    Ok(imports)
}
