//! Activate reviewed repository configuration from the confirmed merge.

use hgl_ai_build_client::preflight::{self, BuilderMissingTools, OldReader};
use hgl_ai_build_client::recipe::Recipe;
use hgl_ai_bus::{Bus, MAX_VALUE_BYTES};

use crate::forge::Forge;
use crate::gate::LandedMerge;
use crate::lock::LandLock;
use crate::release::ReleaseLock;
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

    fn validate(self, repo: &str, text: &str) -> Result<Option<Recipe>> {
        match self {
            Self::Recipe => {
                let recipe =
                    Recipe::parse(text).map_err(|_| invalid("invalid landed build recipe"))?;
                if recipe.repo != repo {
                    return Err(invalid("landed build recipe names a different repository"));
                }
                Ok(Some(recipe))
            }
            Self::Release => {
                release::Config::parse(repo, text)?;
                Ok(None)
            }
        }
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

/// One active recipe revision written or confirmed by [`activate_recipes`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ActivatedRecipe {
    pub repo: String,
    pub key: String,
    pub revision: u64,
}

/// Result of commit-scoped recipe activation for one landed merge commit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RecipeActivation {
    pub source_repo: String,
    pub merge: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    pub unchanged: bool,
    pub imported: Vec<ActivatedRecipe>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_tools: Vec<BuilderMissingTools>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub old_readers: Vec<OldReader>,
}

async fn target_repos(settings: &Settings, bus: &Bus, repo: &str) -> Result<Vec<String>> {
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
    Ok(target_repos)
}

struct ActivationOutcome {
    main: Option<String>,
    imports: Vec<(String, String, u64)>,
    missing_tools: Vec<BuilderMissingTools>,
    old_readers: Vec<OldReader>,
}

#[derive(Clone, Copy, Default)]
pub struct RecipeOverrides {
    pub allow_missing: bool,
    pub allow_old_readers: bool,
}

#[derive(Clone, Copy)]
struct ActivationOptions {
    include_release: bool,
    overrides: RecipeOverrides,
}

struct PendingConfig {
    target_repo: String,
    key: String,
    bytes: Vec<u8>,
    active_revision: u64,
    unchanged_revision: Option<u64>,
    missing: Vec<BuilderMissingTools>,
}

async fn activate_configs<F: Forge>(
    forge: &F,
    settings: &Settings,
    bus: &Bus,
    lock: Option<&LandLock>,
    repo: &str,
    merge_sha: &str,
    options: ActivationOptions,
) -> Result<ActivationOutcome> {
    // The standalone hook supplies a bare SHA. Verify it before a contents 404 can
    // be interpreted as a missing recipe. The locked path has a confirmed LandedMerge.
    let mut parent = if options.include_release {
        None
    } else {
        Some(first_parent(forge, repo, merge_sha).await.map_err(|e| {
            let resolved = settings.resolved_repo(repo);
            let profile = hgl_ai_proto::redact::single_line(&resolved.profile_id, 80);
            invalid(format!(
                "cannot verify merge commit {merge_sha} in {} on {} profile {profile:?}: {e}",
                resolved.full_name(),
                resolved.provider.display_name()
            ))
        })?)
    };
    let mut last_main = None;
    let mut pending = Vec::new();
    let mut old_readers = Vec::new();
    let mut builders = None;
    let now = chrono::Utc::now().timestamp();
    let target_repos = target_repos(settings, bus, repo).await?;
    let configs = target_repos
        .into_iter()
        .map(|repo| (repo, ConfigFile::Recipe))
        .chain(
            options
                .include_release
                .then(|| (repo.to_string(), ConfigFile::Release)),
        );
    for (target_repo, config) in configs {
        let (path, key) = config.location(&target_repo);
        let Some(file) = forge.file_at(repo, &path, merge_sha).await? else {
            continue;
        };
        let parent = match &parent {
            Some(parent) => parent,
            None => parent.insert(first_parent(forge, repo, merge_sha).await?),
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
        last_main = Some(main.clone());
        if main != merge_sha
            && !forge
                .file_at(repo, &path, &main)
                .await?
                .is_some_and(|tip| tip.blob == file.blob)
        {
            superseded(forge, settings, repo, merge_sha, &main).await?;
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
        let unchanged_revision = active
            .as_ref()
            .filter(|entry| entry.value == bytes)
            .map(|entry| entry.revision);
        let validated = config.validate(&target_repo, text)?;
        let missing = match (unchanged_revision, validated) {
            // An already-active identical write is confirmation, including the landing
            // retry after an operator's explicit override.
            (Some(_), _) => Vec::new(),
            (None, Some(recipe)) => {
                if builders.is_none() {
                    builders = Some(bus.builders().await?);
                }
                let builders = builders.as_ref().unwrap();
                old_readers.extend(
                    preflight::check_readers(
                        &target_repo,
                        text,
                        builders,
                        now,
                        options.overrides.allow_old_readers,
                    )
                    .map_err(invalid)?,
                );
                preflight::missing_tools(&recipe, builders, now)
            }
            (None, None) => Vec::new(),
        };
        if !missing.is_empty() && !options.overrides.allow_missing {
            return Err(invalid(format!(
                "recipe {target_repo} was not activated; missing builder tools:\n{}\ninstall the missing tools or activate explicitly with --allow-missing",
                preflight::diagnostics(&missing)
            )));
        }
        pending.push(PendingConfig {
            target_repo,
            key,
            bytes,
            active_revision: active.map_or(0, |entry| entry.revision),
            unchanged_revision,
            missing,
        });
    }

    // Every changed recipe has passed preflight before the first KV write. Each write
    // still uses the revision observed above, so a concurrent activation fails its CAS.
    let mut imports = Vec::new();
    let mut missing_tools = Vec::new();
    for config in pending {
        if let Some(lock) = lock {
            lock.confirm("activating the landed repository configuration")
                .await?;
        }
        let revision = if let Some(revision) = config.unchanged_revision {
            if !bus
                .build_get(&config.key)
                .await?
                .is_some_and(|latest| latest.revision == revision)
            {
                return Err(hgl_ai_bus::BusError::Conflict {
                    key: config.key,
                    expected: revision,
                }
                .into());
            }
            revision
        } else if let Some(lock) = lock
            && config.key == release::config_key(repo)
        {
            lock.build_fence()?
                .update(bus, &config.key, &config.bytes, config.active_revision)
                .await?
        } else {
            bus.build_update(&config.key, &config.bytes, config.active_revision)
                .await?
        };
        imports.push((config.target_repo, config.key, revision));
        missing_tools.extend(config.missing);
    }
    Ok(ActivationOutcome {
        main: last_main,
        imports,
        missing_tools,
        old_readers,
    })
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
    let outcome = activate_configs(
        forge,
        settings,
        bus,
        Some(lock),
        repo,
        merge.merge(),
        ActivationOptions {
            include_release: true,
            overrides: RecipeOverrides::default(),
        },
    )
    .await?;
    Ok(outcome
        .imports
        .into_iter()
        .map(|(_, key, revision)| (key, revision))
        .collect())
}

/// Commit-scoped recipe activation for a landed `merge_sha` on `source_repo` (no `Release`
/// config and no landing lock). Shares target-repo discovery, `first_parent` blob comparison,
/// `config_main_head` / `superseded` guard, recipe validation, and CAS `bus.build_update`
/// with [`activate`]. Every changed pending recipe passes preflight before any write. Explicit
/// overrides for missing tools and old readers return those gaps for the
/// operator warning. Confirming identical active bytes does not re-gate a landing retry.
pub async fn activate_recipes<F: Forge>(
    forge: &F,
    settings: &Settings,
    bus: &Bus,
    source_repo: &str,
    merge_sha: &str,
    overrides: RecipeOverrides,
) -> Result<RecipeActivation> {
    hgl_ai_proto::build::check_repo(source_repo)
        .map_err(|e| invalid(format!("invalid repository name: {e}")))?;
    hgl_ai_proto::check_head(merge_sha)
        .map_err(|e| invalid(format!("invalid merge commit SHA: {e}")))?;
    let outcome = activate_configs(
        forge,
        settings,
        bus,
        None,
        source_repo,
        merge_sha,
        ActivationOptions {
            include_release: false,
            overrides,
        },
    )
    .await?;
    let imported: Vec<ActivatedRecipe> = outcome
        .imports
        .into_iter()
        .map(|(repo, key, revision)| ActivatedRecipe {
            repo,
            key,
            revision,
        })
        .collect();
    Ok(RecipeActivation {
        source_repo: source_repo.to_string(),
        merge: merge_sha.to_string(),
        main: outcome.main,
        unchanged: imported.is_empty(),
        imported,
        missing_tools: outcome.missing_tools,
        old_readers: outcome.old_readers,
    })
}
