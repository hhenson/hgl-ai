use std::collections::BTreeSet;

use hgl_ai_bus::{Bus, BusError};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Result, bump, invalid};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    release: Vec<Entry>,
}

/// Configurations with explicit version files can compute a candidate at a Git commit.
#[derive(Debug, Deserialize)]
#[serde(try_from = "toml::Table")]
pub enum Entry {
    Sources(bump::Release),
    Adapters(AdapterRelease),
}

impl TryFrom<toml::Table> for Entry {
    type Error = toml::de::Error;

    fn try_from(table: toml::Table) -> std::result::Result<Self, Self::Error> {
        // An invalid explicit source must never fall back to a declaration-only preview.
        if table
            .get("version")
            .and_then(|v| v.get("sources"))
            .is_some()
        {
            table.try_into().map(Self::Sources)
        } else {
            table.try_into().map(Self::Adapters)
        }
    }
}

impl Entry {
    fn name<'a>(&'a self, repo: &'a str) -> &'a str {
        match self {
            Self::Sources(r) => r.name(repo),
            Self::Adapters(r) => r.name.as_deref().unwrap_or(repo),
        }
    }

    pub fn summary(&self, repo: &str, revision: u64) -> Value {
        let (version, trigger, targets) = match self {
            Self::Adapters(r) => (
                json!({"source": r.version.source, "scheme": r.version.scheme}),
                json!(r.trigger.kind),
                r.target
                    .iter()
                    .map(|t| json!({"name": t.name, "kind": t.kind}))
                    .collect::<Vec<_>>(),
            ),
            Self::Sources(r) => (
                json!({"source": r.version.sources[0].kind(), "scheme": r.version.scheme}),
                json!(r.trigger.kind),
                r.targets
                    .iter()
                    .map(|t| json!({"name": t.name(), "kind": t.kind()}))
                    .collect(),
            ),
        };
        json!({"repo": repo, "release": self.name(repo), "revision": revision, "version": version,
               "trigger": trigger, "targets": targets})
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterRelease {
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
    pub fn parse(repo: &str, text: &str) -> Result<Self> {
        bump::check_repo(repo)?;
        if text.len() > hgl_ai_bus::MAX_VALUE_BYTES {
            return Err(invalid("release.toml exceeds the configuration size limit"));
        }
        // TOML diagnostics can quote arbitrary source lines.
        let config: Self = toml::from_str(text).map_err(|_| invalid("invalid release.toml"))?;
        let valid_name = |name: &str| bump::check_repo(name).is_ok();
        let mut releases = BTreeSet::new();
        if config.release.is_empty() {
            return Err(invalid("release.toml needs at least one release"));
        }
        for release in &config.release {
            let name = release.name(repo);
            if !valid_name(name) || !releases.insert(name) {
                return Err(invalid("release names must be valid and unique"));
            }
            let release = match release {
                Entry::Sources(r) => {
                    r.validate()?;
                    continue;
                }
                Entry::Adapters(r) => r,
            };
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

    pub fn select(&self, repo: &str, name: Option<&str>) -> Result<&Entry> {
        self.release
            .iter()
            .find(|r| r.name(repo) == name.unwrap_or(repo))
            .ok_or_else(|| invalid("select a configured release with REPO:NAME"))
    }

    /// Every configured release entry, for checks that cover all of them.
    pub fn entries(&self) -> &[Entry] {
        &self.release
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
    Config::parse(repo, text)?;
    if dry_run {
        return Ok(None);
    }
    let key = config_key(repo);
    let bytes = text.as_bytes();
    let before = bus.build_get(&key).await?;
    if let Some(entry) = &before
        && entry.value == bytes
    {
        return Ok(Some(entry.revision));
    }
    let expected = before.map_or(0, |entry| entry.revision);
    let revision = match bus.build_update(&key, bytes, expected).await {
        Err(conflict @ BusError::Conflict { .. }) => match bus.build_get(&key).await? {
            Some(entry) if entry.value == bytes => entry.revision,
            _ => return Err(conflict.into()),
        },
        result => result?,
    };
    Ok(Some(revision))
}

/// Resolve a named release from the active import and display its selected adapters.
pub async fn plan(bus: &Bus, repo: &str, name: Option<&str>) -> Result<Value> {
    let (config, revision) = load(bus, repo).await?;
    Ok(config.select(repo, name)?.summary(repo, revision))
}

pub async fn load(bus: &Bus, repo: &str) -> Result<(Config, u64)> {
    bump::check_repo(repo)?;
    let entry = bus
        .build_get(&config_key(repo))
        .await?
        .ok_or_else(|| invalid(format!("no imported release configuration for {repo}")))?;
    let text =
        std::str::from_utf8(&entry.value).map_err(|_| invalid("release.toml is not UTF-8"))?;
    Ok((Config::parse(repo, text)?, entry.revision))
}
