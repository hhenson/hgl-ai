//! Release configuration schema, version arithmetic, and version-only bump verification
//! owned by the forge group (`docs/design.md` §13, hgl-ai#949) so [`super::Forge::is_version_only_bump`]
//! runs inside the forge providers without depending on `bump` or `release`.
//! `crate::bump` and `crate::release` re-export these types.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;

use base64::Engine as _;
use chrono::{Datelike, NaiveDate};
use hgl_ai_proto::redact::{is_plain, redact};
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use toml_edit::{ImDocument, Item};

use crate::exec::Gh;
use crate::{Result, invalid, redacted_gh_error};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    name: Option<String>,
    pub version: VersionConfig,
    pub trigger: Trigger,
    #[serde(default, rename = "target")]
    pub targets: Vec<Target>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionConfig {
    // Also understood by landers that import adapter-only configurations.
    pub source: Option<String>,
    pub scheme: Scheme,
    pub tag: String,
    pub sources: Vec<Source>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum Scheme {
    #[serde(rename = "year.month.count")]
    Calendar,
    #[serde(rename = "semver")]
    Semver,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Source {
    CargoWorkspace { path: String },
    CargoLock { path: String, packages: Vec<String> },
    TomlKey { path: String, key: String },
    File { path: String },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub kind: TriggerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default)]
    pub workflows: Vec<String>,
    pub timeout: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TriggerKind {
    Tag,
    WorkflowDispatch,
    None,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Target {
    GithubRelease {
        name: String,
        assets: Vec<String>,
        /// Extensions appended to each archive, with no checksum of their own.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        companions: Vec<String>,
        #[serde(default)]
        targets: Vec<String>,
        checksums: Checksums,
    },
    HomebrewTap {
        name: String,
        repo: String,
        formula: String,
        flow: TapFlow,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        template: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bottle: Option<Bottle>,
        /// GitHub Actions check run names required at the exact head before landing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        checks: Vec<String>,
        #[serde(default)]
        merge: bool,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Checksums {
    Sha256,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bottle {
    workflow: String,
    pub tag: String,
    pub anchor: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TapFlow {
    WorkflowPr,
    Bottle,
}

impl Release {
    pub fn single_tap_name(&self) -> Result<&str> {
        let mut taps = self
            .targets
            .iter()
            .filter(|t| matches!(t, Target::HomebrewTap { .. }));
        let name = taps
            .next()
            .ok_or_else(|| invalid("--merge-tap needs a configured Homebrew target"))?
            .name();
        if taps.next().is_some() {
            return Err(invalid("select the Homebrew target with --merge TARGET"));
        }
        Ok(name)
    }

    pub fn name<'a>(&'a self, repo: &'a str) -> &'a str {
        self.name.as_deref().unwrap_or(repo)
    }

    pub fn validate(&self) -> Result<()> {
        let v = &self.version;
        if v.tag.matches("{version}").count() != 1
            || v.tag.ends_with(".lock")
            || !component(&v.tag.replace("{version}", "1"))
        {
            return Err(invalid(
                "release tag must be a tag name with one {version} placeholder",
            ));
        }
        if let Some(primary) = &v.source
            && v.sources.first().is_none_or(|s| s.kind() != primary)
        {
            return Err(invalid("source must match the first version source"));
        }
        if v.sources.is_empty() {
            return Err(invalid("release version must declare at least one source"));
        }
        unique(
            v.sources.iter().map(Source::path),
            relative_path,
            "version source paths",
        )?;
        for source in &v.sources {
            match source {
                Source::CargoLock { packages, .. } => {
                    if packages.is_empty() {
                        return Err(invalid(
                            "cargo-lock source must list its workspace packages",
                        ));
                    }
                    unique(
                        packages.iter().map(String::as_str),
                        component,
                        "Cargo package names",
                    )?;
                }
                Source::TomlKey { key, .. } if !text(key) || !key.split('.').all(component) => {
                    return Err(invalid("toml-key source must use a dotted TOML key"));
                }
                _ => {}
            }
        }
        self.trigger.validate()?;
        unique(
            self.targets.iter().map(Target::name),
            component,
            "publish target names",
        )?;
        for target in &self.targets {
            target.validate()?;
        }
        Ok(())
    }
}

impl Source {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::CargoWorkspace { .. } => "cargo-workspace",
            Self::CargoLock { .. } => "cargo-lock",
            Self::TomlKey { .. } => "toml-key",
            Self::File { .. } => "file",
        }
    }

    pub fn path(&self) -> &str {
        match self {
            Self::CargoWorkspace { path }
            | Self::CargoLock { path, .. }
            | Self::TomlKey { path, .. }
            | Self::File { path } => path,
        }
    }

    /// Read one source adapter at an immutable commit. Errors never include file contents.
    pub fn read(&self, text: &str) -> Result<String> {
        let failed = || {
            invalid(format!(
                "cannot read a consistent version from {}",
                self.path()
            ))
        };
        match self {
            Self::CargoWorkspace { .. } => {
                toml_version(text, "workspace.package.version").ok_or_else(failed)
            }
            Self::TomlKey { key, .. } => toml_version(text, key).ok_or_else(failed),
            Self::File { .. } => Ok(text.trim().to_string()),
            Self::CargoLock { packages, .. } => {
                #[derive(Deserialize)]
                struct Lock {
                    package: Vec<Package>,
                }

                #[derive(Deserialize)]
                struct Package {
                    name: String,
                    version: String,
                    source: Option<String>,
                }

                let lock: Lock = toml::from_str(text).map_err(|_| failed())?;
                let mut version = None;
                for name in packages {
                    let mut local = lock
                        .package
                        .iter()
                        .filter(|p| p.source.is_none() && p.name == *name);
                    let entry = local.next().ok_or_else(failed)?;
                    if local.next().is_some() || version.is_some_and(|v| v != &entry.version) {
                        return Err(failed());
                    }
                    version = Some(&entry.version);
                }
                version.cloned().ok_or_else(failed)
            }
        }
    }

    pub fn rewrite(&self, text: &str, old: &str, new: &str) -> Result<String> {
        let bad = || invalid("version source differs from the planned version or format");
        if self.read(text)? != old {
            return Err(bad());
        }
        if matches!(self, Self::File { .. }) {
            return Ok(text.replacen(old, new, 1));
        }
        let doc = ImDocument::parse(text).map_err(|_| bad())?;
        let mut ranges = Vec::new();
        let mut add = |item: &Item| -> Result<()> {
            let span = item.span().ok_or_else(bad)?;
            let literal = &text[span.clone()];
            // Edit just the digits inside the original quotes. Reject unusual escaped
            // strings instead of reserializing and changing unrelated formatting.
            if item.as_str() != Some(old)
                || !(literal
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    == Some(old)
                    || literal.strip_prefix('"').and_then(|s| s.strip_suffix('"')) == Some(old))
            {
                return Err(bad());
            }
            ranges.push(span.start + 1..span.end - 1);
            Ok(())
        };
        match self {
            Self::CargoLock { packages, .. } => {
                let entries = doc
                    .get("package")
                    .and_then(Item::as_array_of_tables)
                    .ok_or_else(bad)?;
                for entry in entries {
                    if !entry.contains_key("source")
                        && entry
                            .get("name")
                            .and_then(Item::as_str)
                            .is_some_and(|n| packages.iter().any(|p| p == n))
                    {
                        add(entry.get("version").ok_or_else(bad)?)?;
                    }
                }
                if ranges.len() != packages.len() {
                    return Err(bad());
                }
            }
            Self::File { .. } => unreachable!(),
            other => {
                let key = match other {
                    Self::TomlKey { key, .. } => key,
                    _ => "workspace.package.version",
                };
                let item = key
                    .split('.')
                    .try_fold(doc.as_item(), |item, key| item.get(key))
                    .ok_or_else(bad)?;
                add(item)?;
            }
        }
        let mut result = text.to_owned();
        for span in ranges.into_iter().rev() {
            result.replace_range(span, new);
        }
        Ok(result)
    }
}

fn toml_version(text: &str, key: &str) -> Option<String> {
    let value = text.parse::<toml::Value>().ok()?;
    let value = key
        .split('.')
        .try_fold(&value, |value, key| value.get(key))?;
    value.as_str().map(str::to_string)
}

impl Trigger {
    fn validate(&self) -> Result<()> {
        if !text(&self.timeout)
            || !hgl_ai_config::parse_duration(&self.timeout).is_some_and(|d| !d.is_zero())
        {
            return Err(invalid(
                "release trigger timeout must be a positive duration",
            ));
        }
        unique(
            self.workflows.iter().map(String::as_str),
            text,
            "workflow names",
        )?;
        match (self.kind, &self.workflow) {
            (TriggerKind::WorkflowDispatch, Some(w)) if component(w) => Ok(()),
            (TriggerKind::Tag | TriggerKind::None, None) => Ok(()),
            _ => Err(invalid(
                "release trigger workflow is required only for workflow-dispatch",
            )),
        }
    }
}

impl Target {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::GithubRelease { .. } => "github-release",
            Self::HomebrewTap { .. } => "homebrew-tap",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::GithubRelease { name, .. } | Self::HomebrewTap { name, .. } => name,
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::GithubRelease {
                assets,
                companions,
                targets,
                ..
            } => {
                unique(
                    companions.iter().map(String::as_str),
                    |extension| extension != "sha256" && component(extension),
                    "asset companion extensions",
                )?;
                unique(
                    assets.iter().map(String::as_str),
                    |asset| {
                        component(
                            &asset
                                .replace("{version}", "1")
                                .replace("{target}", "target"),
                        )
                    },
                    "asset templates",
                )?;
                unique(
                    targets.iter().map(String::as_str),
                    component,
                    "asset targets",
                )?;
                if assets.is_empty()
                    || (targets.is_empty() && assets.iter().any(|a| a.contains("{target}")))
                {
                    return Err(invalid(
                        "GitHub release needs assets and values for any {target} placeholders",
                    ));
                }
            }
            Self::HomebrewTap {
                repo,
                formula,
                flow,
                bottle,
                checks,
                template,
                branch,
                ..
            } => {
                check_repo(repo)?;
                unique(checks.iter().map(String::as_str), text, "tap checks")?;
                if template.as_deref().is_some_and(|t| !relative_path(t))
                    || branch.as_deref().is_some_and(|b| {
                        b.matches("{version}").count() != 1
                            || !relative_path(&b.replace("{version}", "1"))
                    })
                {
                    return Err(invalid("invalid tap template path or branch pattern"));
                }
                if !component(formula) {
                    return Err(invalid("invalid Homebrew formula name"));
                }
                match (flow, bottle) {
                    (TapFlow::WorkflowPr, None) => {}
                    (TapFlow::Bottle, Some(b))
                        if component(&b.workflow)
                            && component(&b.tag)
                            && !b.anchor.is_empty()
                            && b.anchor.len() <= 240
                            && b.anchor.split('\n').all(is_plain)
                            && redact(&b.anchor) == b.anchor => {}
                    _ => return Err(invalid("invalid Homebrew bottle settings")),
                }
            }
        }
        Ok(())
    }
}

pub fn check_repo(repo: &str) -> Result<()> {
    if hgl_ai_proto::build::check_repo(repo).is_err()
        || repo.split('.').any(str::is_empty)
        || redact(repo) != repo
    {
        return Err(invalid("invalid release repository name"));
    }
    Ok(())
}

pub fn component(s: &str) -> bool {
    text(s)
        && s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !s.ends_with('.')
        && !s.contains("..")
}

pub fn valid_tag(tag: &str) -> bool {
    component(tag) && !tag.ends_with(".lock")
}

fn relative_path(s: &str) -> bool {
    s.len() <= 240
        && redact(s) == s
        && s.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
}

fn text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 150 && is_plain(s) && redact(s) == s
}

fn unique<'a>(
    values: impl Iterator<Item = &'a str>,
    valid: impl Fn(&str) -> bool,
    what: &str,
) -> Result<()> {
    let mut seen = HashSet::new();
    if values
        .enumerate()
        .any(|(i, value)| i >= 64 || !valid(value) || !seen.insert(value))
    {
        return Err(invalid(format!(
            "invalid or duplicate {what} in release.toml"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum Part {
    Major,
    Minor,
    Patch,
}

impl std::str::FromStr for Part {
    type Err = &'static str;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "major" => Ok(Self::Major),
            "minor" => Ok(Self::Minor),
            "patch" => Ok(Self::Patch),
            _ => Err("choose major, minor or patch"),
        }
    }
}

impl VersionConfig {
    pub fn next<'a>(
        &self,
        current: &str,
        tags: impl Iterator<Item = &'a str>,
        today: NaiveDate,
        part: Option<Part>,
    ) -> Result<String> {
        let (prefix, suffix) = self
            .tag
            .split_once("{version}")
            .expect("validated template");
        let versions = tags.filter_map(|tag| tag.strip_prefix(prefix)?.strip_suffix(suffix));
        match (self.scheme, part) {
            (Scheme::Calendar, None) => next_calendar(current, versions, today),
            (Scheme::Calendar, Some(_)) => Err(invalid("--part applies to semver releases")),
            (Scheme::Semver, part) => next_semver(current, versions, part.unwrap_or(Part::Patch)),
        }
    }
}

pub fn calendar(version: &str) -> Option<(i32, u32, u64)> {
    let (year, tail) = version.split_once('.')?;
    let (month, count) = tail.split_once('.')?;
    let positive_decimal =
        |s: &str| !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit());
    if year.len() != 4 || ![year, month, count].into_iter().all(positive_decimal) {
        return None;
    }
    let month = month.parse().ok()?;
    (1..=12)
        .contains(&month)
        .then_some((year.parse().ok()?, month, count.parse().ok()?))
}

fn next_calendar<'a>(
    current: &str,
    versions: impl Iterator<Item = &'a str>,
    today: NaiveDate,
) -> Result<String> {
    let current = calendar(current).ok_or_else(|| invalid("invalid current calendar version"))?;
    let month = (today.year(), today.month());
    if (current.0, current.1) > month {
        return Err(invalid(
            "current release version is ahead of the UTC release month",
        ));
    }
    let count = versions
        .filter_map(calendar)
        .chain([current])
        .filter(|v| (v.0, v.1) == month)
        .map(|v| v.2)
        .max()
        .unwrap_or(0);
    let next = count
        .checked_add(1)
        .ok_or_else(|| invalid("calendar release count overflow"))?;
    Ok(format!("{}.{}.{next}", month.0, month.1))
}

pub fn stable(version: &str) -> Option<Version> {
    let version = Version::parse(version).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn next_semver<'a>(
    current: &str,
    versions: impl Iterator<Item = &'a str>,
    part: Part,
) -> Result<String> {
    let current =
        stable(current).ok_or_else(|| invalid("invalid current stable semver version"))?;
    let latest = versions
        .filter_map(stable)
        .chain([current])
        .max()
        .expect("current version");
    let increment = |n: u64| {
        n.checked_add(1)
            .ok_or_else(|| invalid("semver release version overflow"))
    };
    let next = match part {
        Part::Major => Version::new(increment(latest.major)?, 0, 0),
        Part::Minor => Version::new(latest.major, increment(latest.minor)?, 0),
        Part::Patch => Version::new(latest.major, latest.minor, increment(latest.patch)?),
    };
    Ok(next.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    release: Vec<Entry>,
}

/// Configurations with explicit version files can compute a candidate at a Git commit.
#[derive(Debug, Deserialize)]
#[serde(try_from = "toml::Table")]
pub enum Entry {
    Sources(Release),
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
    version: AdapterVersion,
    trigger: AdapterTrigger,
    #[serde(default)]
    target: Vec<AdapterTarget>,
}

#[derive(Debug, Deserialize)]
struct AdapterVersion {
    source: AdapterSource,
    scheme: AdapterScheme,
    tag: String,
    // Adapter-specific inputs are checked when the adapter is selected for execution.
    #[serde(flatten)]
    _inputs: toml::Table,
}

#[derive(Debug, Deserialize)]
struct AdapterTrigger {
    kind: AdapterTriggerKind,
    #[serde(flatten)]
    _inputs: toml::Table,
}

#[derive(Debug, Deserialize)]
struct AdapterTarget {
    name: String,
    kind: AdapterTargetKind,
    #[serde(flatten)]
    _inputs: toml::Table,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum AdapterSource {
    CargoWorkspace,
    GradleProperties,
    PluginXml,
    File,
    Script,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum AdapterScheme {
    #[serde(rename = "year.month.count")]
    YearMonthCount,
    Semver,
    Script,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum AdapterTriggerKind {
    Tag,
    WorkflowDispatch,
    None,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum AdapterTargetKind {
    GithubRelease,
    HomebrewTap,
    JetbrainsMarketplace,
    Script,
}

impl Config {
    pub fn parse(repo: &str, text: &str) -> Result<Self> {
        check_repo(repo)?;
        if text.len() > hgl_ai_bus::MAX_VALUE_BYTES {
            return Err(invalid("release.toml exceeds the configuration size limit"));
        }
        // TOML diagnostics can quote arbitrary source lines.
        let config: Self = toml::from_str(text).map_err(|_| invalid("invalid release.toml"))?;
        let valid_name = |name: &str| check_repo(name).is_ok();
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

/// One entry of a recursive tree listing: its mode, object ID and kind (`blob`, `tree`, `commit`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Node {
    pub mode: String,
    pub sha: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// The two reads the version-only check needs, answered by a forge provider: the complete
/// recursive tree at a commit (path to node) and one file's text at a commit.
pub trait VersionReader: Sync {
    fn tree(&self, at: &str) -> impl Future<Output = Result<BTreeMap<String, Node>>> + Send;
    fn file(&self, at: &str, path: &str) -> impl Future<Output = Result<String>> + Send;
}

struct GhReader<'a, G> {
    gh: &'a G,
    api: &'a str,
}

impl<G: Gh> VersionReader for GhReader<'_, G> {
    async fn tree(&self, at: &str) -> Result<BTreeMap<String, Node>> {
        tree(self.gh, self.api, at).await
    }

    async fn file(&self, at: &str, path: &str) -> Result<String> {
        file_contents(self.gh, self.api, at, path).await
    }
}

pub async fn get<G: Gh, T: DeserializeOwned>(gh: &G, path: &str, limit: usize) -> Result<T> {
    let output = gh
        .read_bounded(path, false, limit)
        .await
        .map_err(redacted_gh_error("could not read release data from GitHub"))?;
    serde_json::from_str(&output).map_err(|_| invalid("invalid GitHub release planning response"))
}

pub async fn file_contents<G: Gh>(gh: &G, api: &str, at: &str, file_path: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(rename = "type")]
        kind: String,
        encoding: String,
        content: String,
    }

    let path = format!("{api}/contents/{file_path}?ref={at}");
    let failed = || invalid("invalid GitHub version file response");
    // The Contents API base64-encodes files up to 1 MiB.
    let file: File = get(gh, &path, 2 << 20).await?;
    if file.kind != "file" || file.encoding != "base64" {
        return Err(failed());
    }
    let encoded: Vec<_> = file
        .content
        .bytes()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| failed())?;
    String::from_utf8(decoded).map_err(|_| failed())
}

pub async fn tree<G: Gh>(gh: &G, api: &str, at: &str) -> Result<BTreeMap<String, Node>> {
    #[derive(Deserialize)]
    struct Tree {
        truncated: bool,
        tree: Vec<TreeEntry>,
    }
    #[derive(Deserialize)]
    struct TreeEntry {
        path: String,
        #[serde(flatten)]
        node: Node,
    }
    let tree: Tree = get(gh, &format!("{api}/git/trees/{at}?recursive=1"), 12 << 20).await?;
    if tree.truncated {
        return Err(invalid("cannot verify an incomplete release tree"));
    }
    Ok(tree.tree.into_iter().map(|e| (e.path, e.node)).collect())
}

/// Only qualify an owner-created PR from the reserved branch with the exact generated
/// tree delta against current main. A mode change, extra blob, or changed decoration fails.
#[cfg(any(test, feature = "test-util"))]
pub async fn version_only<G: Gh>(
    gh: &G,
    full: &str,
    repo: &str,
    base: &str,
    head: &str,
    branch: &str,
) -> Result<bool> {
    version_only_at(gh, &format!("repos/{full}"), repo, base, head, branch).await
}

/// Same as [`version_only`], targeting the resolved repository API prefix `api`.
pub async fn version_only_at<G: Gh>(
    gh: &G,
    api: &str,
    repo: &str,
    base: &str,
    head: &str,
    branch: &str,
) -> Result<bool> {
    version_only_with(&GhReader { gh, api }, repo, base, head, branch).await
}

/// Same as [`version_only_at`], reading trees and files through `reader`.
pub async fn version_only_with<R: VersionReader>(
    reader: &R,
    repo: &str,
    base: &str,
    head: &str,
    branch: &str,
) -> Result<bool> {
    let Some((name, next)) = branch
        .strip_prefix("release-bump/")
        .and_then(|b| b.split_once('/'))
    else {
        return Ok(false);
    };
    let Some((next, parent)) = next.split_once('/') else {
        return Ok(false);
    };
    if parent != base || !component(name) || !component(next) {
        return Ok(false);
    }
    let config = Config::parse(repo, &reader.file(base, "release.toml").await?)?;
    let Entry::Sources(release) = config.select(repo, Some(name))? else {
        return Ok(false);
    };
    let first = &release.version.sources[0];
    let current = first.read(&reader.file(base, first.path()).await?)?;
    if !increasing(release.version.scheme, &current, next) {
        return Ok(false);
    }
    let before = reader.tree(base).await?;
    let after = reader.tree(head).await?;
    if before.keys().ne(after.keys()) {
        return Ok(false);
    }
    let mut changed = BTreeSet::new();
    for (path, node) in &before {
        let other = &after[path];
        if node.kind != other.kind || node.mode != other.mode {
            return Ok(false);
        }
        if node.kind != "tree" && other.sha != node.sha {
            if node.kind != "blob" || !matches!(node.mode.as_str(), "100644" | "100755") {
                return Ok(false);
            }
            changed.insert(path.as_str());
        }
    }
    if changed != release.version.sources.iter().map(Source::path).collect() {
        return Ok(false);
    }
    for source in &release.version.sources {
        let old = reader.file(base, source.path()).await?;
        let new = reader.file(head, source.path()).await?;
        if source.rewrite(&old, &current, next)? != new {
            return Ok(false);
        }
    }
    Ok(true)
}

fn increasing(scheme: Scheme, old: &str, new: &str) -> bool {
    match scheme {
        Scheme::Calendar => calendar(old).zip(calendar(new)).is_some_and(|(a, b)| a < b),
        Scheme::Semver => stable(old).zip(stable(new)).is_some_and(|(a, b)| a < b),
    }
}
