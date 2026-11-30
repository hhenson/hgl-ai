//! The checked-in release.toml format. Adapter kinds are declared by the file.

use std::collections::HashSet;

use hgl_ai_proto::redact::{is_plain, redact};
use serde::{Deserialize, Serialize};

use crate::{Result, invalid};

pub const MAX_CONFIG_BYTES: usize = 64 << 10;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFile {
    #[serde(rename = "release")]
    releases: Vec<Release>,
}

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
        bottle: Option<Bottle>,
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
    tag: String,
    anchor: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TapFlow {
    WorkflowPr,
    Bottle,
}

impl ReleaseFile {
    pub fn parse(text: &str, repo: &str) -> Result<Self> {
        check_repo(repo)?;
        if text.len() > MAX_CONFIG_BYTES {
            return Err(invalid("release.toml exceeds 64 KiB"));
        }
        let file: Self = toml::from_str(text).map_err(|error: toml::de::Error| {
            // The usual TOML error includes source text. Report only the line.
            let line = error.span().map_or(1, |span| {
                1 + text.as_bytes()[..span.start.min(text.len())]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
            });
            invalid(format!("invalid release.toml at line {line}"))
        })?;
        unique(
            file.releases.iter().map(|r| r.name(repo)),
            component,
            "release names",
        )?;
        if file.releases.is_empty() {
            return Err(invalid("release.toml must define at least one release"));
        }
        for release in &file.releases {
            release.validate()?;
        }
        Ok(file)
    }

    pub fn select(&self, repo: &str, name: Option<&str>) -> Result<&Release> {
        self.releases
            .iter()
            .find(|r| r.name(repo) == name.unwrap_or(repo))
            .ok_or_else(|| invalid("no matching release in release.toml; specify REPO:NAME"))
    }
}

impl Release {
    pub fn name<'a>(&'a self, repo: &'a str) -> &'a str {
        self.name.as_deref().unwrap_or(repo)
    }

    fn validate(&self) -> Result<()> {
        let v = &self.version;
        if v.tag.matches("{version}").count() != 1 || !component(&v.tag.replace("{version}", "1")) {
            return Err(invalid(
                "release tag must be a tag name with one {version} placeholder",
            ));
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
    pub fn path(&self) -> &str {
        match self {
            Self::CargoWorkspace { path }
            | Self::CargoLock { path, .. }
            | Self::TomlKey { path, .. }
            | Self::File { path } => path,
        }
    }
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
    pub fn name(&self) -> &str {
        match self {
            Self::GithubRelease { name, .. } | Self::HomebrewTap { name, .. } => name,
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::GithubRelease {
                assets, targets, ..
            } => {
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
                ..
            } => {
                check_repo(repo)?;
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
