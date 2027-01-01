//! Which number comes next. v2's `calendar`, `next_calendar`, `stable`, `next_semver` and
//! `increasing` (`crates/forge/src/forge/version_only.rs`). Here there may be no version
//! yet, and only the last part of a semver is counted up: the operator names any other.

use anyhow::{Context as _, Result, ensure};
use chrono::{Datelike as _, NaiveDate};
use semver::Version;

use crate::list::Scheme;

impl Scheme {
    /// The version by its parts, in the order of releases. `None`: not one of this scheme.
    pub fn parts(self, version: &str) -> Option<(u64, u64, u64)> {
        match self {
            Self::Calendar => {
                calendar(version).map(|(y, m, count)| (u64::from(y), u64::from(m), count))
            }
            Self::Semver => stable(version).map(|v| (v.major, v.minor, v.patch)),
        }
    }

    /// Whether `new` is a version that comes after `old`. After nothing comes any.
    pub fn after(self, old: Option<&str>, new: &str) -> bool {
        let Some(new) = self.parts(new) else {
            return false;
        };
        old.is_none_or(|old| self.parts(old).is_some_and(|old| old < new))
    }

    /// The highest of `versions`. Another scheme's are passed over.
    pub fn last<'a>(self, versions: impl Iterator<Item = &'a str>) -> Option<&'a str> {
        versions
            .filter(|v| self.parts(v).is_some())
            .max_by_key(|v| self.parts(v))
    }

    /// The next number after all of `used`.
    pub fn next<'a>(self, used: impl Iterator<Item = &'a str>, today: NaiveDate) -> Result<String> {
        let last = self.last(used);
        match self {
            Self::Calendar => next_calendar(last.and_then(calendar), today),
            Self::Semver => {
                let last = last
                    .and_then(stable)
                    .context("there is no version to count from: name the version")?;
                let patch = last.patch.checked_add(1);
                let patch = patch.context("semver release version overflow")?;
                Ok(Version::new(last.major, last.minor, patch).to_string())
            }
        }
    }
}

fn calendar(version: &str) -> Option<(u32, u32, u64)> {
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

fn next_calendar(last: Option<(u32, u32, u64)>, today: NaiveDate) -> Result<String> {
    let month = (u32::try_from(today.year())?, today.month());
    ensure!(
        last.is_none_or(|v| (v.0, v.1) <= month),
        "the last release version is ahead of the UTC release month"
    );
    let count = last.filter(|v| (v.0, v.1) == month).map_or(0, |v| v.2);
    let next = count
        .checked_add(1)
        .context("calendar release count overflow")?;
    Ok(format!("{}.{}.{next}", month.0, month.1))
}

fn stable(version: &str) -> Option<Version> {
    let version = Version::parse(version).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}
