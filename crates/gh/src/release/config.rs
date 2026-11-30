use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Result, invalid};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    release: Vec<Release>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    name: Option<String>,
    version: Version,
    trigger: Trigger,
    #[serde(default)]
    target: Vec<Target>,
}

#[derive(Debug, Deserialize)]
struct Version {
    source: Source,
    scheme: Scheme,
    tag: String,
    // Adapter-specific inputs are checked when the adapter is selected for execution.
    #[serde(flatten)]
    _inputs: toml::Table,
}

#[derive(Debug, Deserialize)]
struct Trigger {
    kind: TriggerKind,
    #[serde(flatten)]
    _inputs: toml::Table,
}

#[derive(Debug, Deserialize)]
struct Target {
    name: String,
    kind: TargetKind,
    #[serde(flatten)]
    _inputs: toml::Table,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum Source {
    CargoWorkspace,
    GradleProperties,
    PluginXml,
    File,
    Script,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum Scheme {
    #[serde(rename = "year.month.count")]
    YearMonthCount,
    Semver,
    Script,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum TriggerKind {
    Tag,
    WorkflowDispatch,
    None,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum TargetKind {
    GithubRelease,
    HomebrewTap,
    JetbrainsMarketplace,
    Script,
}

impl Config {
    pub(crate) fn parse(repo: &str, text: &str) -> Result<Self> {
        // TOML diagnostics can quote arbitrary source lines.
        let config: Self = toml::from_str(text).map_err(|_| invalid("invalid release.toml"))?;
        let valid_name = |name: &str| hgl_ai_proto::build::check_repo(name).is_ok();
        let mut releases = BTreeSet::new();
        if config.release.is_empty() {
            return Err(invalid("release.toml needs at least one release"));
        }
        for release in &config.release {
            let name = release.name.as_deref().unwrap_or(repo);
            if !valid_name(name) || !releases.insert(name) {
                return Err(invalid("release names must be valid and unique"));
            }
            if !release.version.tag.contains("{version}") {
                return Err(invalid("release tag template needs {version}"));
            }
            let mut targets = BTreeSet::new();
            if release
                .target
                .iter()
                .any(|t| !valid_name(&t.name) || !targets.insert(&t.name))
            {
                return Err(invalid("release target names must be valid and unique"));
            }
        }
        Ok(config)
    }
}

pub fn config_key(repo: &str) -> String {
    format!("release.{}", hgl_ai_proto::repo_key(repo))
}

/// Import a release configuration explicitly, or validate it in a dry run.
pub async fn import_config(
    bus: &Bus,
    repo: &str,
    text: &str,
    dry_run: bool,
) -> Result<Option<u64>> {
    hgl_ai_proto::build::check_repo(repo).map_err(|_| invalid("invalid repository name"))?;
    Config::parse(repo, text)?;
    if dry_run {
        return Ok(None);
    }
    Ok(Some(
        bus.build_put(&config_key(repo), text.as_bytes()).await?,
    ))
}

/// Resolve a named release from the active import and display its selected adapters.
pub async fn plan(bus: &Bus, repo: &str, name: Option<&str>) -> Result<Value> {
    hgl_ai_proto::build::check_repo(repo).map_err(|_| invalid("invalid repository name"))?;
    let entry = bus
        .build_get(&config_key(repo))
        .await?
        .ok_or_else(|| invalid(format!("no imported release configuration for {repo}")))?;
    let text =
        std::str::from_utf8(&entry.value).map_err(|_| invalid("release.toml is not UTF-8"))?;
    let config = Config::parse(repo, text)?;
    let release = config
        .release
        .iter()
        .find(|r| r.name.as_deref().unwrap_or(repo) == name.unwrap_or(repo))
        .ok_or_else(|| invalid("select a configured release with REPO:NAME"))?;
    let targets: Vec<Value> = release
        .target
        .iter()
        .map(|t| json!({"name": t.name, "kind": t.kind}))
        .collect();
    Ok(json!({
        "repo": repo,
        "release": release.name.as_deref().unwrap_or(repo),
        "revision": entry.revision,
        "version": { "source": release.version.source, "scheme": release.version.scheme },
        "trigger": release.trigger.kind,
        "targets": targets,
    }))
}
