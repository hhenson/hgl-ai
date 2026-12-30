//! Reading a lock file for rule 3 of `units/README.md` (a lock file of the kit or of a
//! unit takes its third-party packages only at the versions that the root `Cargo.lock`
//! names, from the same source) and for the lag of versions between locks. The root lock is
//! v2's: once it is gone a lock takes any registry's package, and the lag alone is left.
//!
//! Moved from v2: `sourced` and `lock_errors` of `crates/ci/src/v3.rs` (hgl-ai#2382), and
//! the head of `cargo_gaps` in `crates/seatbelt/src/deps.rs` that they were copied from:
//! every package needs a name and a version, and one without a `source` is a path
//! package. `valid_name` and `valid_version` are copied from the same file. The registry,
//! HTTPS and fetch-cache checks of `cargo_gaps` are the fetch's, and stay there.

use std::collections::{BTreeMap, BTreeSet};

use crate::finding::Finding;

/// A package of a lock file: name, version and source.
pub type Package = (String, String, String);

/// A package name as a registry can publish one (v2's `valid_name`).
fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A semver version: no separator, no leading dot (v2's `valid_version`).
fn valid_version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// The `[[package]]` entries of a lock file that have a `source`. The messages have no
/// `Cargo.lock:` prefix, since the caller names the lock.
pub fn sourced(lock: &str) -> Result<BTreeSet<Package>, String> {
    let doc: toml::Table = lock
        .parse()
        .map_err(|e: toml::de::Error| format!("does not parse: {}", e.message()))?;
    let packages = match doc.get("package") {
        None => return Ok(BTreeSet::new()),
        Some(toml::Value::Array(a)) => a,
        Some(_) => return Err("`package` is not an array".into()),
    };
    let mut found = BTreeSet::new();
    for p in packages {
        let field = |k: &str| p.get(k).and_then(toml::Value::as_str);
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            return Err("a package without a name or version".into());
        };
        let Some(source) = field("source") else {
            continue;
        };
        if !valid_name(name) || !valid_version(version) {
            return Err("a package name or version no registry allows".into());
        }
        found.insert((name.to_owned(), version.to_owned(), source.to_owned()));
    }
    Ok(found)
}

/// Each package of `text` that is not in the root lock's `known`, as a finding on `lock`.
pub fn lock_errors(lock: &str, text: &str, known: &BTreeSet<Package>) -> Vec<Finding> {
    let finding = |message: String| Finding::new("lock-source", lock, message);
    match sourced(text) {
        Err(error) => vec![finding(error)],
        Ok(found) => found
            .difference(known)
            .map(|(name, version, source)| {
                finding(format!(
                    "{name} {version} ({source}) is not in the root Cargo.lock; \
                     a package that v2 does not have needs a change to v2 first"
                ))
            })
            .collect(),
    }
}

/// The packages of `text` where the tree has no root lock, and as findings on `lock` those
/// that are from no registry: a Git source was in no lock before, and is a decision. Cargo
/// writes a registry as `registry+`, or as `sparse+` where its index is read over HTTP.
pub fn from_registry(lock: &str, text: &str) -> (BTreeSet<Package>, Vec<Finding>) {
    match sourced(text) {
        Err(error) => (
            BTreeSet::new(),
            vec![Finding::new("lock-source", lock, error)],
        ),
        Ok(found) => {
            let errors = found
                .iter()
                .filter(|(_, _, source)| {
                    !["registry+", "sparse+"]
                        .iter()
                        .any(|kind| source.starts_with(kind))
                })
                .map(|(name, version, source)| {
                    let message = format!("{name} {version} ({source}) is from no registry");
                    Finding::new("lock-source", lock, message)
                })
                .collect();
            (found, errors)
        }
    }
}

/// Cargo's compatible range: a major version, a minor below 1, a patch below 0.1.
fn range(version: &semver::Version) -> (u64, u64, u64) {
    match (version.major, version.minor, version.patch) {
        (0, 0, patch) => (0, 0, patch),
        (0, minor, _) => (0, minor, 0),
        (major, _, _) => (major, 0, 0),
    }
}

/// The packages of the locks `(path, text)` whose version lags: the same package, from
/// the same source and in the same compatible range, at a higher version in another lock.
/// Only the packages of `known` count, the root lock's or, without one, those of every lock
/// here: another one is `lock_errors`'s, as is a lock that does not parse.
pub fn lagging(locks: &[(String, String)], known: &BTreeSet<Package>) -> Vec<Finding> {
    type Core = (u64, u64, u64);
    type Key = (String, String, Core);
    type Candidate = (semver::Version, String, String);
    // Prereleases are candidates only for consumers already on a prerelease of
    // the same major, minor and patch. Stable candidates use the compatible range.
    let mut best = BTreeMap::<(Key, Option<Core>), Candidate>::new();
    let mut have = Vec::new();
    for (path, text) in locks {
        let Ok(found) = sourced(text) else { continue };
        for (name, version, source) in found {
            if !known.contains(&(name.clone(), version.clone(), source.clone())) {
                continue;
            }
            let Ok(parsed) = semver::Version::parse(&version) else {
                continue;
            };
            let key = (name, source, range(&parsed));
            let pre =
                (!parsed.pre.is_empty()).then_some((parsed.major, parsed.minor, parsed.patch));
            have.push((path, key.clone(), pre, parsed.clone(), version.clone()));
            let entry = best
                .entry((key, pre))
                .or_insert_with(|| (parsed.clone(), version.clone(), path.clone()));
            if parsed.cmp_precedence(&entry.0).is_gt() {
                *entry = (parsed, version, path.clone());
            }
        }
    }
    have.into_iter()
        .filter_map(|(path, key, pre, parsed, version)| {
            let stable = best.get(&(key.clone(), None));
            let prerelease = pre.and_then(|core| best.get(&(key.clone(), Some(core))));
            let (top, top_version, top_path) = stable
                .into_iter()
                .chain(prerelease)
                .max_by(|a, b| a.0.cmp_precedence(&b.0))?;
            parsed.cmp_precedence(top).is_lt().then(|| {
                Finding::new(
                    "lock-lag",
                    path.as_str(),
                    format!(
                        "{} {version} lags {} {top_version} of {top_path}; bring it level",
                        key.0, key.0
                    ),
                )
                .advisory()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn lock(entries: &[(&str, &str, Option<&str>)]) -> String {
        let mut text = String::from("version = 4\n");
        for (name, version, source) in entries {
            text += &format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n");
            if let Some(source) = source {
                text += &format!("source = \"{source}\"\n");
            }
        }
        text
    }

    #[test]
    fn a_lock_takes_only_the_root_locks_packages() {
        let root = sourced(&lock(&[
            ("serde", "1.0.200", Some(REGISTRY)),
            ("hgl-ai-ci", "1.0.0", None),
        ]))
        .unwrap();
        let unit = lock(&[
            ("demo", "0.1.0", None),
            ("serde", "1.0.200", Some(REGISTRY)),
        ]);
        assert!(lock_errors("units/demo/Cargo.lock", &unit, &root).is_empty());
        for (entry, source) in [
            (("serde", "1.0.201"), REGISTRY),
            (("anyhow", "1.0.0"), REGISTRY),
            (
                ("serde", "1.0.200"),
                "git+https://example.invalid/serde?rev=1#1",
            ),
        ] {
            let unit = lock(&[("demo", "0.1.0", None), (entry.0, entry.1, Some(source))]);
            let errors = lock_errors("units/demo/Cargo.lock", &unit, &root);
            assert_eq!(errors.len(), 1, "{entry:?}");
            assert_eq!(errors[0].file, "units/demo/Cargo.lock");
            assert_eq!(errors[0].rule, "lock-source");
            assert!(
                errors[0]
                    .message
                    .starts_with(&format!("{} {}", entry.0, entry.1)),
                "{errors:?}"
            );
        }
        let errors = lock_errors("kit/Cargo.lock", "[[package]\n", &root);
        assert!(
            errors[0].message.starts_with("does not parse"),
            "{errors:?}"
        );
        let errors = lock_errors("kit/Cargo.lock", "[[package]]\nname = \"kit\"\n", &root);
        assert_eq!(errors[0].message, "a package without a name or version");
    }

    /// v2's `a_name_or_version_that_climbs_out_is_an_error` and `a_lockfile_that_is_not_toml_is_an_error`,
    /// for the head of `cargo_gaps` that is carried.
    #[test]
    fn a_name_or_version_no_registry_allows_is_an_error() {
        for (name, version) in [
            ("../../../../victim", "1.0.0"),
            ("itoa", "1.0.0/../../../../../victim"),
            ("a/b", "1.0.0"),
            ("", "1.0.0"),
            ("itoa", ".."),
        ] {
            let text = lock(&[(name, version, Some(REGISTRY))]);
            assert!(sourced(&text).is_err(), "{name} {version}");
        }
        assert!(sourced("[[package]\nname=").is_err());
        assert!(sourced("version = 4\n").unwrap().is_empty());
    }

    #[test]
    fn a_lower_version_in_the_same_range_lags() {
        let at = |v: &str| lock(&[("serde", v, Some(REGISTRY))]);
        let root = sourced(&lock(&[
            ("serde", "1.0.100", Some(REGISTRY)),
            ("serde", "1.0.199", Some(REGISTRY)),
            ("serde", "1.0.200", Some(REGISTRY)),
            ("serde", "1.9.0", Some(REGISTRY)),
            ("serde", "1.2.3-rc.1", Some(REGISTRY)),
            ("serde", "1.2.3", Some(REGISTRY)),
            ("serde", "1.2.4-rc.1", Some(REGISTRY)),
            ("serde", "2.0.0", Some(REGISTRY)),
            ("serde", "0.3.9", Some(REGISTRY)),
            ("serde", "0.4.0", Some(REGISTRY)),
            ("serde", "0.4.1", Some(REGISTRY)),
            ("serde", "0.4.2", Some(REGISTRY)),
            ("serde", "0.0.1", Some(REGISTRY)),
            ("serde", "0.0.2", Some(REGISTRY)),
        ]))
        .unwrap();
        let lagging = |locks: &[(String, String)]| lagging(locks, &root);
        let locks = |a: &str, b: &str| {
            vec![
                ("units/a/Cargo.lock".to_owned(), at(a)),
                ("units/b/Cargo.lock".to_owned(), at(b)),
            ]
        };
        assert!(lagging(&locks("1.0.200", "1.0.200")).is_empty());
        let found = lagging(&locks("1.0.199", "1.0.200"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file, "units/a/Cargo.lock");
        assert_eq!(found[0].rule, "lock-lag");
        let found = lagging(&locks("1.2.3-rc.1", "1.2.3"));
        assert_eq!(found.len(), 1);
        assert!(found[0].message.contains("1.2.3-rc.1 lags serde 1.2.3 of"));
        assert!(lagging(&locks("1.2.3", "1.2.4-rc.1")).is_empty());
        // 1.x and 2.x are two ranges; 0.3 and 0.4 are two ranges; 0.4.1 lags 0.4.2.
        assert!(lagging(&locks("1.9.0", "2.0.0")).is_empty());
        assert!(lagging(&locks("0.3.9", "0.4.0")).is_empty());
        assert_eq!(lagging(&locks("0.4.1", "0.4.2")).len(), 1);
        // 0.0.1 and 0.0.2 are incompatible: two ranges.
        assert!(lagging(&locks("0.0.1", "0.0.2")).is_empty());
        // A path package has no source and is never third-party.
        let path = lock(&[("demo", "0.1.0", None)]);
        assert!(lagging(&[("a".into(), path.clone()), ("b".into(), path)]).is_empty());
        // A package that the root lock lacks is not a lag.
        assert!(lagging(&locks("1.0.50", "1.0.200")).is_empty());
    }
}
