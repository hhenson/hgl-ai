use chrono::{Datelike, NaiveDate};
use semver::Version;
use serde::Deserialize;

use super::config::{Scheme, Source, VersionConfig};
use crate::{Result, invalid};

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

impl Source {
    /// Read one source adapter at an immutable commit. Errors never include file contents.
    pub(super) fn read(&self, text: &str) -> Result<String> {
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
}

fn toml_version(text: &str, key: &str) -> Option<String> {
    let value = text.parse::<toml::Value>().ok()?;
    let value = key
        .split('.')
        .try_fold(&value, |value, key| value.get(key))?;
    value.as_str().map(str::to_string)
}

impl VersionConfig {
    pub(super) fn next<'a>(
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

pub(super) fn calendar(version: &str) -> Option<(i32, u32, u64)> {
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

pub(super) fn stable(version: &str) -> Option<Version> {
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
