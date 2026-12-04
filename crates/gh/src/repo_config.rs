//! Activate reviewed repository configuration from the confirmed merge.

use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_build::recipe::Recipe;
use hgl_ai_bus::{Bus, MAX_VALUE_BYTES};
use serde::Deserialize;
use serde_json::Value;

use crate::exec::Gh;
use crate::gate::LandedMerge;
use crate::lock::LandLock;
use crate::{Error, Result, Settings, invalid, release};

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

#[derive(Deserialize)]
struct File {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
    encoding: String,
    content: String,
}

async fn file_at<G: Gh>(gh: &G, full: &str, path: &str, at: &str) -> Result<Option<File>> {
    let endpoint = format!("repos/{full}/contents/{path}?ref={at}");
    // GitHub's base64 content has line breaks, which JSON escapes.
    let response = match gh.read_bounded(&endpoint, false, 2 * MAX_VALUE_BYTES).await {
        Err(Error::BoundedReadNotFound) => return Ok(None),
        other => other?,
    };
    let file: File = serde_json::from_str(&response)
        .map_err(|_| invalid(format!("invalid GitHub file response for {path}")))?;
    if file.kind != "file"
        || file.encoding != "base64"
        || hgl_ai_proto::check_head(&file.sha).is_err()
    {
        return Err(invalid(format!(
            "expected a GitHub file with base64 content for {path}"
        )));
    }
    Ok(Some(file))
}

async fn first_parent<G: Gh>(gh: &G, full: &str, merge: &str) -> Result<String> {
    let path = format!("repos/{full}/git/commits/{merge}");
    let response = gh.read_bounded(&path, false, MAX_VALUE_BYTES).await?;
    let commit: Value = serde_json::from_str(&response)
        .map_err(|_| invalid("invalid GitHub merge commit response"))?;
    commit["parents"][0]["sha"]
        .as_str()
        .filter(|parent| hgl_ai_proto::check_head(parent).is_ok())
        .map(str::to_owned)
        .ok_or_else(|| invalid("GitHub merge commit has no valid first parent"))
}

pub(crate) async fn main_head<G: Gh>(gh: &G, full: &str) -> Result<String> {
    let path = format!("repos/{full}/git/ref/heads/main");
    main_head_at(gh, &path).await
}

pub(crate) async fn main_head_at<G: Gh>(gh: &G, path: &str) -> Result<String> {
    let response = gh.read_bounded(path, false, 16 << 10).await?;
    let reference: Value = serde_json::from_str(&response)
        .map_err(|_| invalid("invalid GitHub main reference response"))?;
    reference["object"]["sha"]
        .as_str()
        .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
        .map(str::to_owned)
        .ok_or_else(|| invalid("GitHub main reference has no valid commit"))
}

/// A different file may be a later change, or GitHub may still show pre-merge main.
async fn superseded<G: Gh>(gh: &G, full: &str, merge: &str, main: &str) -> Result<()> {
    let path = format!("repos/{full}/compare/{merge}...{main}?per_page=1");
    let response = gh.read_bounded(&path, false, 4 * MAX_VALUE_BYTES).await?;
    let compare: Value = serde_json::from_str(&response)
        .map_err(|_| invalid("invalid GitHub main comparison response"))?;
    match compare["status"].as_str() {
        Some("ahead" | "diverged") => Ok(()),
        Some("behind" | "identical") => Err(invalid(
            "GitHub main does not yet show the landed configuration",
        )),
        _ => Err(invalid("invalid GitHub main comparison status")),
    }
}

/// Compare the merge against its first parent, then import only content still on main.
/// An hgl-ai merge also activates configured and currently active repositories' recipes
/// kept in its `recipes/` directory. Missing files leave existing hub configuration in place.
pub(crate) async fn activate<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    lock: &LandLock,
    repo: &str,
    merge: &LandedMerge,
) -> Result<Vec<(String, u64)>> {
    let full = settings.full(repo);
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
        let Some(file) = file_at(gh, &full, &path, merge.merge()).await? else {
            continue;
        };
        let parent = match &parent {
            Some(parent) => parent,
            None => parent.insert(first_parent(gh, &full, merge.merge()).await?),
        };
        if file_at(gh, &full, &path, parent)
            .await?
            .is_some_and(|old| old.sha == file.sha)
        {
            continue;
        }
        // Read the KV revision before checking main. A writer that wins while we
        // check GitHub cannot then be overwritten from this snapshot.
        let active = bus.build_get(&key).await?;
        let main = main_head(gh, &full).await?;
        if main != merge.merge()
            && !file_at(gh, &full, &path, &main)
                .await?
                .is_some_and(|tip| tip.sha == file.sha)
        {
            superseded(gh, &full, merge.merge(), &main).await?;
            continue;
        }
        let bytes = STANDARD
            .decode(file.content.replace('\n', ""))
            .map_err(|_| invalid(format!("invalid file encoding for {path}")))?;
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
