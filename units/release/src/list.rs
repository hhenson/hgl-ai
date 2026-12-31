//! The release list, `release.toml`, read as `file.release.release.v1`. v2's types and
//! checks (`crates/forge/src/forge/version_only.rs`) read what v2's file has; [`Entry`]
//! adds what hgl-ai#4343 added. A repository that is not in the list is never pushed.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use hgl_ai_kit::hub::is_repo;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    redact::{is_plain, redact},
    schema,
};

/// The list of this version of the unit. It is part of the program: a change to it lands
/// and is installed as any other change to the unit.
const OWN: &str = include_str!("../release.toml");
const CONTRACT: &str = "file.release.release.v1";

/// Where the next version comes from.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Next {
    #[default]
    File,
    Tag,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cut {
    Main,
    VersionLanding,
    BeforeVersionLanding,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rehearsal {
    Branch,
    Tag,
    None,
}

/// What the file of a [`Need`] names.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Names {
    Release,
    Commit,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Need {
    pub repo: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub names: Names,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Prepare {
    EveryDays(u64),
    After(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The proof is a passed run of the unit `integration`. Absent or `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<bool>,
}

/// The side that changes first.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum From {
    #[default]
    Forge,
    Github,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sync {
    pub repo: String,
    #[serde(default)]
    pub from: From,
}

/// What hgl-ai#4343 added to a `[[release]]`. The rest of the entry is v2's.
const ADDED: [&str; 12] = [
    "repo",
    "cut",
    "note",
    "needs",
    "prepare",
    "proof",
    "rehearsal",
    "github_release",
    "pypi",
    "pypi_files",
    "platform",
    "package",
];

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Added {
    repo: Option<String>,
    cut: Option<Cut>,
    note: Option<String>,
    needs: Vec<Need>,
    prepare: Option<Prepare>,
    proof: Vec<Proof>,
    rehearsal: Option<Rehearsal>,
    github_release: bool,
    pypi: Vec<String>,
    pypi_files: Vec<String>,
    /// Read by the builder and by deploy; the schema has checked them.
    #[serde(rename = "platform")]
    _platform: Vec<toml::Value>,
    #[serde(rename = "package")]
    _package: Vec<toml::Value>,
}

/// One repository that is released.
#[derive(Debug)]
pub struct Entry {
    pub repo: String,
    pub cut: Cut,
    pub note: Option<String>,
    pub needs: Vec<Need>,
    pub prepare: Option<Prepare>,
    pub proof: Vec<Proof>,
    pub rehearsal: Rehearsal,
    pub github_release: bool,
    pub pypi: Vec<String>,
    /// The files that each of those packages has to have, as patterns with `{version}` and `*`.
    pub pypi_files: Vec<String>,
    pub how: How,
}

#[derive(Debug)]
pub struct List {
    pub sync: Vec<Sync>,
    pub releases: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    sync: Vec<Sync>,
    release: Vec<toml::Table>,
}

/// Whether the text of a list says the same as [`OWN`]. Comments and the order of the keys
/// say nothing.
pub fn is_own(text: &str) -> Result<bool> {
    // The parser's own error quotes the text.
    let table = |text: &str| toml::from_str::<toml::Table>(text).map_err(|_| anyhow!("not TOML"));
    Ok(table(text)? == table(OWN)?)
}

/// How much it has, for `health`.
pub fn count(list: &List) -> String {
    let (released, synced) = (list.releases.len(), list.sync.len());
    format!("{released} released, {synced} only synced")
}

impl List {
    /// The list of this version of the unit.
    pub fn own() -> Result<Self> {
        Self::parse(OWN, &holder()?)
            .and_then(Self::served)
            .context("the release list, units/release/release.toml")
    }

    /// The list, if this version of the unit serves all of it. Nothing proves a cut by the
    /// unit `integration` before hgl-ai#5156.
    pub fn served(self) -> Result<Self> {
        for r in &self.releases {
            ensure!(
                r.proof.iter().all(|p| p.integration.is_none()),
                "{}: this version does not serve a proof with `integration`",
                r.repo
            );
        }
        Ok(self)
    }

    /// `holder` is the repository that holds the list: an entry without `repo` is of it.
    pub fn parse(text: &str, holder: &str) -> Result<Self> {
        let table: toml::Table = toml::from_str(text).context("not TOML")?;
        ensure!(
            schema::accepts(CONTRACT, &serde_json::to_value(&table)?),
            "it does not match {CONTRACT}"
        );
        let file: File = table.try_into()?;
        ensure!(!file.release.is_empty(), "it needs at least one release");
        let mut releases = Vec::new();
        let mut names = BTreeSet::new();
        for (i, entry) in file.release.into_iter().enumerate() {
            let entry = Entry::read(entry, holder).with_context(|| format!("release {}", i + 1))?;
            let name = entry.how.name().unwrap_or(&entry.repo).to_owned();
            ensure!(
                check_repo(&name) && names.insert(name),
                "release names must be valid and unique"
            );
            releases.push(entry);
        }
        let list = Self {
            sync: file.sync,
            releases,
        };
        list.check()?;
        Ok(list)
    }

    pub fn release(&self, repo: &str) -> Option<&Entry> {
        self.releases.iter().find(|r| r.repo == repo)
    }

    pub fn synced(&self, repo: &str) -> Option<&Sync> {
        self.sync.iter().find(|s| s.repo == repo)
    }

    /// Whether GitHub's `main` of the repository is brought up to the forge's.
    pub fn to_github(&self, repo: &str) -> bool {
        self.release(repo).is_some() || self.synced(repo).is_some_and(|s| s.from == From::Forge)
    }

    /// What holds between the entries.
    fn check(&self) -> Result<()> {
        let mut seen = BTreeSet::new();
        for repo in self
            .releases
            .iter()
            .map(|r| &r.repo)
            .chain(self.sync.iter().map(|s| &s.repo))
        {
            ensure!(check_repo(repo), "an entry has no valid repository name");
            ensure!(seen.insert(repo), "{repo} is in the list twice");
        }
        for r in &self.releases {
            for need in &r.needs {
                let (there, what) = match need.names {
                    Names::Release => (self.release(&need.repo).is_some(), "released"),
                    Names::Commit => (self.to_github(&need.repo), "synced to GitHub"),
                };
                ensure!(
                    there && need.repo != r.repo,
                    "{} needs {}, which is not {what} by the list",
                    r.repo,
                    need.repo
                );
            }
        }
        // One release starts the next: a ring of them would never end.
        let after: BTreeMap<&str, &str> = self
            .releases
            .iter()
            .filter_map(|r| match &r.prepare {
                Some(Prepare::After(other)) => Some((r.repo.as_str(), other.as_str())),
                _ => None,
            })
            .collect();
        for (repo, first) in &after {
            ensure!(
                self.release(first).is_some(),
                "{repo} is prepared after {first}, which the list does not release"
            );
            let mut at = *first;
            let mut passed = HashSet::new();
            while let Some(next) = after.get(at) {
                ensure!(
                    at != *repo && passed.insert(at),
                    "{repo} is prepared after itself"
                );
                at = next;
            }
        }
        Ok(())
    }
}

/// The repository that holds the list, as this unit's own recipe names it.
fn holder() -> Result<String> {
    let recipe: toml::Table = toml::from_str(include_str!("../recipe.toml"))?;
    let repo = recipe.get("repo").and_then(toml::Value::as_str);
    Ok(repo.context("recipe.toml names no repo")?.to_owned())
}

impl Entry {
    fn read(mut table: toml::Table, holder: &str) -> Result<Self> {
        let added: toml::Table = ADDED
            .iter()
            .filter_map(|key| table.remove(*key).map(|v| ((*key).to_owned(), v)))
            .collect();
        let added: Added = added.try_into()?;
        let how: How = table.try_into()?;
        how.check()?;
        let next = how.next();
        let entry = Self {
            repo: added.repo.unwrap_or_else(|| holder.to_owned()),
            cut: added.cut.unwrap_or(match next {
                Next::Tag => Cut::Main,
                Next::File => Cut::VersionLanding,
            }),
            note: added.note,
            needs: added.needs,
            prepare: added.prepare,
            proof: added.proof,
            rehearsal: added.rehearsal.unwrap_or(match how.workflows().is_empty() {
                true => Rehearsal::None,
                false => Rehearsal::Branch,
            }),
            github_release: added.github_release,
            pypi: added.pypi,
            pypi_files: added.pypi_files,
            how,
        };
        entry.check().with_context(|| entry.repo.clone())?;
        Ok(entry)
    }

    fn check(&self) -> Result<()> {
        if self.how.next() == Next::Tag {
            ensure!(
                self.cut == Cut::Main && self.note.is_none(),
                "a version that no file holds has no landing: its cut is `main`, and it has no `note`"
            );
        }
        ensure!(
            self.rehearsal == Rehearsal::None || !self.how.workflows().is_empty(),
            "there is no workflow to rehearse"
        );
        ensure!(
            self.pypi.is_empty() || !self.how.target_names().contains(&"pypi"),
            "a target is named `pypi`, as the check of the PyPI packages is"
        );
        if let Some(note) = &self.note {
            ensure!(
                note.matches("{version}").count() == 1
                    && relative_path(&note.replace("{version}", "1")),
                "`note` must be a path with one {{version}}"
            );
        }
        for need in &self.needs {
            ensure!(relative_path(&need.path), "a need has no valid path");
            ensure!(
                need.key.as_deref().is_none_or(dotted),
                "a need's key must be a dotted TOML key"
            );
        }
        for p in &self.proof {
            ensure!(
                p.integration != Some(false),
                "a proof's `integration` is `true` or absent"
            );
            ensure!(
                p.integration.is_none() || p.status.is_none(),
                "a proof has `integration` or a `status`, not both"
            );
        }
        // A platform may have one of each kind.
        for integration in [None, Some(true)] {
            let of_kind = self.proof.iter().filter(|p| p.integration == integration);
            let platforms = of_kind.map(|p| p.platform.as_str());
            unique(platforms, component, "proof platforms")?;
        }
        let mut statuses = self.proof.iter().filter_map(|p| p.status.as_deref());
        ensure!(statuses.all(text), "a proof has no valid commit status");
        unique(
            self.pypi.iter().map(String::as_str),
            component,
            "PyPI packages",
        )?;
        ensure!(
            self.pypi_files.is_empty() || !self.pypi.is_empty(),
            "`pypi_files` is of the packages in `pypi`, and there are none"
        );
        unique(
            self.pypi_files.iter().map(String::as_str),
            |file| file.matches("{version}").count() == 1 && text(file),
            "patterns of PyPI files",
        )
    }
}

// From here on: v2's `Release`, `VersionConfig`, `Scheme`, `Source`, `Trigger`, `Target`
// and `AdapterRelease`, with their checks.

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
    pub source: Option<String>,
    pub scheme: Scheme,
    pub tag: String,
    pub sources: Vec<Source>,
    #[serde(default)]
    pub next: Next,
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
        /// The platforms whose bottle the release page has to have, and those whose it may have.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bottles: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        optional_bottles: Vec<String>,
        #[serde(default)]
        merge: bool,
    },
}

/// The extension of a checksum file.
pub const SHA256: &str = "sha256";

/// An archive of a release page. In the list its name has `{version}`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Archive {
    pub name: String,
    /// The extension of each file that has to be there beside it.
    pub beside: Vec<String>,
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
    fn validate(&self) -> Result<()> {
        let v = &self.version;
        ensure!(
            v.tag.matches("{version}").count() == 1
                && !v.tag.ends_with(".lock")
                && component(&v.tag.replace("{version}", "1")),
            "release tag must be a tag name with one {{version}} placeholder"
        );
        if let Some(primary) = &v.source {
            ensure!(
                v.sources.first().is_some_and(|s| s.kind() == primary),
                "source must match the first version source"
            );
        }
        ensure!(
            v.sources.is_empty() == (v.next == Next::Tag),
            "a version from a file needs its sources, and one from the tag has none"
        );
        unique(
            v.sources.iter().map(Source::path),
            relative_path,
            "version source paths",
        )?;
        for source in &v.sources {
            match source {
                Source::CargoLock { packages, .. } => {
                    ensure!(
                        !packages.is_empty(),
                        "cargo-lock source must list its workspace packages"
                    );
                    unique(
                        packages.iter().map(String::as_str),
                        component,
                        "Cargo package names",
                    )?;
                }
                Source::TomlKey { key, .. } => {
                    ensure!(dotted(key), "toml-key source must use a dotted TOML key");
                }
                _ => {}
            }
        }
        self.trigger.validate()?;
        unique(
            self.targets.iter().map(Target::name),
            target_name,
            "publish target names",
        )?;
        self.targets.iter().try_for_each(Target::validate)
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
        let failed = || anyhow!("cannot read a consistent version from {}", self.path());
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
        ensure!(
            text(&self.timeout)
                && hgl_ai_kit::settings::parse_duration(&self.timeout)
                    .is_some_and(|d| !d.is_zero()),
            "release trigger timeout must be a positive duration"
        );
        unique(
            self.workflows.iter().map(String::as_str),
            text,
            "workflow names",
        )?;
        match (self.kind, &self.workflow) {
            (TriggerKind::WorkflowDispatch, Some(w)) if component(w) => Ok(()),
            (TriggerKind::Tag | TriggerKind::None, None) => Ok(()),
            _ => bail!("release trigger workflow is required only for workflow-dispatch"),
        }
    }
}

impl Target {
    pub fn name(&self) -> &str {
        match self {
            Self::GithubRelease { name, .. } | Self::HomebrewTap { name, .. } => name,
        }
    }

    /// The archives of a release page, one for each platform where the list has it so. A tap has
    /// none.
    pub fn archives(&self) -> Vec<Archive> {
        let Self::GithubRelease {
            assets,
            companions,
            targets,
            ..
        } = self
        else {
            return Vec::new();
        };
        let mut beside = vec![SHA256.to_owned()];
        beside.extend(companions.iter().cloned());
        let mut names = Vec::new();
        for asset in assets {
            match asset.contains("{target}") {
                true => names.extend(targets.iter().map(|t| asset.replace("{target}", t))),
                false => names.push(asset.clone()),
            }
        }
        let archive = |name| Archive {
            name,
            beside: beside.clone(),
        };
        names.into_iter().map(archive).collect()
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
                ensure!(
                    !assets.is_empty()
                        && (!targets.is_empty() || !assets.iter().any(|a| a.contains("{target}"))),
                    "GitHub release needs assets and values for any {{target}} placeholders"
                );
            }
            Self::HomebrewTap {
                repo,
                formula,
                flow,
                bottle,
                checks,
                template,
                branch,
                bottles,
                optional_bottles,
                ..
            } => {
                ensure!(check_repo(repo), "invalid release repository name");
                let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
                unique(
                    bottles.iter().chain(optional_bottles).map(String::as_str),
                    |on| !on.is_empty() && on.bytes().all(plain),
                    "platforms of bottles",
                )?;
                unique(checks.iter().map(String::as_str), text, "tap checks")?;
                ensure!(
                    template.as_deref().is_none_or(relative_path)
                        && branch.as_deref().is_none_or(|b| {
                            b.matches("{version}").count() == 1
                                && relative_path(&b.replace("{version}", "1"))
                        }),
                    "invalid tap template path or branch pattern"
                );
                ensure!(component(formula), "invalid Homebrew formula name");
                let whole = match (flow, bottle) {
                    (TapFlow::WorkflowPr, None) => true,
                    (TapFlow::Bottle, Some(b)) => {
                        component(&b.workflow)
                            && component(&b.tag)
                            && !b.anchor.is_empty()
                            && b.anchor.len() <= 240
                            && b.anchor.split('\n').all(is_plain)
                            && redact(&b.anchor) == b.anchor
                    }
                    _ => false,
                };
                ensure!(whole, "invalid Homebrew bottle settings");
            }
        }
        Ok(())
    }
}

/// How a version is published: v2's `Entry`.
#[derive(Debug, Deserialize)]
#[serde(try_from = "toml::Table")]
pub enum How {
    Sources(Release),
    Adapter(AdapterRelease),
}

impl TryFrom<toml::Table> for How {
    type Error = toml::de::Error;

    fn try_from(table: toml::Table) -> std::result::Result<Self, Self::Error> {
        // An invalid explicit source must never fall back to an adapter's declaration.
        if table
            .get("version")
            .and_then(|v| v.get("sources"))
            .is_some()
        {
            table.try_into().map(Self::Sources)
        } else {
            table.try_into().map(Self::Adapter)
        }
    }
}

impl How {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Sources(r) => r.name.as_deref(),
            Self::Adapter(r) => r.name.as_deref(),
        }
    }

    fn target_names(&self) -> Vec<&str> {
        match self {
            Self::Sources(r) => r.targets.iter().map(Target::name).collect(),
            Self::Adapter(r) => r.target.iter().map(|t| t.name.as_str()).collect(),
        }
    }

    pub fn next(&self) -> Next {
        match self {
            Self::Sources(r) => r.version.next,
            Self::Adapter(r) => r.version.next,
        }
    }

    /// The tag, with `{version}` for the version.
    pub fn tag(&self) -> &str {
        match self {
            Self::Sources(r) => &r.version.tag,
            Self::Adapter(r) => &r.version.tag,
        }
    }

    /// The scheme by its name in the list.
    pub fn scheme(&self) -> Value {
        match self {
            Self::Sources(r) => serde_json::json!(r.version.scheme),
            Self::Adapter(r) => serde_json::json!(r.version.scheme),
        }
    }

    /// The scheme that numbers are counted by. `None`: a script's, which this unit does not
    /// know.
    pub fn counted(&self) -> Option<Scheme> {
        match self {
            Self::Sources(r) => Some(r.version.scheme),
            Self::Adapter(r) => match r.version.scheme {
                AdapterScheme::YearMonthCount => Some(Scheme::Calendar),
                AdapterScheme::Semver => Some(Scheme::Semver),
                AdapterScheme::Script => None,
            },
        }
    }

    /// The tag of `version`.
    pub fn tag_of(&self, version: &str) -> String {
        self.tag().replace("{version}", version)
    }

    /// The version that `tag` names, where it is a tag of this release.
    pub fn version_of<'a>(&self, tag: &'a str) -> Option<&'a str> {
        let (prefix, suffix) = self.tag().split_once("{version}")?;
        tag.strip_prefix(prefix)?.strip_suffix(suffix)
    }

    /// The limit of its workflows, as the list has it.
    pub fn timeout(&self) -> Option<&str> {
        match self {
            Self::Sources(r) => Some(&r.trigger.timeout),
            Self::Adapter(r) => r.trigger.inputs.get("timeout")?.as_str(),
        }
    }

    /// The version in the text of the `at`-th of [`Self::files`]. An error quotes no text.
    pub fn read(&self, at: usize, text: &str) -> Result<String> {
        match self {
            Self::Sources(r) => {
                let source = r.version.sources.get(at).context("no such version file")?;
                source.read(text)
            }
            Self::Adapter(r) => r.version.read(text),
        }
    }

    /// The files that hold the version, the first being the one it is read from.
    pub fn files(&self) -> Vec<&str> {
        match self {
            Self::Sources(r) => r.version.sources.iter().map(Source::path).collect(),
            Self::Adapter(r) => {
                let path = r.version.inputs.get("path").and_then(toml::Value::as_str);
                path.into_iter().collect()
            }
        }
    }

    /// The workflows on GitHub that publish. An adapter's are its input: one of another
    /// type names none here, and is checked when the adapter runs.
    pub fn workflows(&self) -> Vec<&str> {
        match self {
            Self::Sources(r) => r.trigger.workflows.iter().map(String::as_str).collect(),
            Self::Adapter(r) => {
                let named = r.trigger.inputs.get("workflows");
                let named = named.and_then(toml::Value::as_array);
                named
                    .into_iter()
                    .flatten()
                    .filter_map(toml::Value::as_str)
                    .collect()
            }
        }
    }

    fn check(&self) -> Result<()> {
        let r = match self {
            Self::Sources(r) => return r.validate(),
            Self::Adapter(r) => r,
        };
        ensure!(
            r.version.next == Next::File,
            "a version from the tag has empty `sources` and no adapter"
        );
        ensure!(
            r.version.tag.matches("{version}").count() == 1
                && component(&r.version.tag.replace("{version}", "1")),
            "release tag template needs one {{version}}"
        );
        ensure!(
            self.workflows().into_iter().all(text),
            "invalid workflow names"
        );
        unique(
            r.target.iter().map(|t| t.name.as_str()),
            target_name,
            "publish target names",
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterRelease {
    name: Option<String>,
    pub version: AdapterVersion,
    trigger: AdapterTrigger,
    #[serde(default)]
    pub target: Vec<AdapterTarget>,
}

#[derive(Debug, Deserialize)]
pub struct AdapterVersion {
    pub source: AdapterSource,
    scheme: AdapterScheme,
    tag: String,
    #[serde(default)]
    next: Next,
    // Adapter-specific inputs are checked when the adapter is selected for execution.
    #[serde(flatten)]
    inputs: toml::Table,
}

impl AdapterVersion {
    /// The adapters that a listed repository uses. Another is named and not guessed at.
    fn read(&self, text: &str) -> Result<String> {
        let input = |key: &str| self.inputs.get(key).and_then(toml::Value::as_str);
        match self.source {
            AdapterSource::CargoWorkspace => toml_version(text, "workspace.package.version"),
            AdapterSource::File => Some(text.trim().to_owned()),
            AdapterSource::GradleProperties => {
                let key = input("key").context("the adapter gradle-properties needs a `key`")?;
                let mut values = text.lines().filter_map(|line| {
                    let (name, value) = line.split_once('=')?;
                    (name.trim() == key).then(|| value.trim().to_owned())
                });
                // Set twice, it is not known which one counts.
                values.next().filter(|_| values.next().is_none())
            }
            AdapterSource::PluginXml | AdapterSource::Script => {
                bail!("the unit does not read a version by this adapter")
            }
        }
        .with_context(|| {
            let path = input("path").unwrap_or("its file");
            format!("cannot read a consistent version from {path}")
        })
    }
}

#[derive(Debug, Deserialize)]
struct AdapterTrigger {
    #[serde(rename = "kind")]
    _kind: TriggerKind,
    #[serde(flatten)]
    inputs: toml::Table,
}

#[derive(Debug, Deserialize)]
pub struct AdapterTarget {
    pub name: String,
    pub kind: AdapterTargetKind,
    #[serde(flatten)]
    pub inputs: toml::Table,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdapterSource {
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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdapterTargetKind {
    GithubRelease,
    HomebrewTap,
    JetbrainsMarketplace,
    Script,
}

fn check_repo(repo: &str) -> bool {
    is_repo(repo) && !repo.split('.').any(str::is_empty) && redact(repo) == repo
}

fn component(s: &str) -> bool {
    text(s)
        && s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !s.ends_with('.')
        && !s.contains("..")
}

/// A target's name, so that `check-` and it is a step that the run, `settle` and the
/// published event can all hold (`file.release.release.v1`).
fn target_name(s: &str) -> bool {
    component(s) && s.len() <= 94 && !s.starts_with('_')
}

fn dotted(key: &str) -> bool {
    text(key) && key.split('.').all(component)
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
        return Err(anyhow!("invalid or duplicate {what}"));
    }
    Ok(())
}
