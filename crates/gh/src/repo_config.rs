//! Activate reviewed repository configuration from the confirmed merge.

use hgl_ai_build_client::preflight::{self, BuilderMissingTools, OldReader};
use hgl_ai_build_client::recipe::Recipe;
use hgl_ai_bus::{Bus, MAX_VALUE_BYTES};
use hgl_ai_proto::build::BuilderRecord;

use crate::forge::Forge;
use crate::gate::LandedMerge;
use crate::lock::LandLock;
use crate::progress::Progress;
use crate::release::ReleaseLock;
use crate::{Result, Settings, intent, invalid, release};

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

#[derive(Default)]
struct ActivationOutcome {
    main: Option<String>,
    imports: Vec<ActivatedRecipe>,
    release: Option<(String, u64)>,
    deferred: Vec<String>,
    missing_tools: Vec<BuilderMissingTools>,
    old_readers: Vec<OldReader>,
}

#[derive(Clone, Copy, Default)]
pub struct RecipeOverrides {
    pub allow_missing: bool,
    pub allow_old_readers: bool,
}

pub(crate) struct Landing<'a> {
    pub lock: &'a LandLock,
    pub number: u64,
    pub progress: &'a mut Progress,
}

enum ActivationMode<'a> {
    Landing(Landing<'a>),
    Standalone(RecipeOverrides),
}

struct PendingConfig {
    kind: ConfigFile,
    target_repo: String,
    key: String,
    bytes: Vec<u8>,
    active_revision: u64,
    unchanged_revision: Option<u64>,
    refusal: Option<String>,
}

impl PendingConfig {
    fn needs_recipe_write(&self) -> bool {
        matches!(self.kind, ConfigFile::Recipe) && self.unchanged_revision.is_none()
    }
}

// Leave room for the rest of the comment. Even with JSON escaping, both the
// CONFIG checkpoint and the frozen notification fit well below the KV limit.
const DEFERRAL_BYTES: usize = 48 * 1024;

fn deferred_lines(recipes: &[&PendingConfig]) -> Vec<String> {
    // Reserve the keys first, sharing the remaining space between the reasons.
    // Leave room for an explicit count if even the keys cannot all fit.
    let mut remaining = DEFERRAL_BYTES - 64;
    let overhead = recipes
        .iter()
        .map(|c| c.key.len() + "Recipe  not activated: .\n".len())
        .sum();
    let allowance = remaining.saturating_sub(overhead) / recipes.len();
    let mut lines = Vec::new();
    for config in recipes {
        let reason = config
            .refusal
            .as_deref()
            .unwrap_or("another recipe in this landing failed preflight");
        let line = if reason.len() <= allowance {
            format!("Recipe {} not activated: {reason}.", config.key)
        } else {
            let mut end = allowance.saturating_sub('…'.len_utf8());
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            format!("Recipe {} not activated: {}…", config.key, &reason[..end])
        };
        if line.len() + 1 > remaining {
            lines.push(format!(
                "{} more recipes not activated.",
                recipes.len() - lines.len()
            ));
            break;
        }
        remaining -= line.len() + 1;
        lines.push(line);
    }
    lines
}

fn deferral_reason(readers: &[OldReader], missing: &[BuilderMissingTools]) -> Option<String> {
    let readers = readers.iter().map(|gap| {
        format!(
            "builder {} (version {}) cannot read fields {}",
            gap.builder,
            gap.version,
            gap.fields.join(", ")
        )
    });
    let tools = missing.iter().map(|gap| {
        let tools = gap
            .missing
            .iter()
            .map(|tool| format!("tool:{}", tool.name))
            .collect::<Vec<_>>();
        format!("builder {} lacks {}", gap.builder, tools.join(", "))
    });
    let reason = readers.chain(tools).collect::<Vec<_>>().join(". ");
    (!reason.is_empty()).then(|| hgl_ai_proto::redact::single_line(&reason, 2048))
}

impl ActivationOutcome {
    /// Only standalone activation can override a refusal and report it as a warning.
    fn preflight(
        &mut self,
        mode: &ActivationMode<'_>,
        recipe: &Recipe,
        text: &str,
        builders: &[BuilderRecord],
        now: i64,
    ) -> Result<Option<String>> {
        let repo = &recipe.repo;
        let missing = preflight::missing_tools(recipe, builders, now);
        let ActivationMode::Standalone(overrides) = mode else {
            let readers = preflight::reader_gaps(repo, text, builders, now).map_err(invalid)?;
            return Ok(deferral_reason(&readers, &missing));
        };
        self.old_readers.extend(
            preflight::check_readers(repo, text, builders, now, overrides.allow_old_readers)
                .map_err(invalid)?,
        );
        if !missing.is_empty() && !overrides.allow_missing {
            return Err(invalid(format!(
                "recipe {repo} was not activated; missing builder tools:\n{}\ninstall the missing tools or activate explicitly with --allow-missing",
                preflight::diagnostics(&missing)
            )));
        }
        self.missing_tools.extend(missing);
        Ok(None)
    }
}

async fn activate_configs<F: Forge>(
    forge: &F,
    settings: &Settings,
    bus: &Bus,
    repo: &str,
    merge_sha: &str,
    mode: ActivationMode<'_>,
) -> Result<ActivationOutcome> {
    let lock = match &mode {
        ActivationMode::Landing(landing) => Some(landing.lock),
        ActivationMode::Standalone(_) => None,
    };
    // The standalone hook supplies a bare SHA. Verify it before a contents 404 can
    // be interpreted as a missing recipe. The locked path has a confirmed LandedMerge.
    let mut parent = if lock.is_some() {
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
    let mut outcome = ActivationOutcome::default();
    let mut pending = Vec::new();
    let mut builders = None;
    let now = chrono::Utc::now().timestamp();
    let target_repos = target_repos(settings, bus, repo).await?;
    let configs = target_repos
        .into_iter()
        .map(|repo| (repo, ConfigFile::Recipe))
        .chain(lock.map(|_| (repo.to_string(), ConfigFile::Release)));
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
        outcome.main = Some(main.clone());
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
        let refusal = match (unchanged_revision, validated) {
            // An already-active identical write is confirmation, including the landing
            // retry after an operator's explicit override.
            (Some(_), _) | (None, None) => None,
            (None, Some(recipe)) => {
                if builders.is_none() {
                    builders = Some(bus.builders().await?);
                }
                outcome.preflight(&mode, &recipe, text, builders.as_ref().unwrap(), now)?
            }
        };
        pending.push(PendingConfig {
            kind: config,
            target_repo,
            key,
            bytes,
            active_revision: active.map_or(0, |entry| entry.revision),
            unchanged_revision,
            refusal,
        });
    }

    // Finish every read and validation before deciding for the whole recipe set.
    // The release configuration remains independent of builder compatibility.
    if let ActivationMode::Landing(landing) = mode {
        let p = landing.progress;
        // An identical recipe still needs a revision recheck that can fail after a write.
        let recipe_count = pending
            .iter()
            .filter(|c| matches!(c.kind, ConfigFile::Recipe))
            .count();
        let recipes: Vec<_> = pending.iter().filter(|c| c.needs_recipe_write()).collect();
        if let Some((key, reason)) = recipes
            .iter()
            .find_map(|c| c.refusal.as_ref().map(|reason| (&c.key, reason)))
        {
            if p.recipe_writes_started {
                return Err(invalid(format!(
                    "recipe activation already started; cannot defer {key}: {reason}"
                )));
            }
            outcome.deferred = deferred_lines(&recipes);
        } else if !p.recipe_writes_started && !recipes.is_empty() && recipe_count > 1 {
            // Fence the decision before the first CAS. A crash after any write must
            // not let a new builder turn a partially applied set into a deferral.
            p.recipe_writes_started = true;
            intent::step(bus, landing.lock, repo, landing.number, p).await?;
        }
    }
    for config in pending {
        let is_release = matches!(config.kind, ConfigFile::Release);
        if !outcome.deferred.is_empty() && config.needs_recipe_write() {
            continue;
        }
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
            && is_release
        {
            lock.build_fence()?
                .update(bus, &config.key, &config.bytes, config.active_revision)
                .await?
        } else {
            bus.build_update(&config.key, &config.bytes, config.active_revision)
                .await?
        };
        if is_release {
            outcome.release = Some((config.key, revision));
        } else {
            outcome.imports.push(ActivatedRecipe {
                repo: config.target_repo,
                key: config.key,
                revision,
            });
        }
    }
    Ok(outcome)
}

pub(crate) enum LandingRecipes {
    Activated(Vec<(String, u64)>),
    Unchanged,
    Deferred(Vec<String>),
}

/// Compare the merge against its first parent, then import only content still on main.
/// An hgl-ai merge also activates configured and currently active repositories' recipes
/// kept in its `recipes/` directory. Missing files leave existing hub configuration in place.
/// Every read is the repository's forge's (FORGE-13, #926).
pub(crate) async fn activate<F: Forge>(
    forge: &F,
    settings: &Settings,
    bus: &Bus,
    landing: Landing<'_>,
    repo: &str,
    merge: &LandedMerge,
) -> Result<(LandingRecipes, Option<(String, u64)>)> {
    let outcome = activate_configs(
        forge,
        settings,
        bus,
        repo,
        merge.merge(),
        ActivationMode::Landing(landing),
    )
    .await?;
    let recipes = if !outcome.deferred.is_empty() {
        LandingRecipes::Deferred(outcome.deferred)
    } else if outcome.imports.is_empty() {
        LandingRecipes::Unchanged
    } else {
        LandingRecipes::Activated(
            outcome
                .imports
                .into_iter()
                .map(|r| (r.key, r.revision))
                .collect(),
        )
    };
    Ok((recipes, outcome.release))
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
        source_repo,
        merge_sha,
        ActivationMode::Standalone(overrides),
    )
    .await?;
    Ok(RecipeActivation {
        source_repo: source_repo.to_string(),
        merge: merge_sha.to_string(),
        main: outcome.main,
        unchanged: outcome.imports.is_empty(),
        imported: outcome.imports,
        missing_tools: outcome.missing_tools,
        old_readers: outcome.old_readers,
    })
}
