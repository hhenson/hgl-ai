//! The `change` command: the change touches one unit, or the kit, or the contracts, or
//! none of the three (rule 1 of `units/README.md`). A batch (`batch.rs`) may touch more
//! where each of its members alone keeps the rule.
//!
//! From v2: `crates/ci/src/select.rs` (`usable`, `owner`), split: a changed path to its
//! one owner is the core here, and the owners are a unit, the kit, the contracts and the
//! rest in place of a package. The path comparison with the base is `diff.rs` (v2's
//! `structure` step). `metadata`, `load`, `scan_reads` and `choose` are the test runner's
//! and are not carried, nor is the changed-path list of a driver (`changed_from`): the
//! change is what the trees say, and no environment replaces it. The rule is
//! `ci/v3-gate.sh`'s own change rule, which the gate leaves to this unit once it exists.
//! README.md, "The native selection", says how a caller reads the exit and the areas.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use hgl_ai_kit::command::{Ctx, Done};
use serde_json::json;

use crate::{
    batch::{self, Batch},
    copies,
    diff::Diff,
    finding::{Finding, Report},
    options::Options,
    source::Input,
    test_sleeps, test_time,
};

/// The targets that are no unit: a caller names one where it names a unit, so no
/// directory under `units/` may have its name (hgl-ai#2656, #3535).
const RESERVED: [&str; 3] = ["contracts", "kit", "repository"];

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, true)?;
    check(&Input::read(ctx, &options, true)?)?
        .only(&options.rules)
        .finish()
}

/// A plain repository path: relative, with no empty, `.` or `..` part.
pub fn usable(path: &str) -> bool {
    !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A unit's directory name: `[a-z0-9][a-z0-9_-]*`.
fn unit_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The one owner of a path: `units/<unit>`, `kit`, `contracts` or `other`.
pub fn owner(path: &str) -> String {
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("units"), Some(unit), Some(_)) => format!("units/{unit}"),
        (Some("kit"), Some(_), _) => "kit".into(),
        (Some("contracts"), Some(_), _) => "contracts".into(),
        _ => "other".into(),
    }
}

/// `kit/Cargo.toml` or `kit/Cargo.lock`: the kit's dependency files.
fn kit_dependency(path: &str) -> bool {
    matches!(path, "kit/Cargo.toml" | "kit/Cargo.lock")
}

/// The lock file of a unit or of a repository-wide test: `units/<unit>/Cargo.lock`,
/// `integration/<test>/Cargo.lock`. Each names what the kit depends on.
fn lock(path: &str) -> bool {
    path.strip_prefix("units/")
        .or_else(|| path.strip_prefix("integration/"))
        .and_then(|rest| rest.strip_suffix("/Cargo.lock"))
        .is_some_and(|unit| !unit.is_empty() && !unit.contains('/'))
}

pub(crate) const ONE_AREA_TSV: &str = include_str!("../one-area.tsv");

/// A policy row permits its first path to change with any of its companions.
fn allowed_together(touched: &BTreeSet<&str>, table: &str) -> bool {
    fn matches(path: &str, entry: &str) -> bool {
        path == entry || (entry.ends_with('/') && path.starts_with(entry))
    }

    table
        .lines()
        .filter(|row| !row.starts_with('#'))
        .any(|row| {
            let Some((required, _)) = row.split_once('\t') else {
                return false;
            };
            touched.iter().any(|path| matches(path, required))
                && touched
                    .iter()
                    .all(|path| row.split('\t').any(|entry| matches(path, entry)))
        })
}

/// Each area that a change touches, with the changed paths in it, in path order.
fn areas<'a>(touched: &BTreeSet<&'a str>) -> BTreeMap<String, Vec<&'a str>> {
    let mut areas: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in touched {
        areas.entry(owner(path)).or_default().push(path);
    }
    areas
}

/// The one-area rule on one change: where it is broken, the first path of the second area
/// and the names of the areas.
fn crossing(diff: &Diff) -> Option<(String, String)> {
    let touched = diff.touched();
    let areas = areas(&touched);
    let (_, second) = areas.iter().nth(1)?;
    // Each is a regular file before and after: a lock that comes, goes or is a link is no
    // refresh.
    let only_dependencies = touched.iter().any(|p| kit_dependency(p))
        && touched.iter().all(|p| {
            diff.modified.contains(*p)
                && !diff.irregular.contains(*p)
                && (kit_dependency(p) || lock(p))
        });
    if only_dependencies || allowed_together(&touched, ONE_AREA_TSV) {
        return None;
    }
    let names: Vec<&str> = areas.keys().map(String::as_str).collect();
    Some((second[0].to_owned(), names.join(" ")))
}

/// The `unit-name` rule on one change: the first path in each directory under `units/` that
/// it touches and that may not have its name, and why. `units` are the directories that the
/// change leaves there: one that it removes whole is a cleanup.
fn misnamed(diff: &Diff, units: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (area, paths) in areas(&diff.touched()) {
        let Some(unit) = area.strip_prefix("units/") else {
            continue;
        };
        if !units.contains(unit) {
            continue;
        }
        let why = if !unit_name(unit) {
            "not a unit name ([a-z0-9][a-z0-9_-]*)"
        } else if RESERVED.contains(&unit) {
            "a reserved name, which a target that is no unit has"
        } else {
            continue;
        };
        found.push((paths[0].to_owned(), format!("{area}: {why}")));
    }
    found
}

const ONE_AREA: &str =
    "refused: a v3 change touches one of one unit, the kit, the contracts or the rest;";

pub fn check(input: &Input) -> Result<Report> {
    if input.base.is_none() && input.git.is_none() {
        bail!("a change needs a base: --base REV, or a request with `base`");
    }
    let diff = input.diff()?;
    let touched = diff.touched();
    for path in &touched {
        if !usable(path) {
            bail!("{path}: not a plain repository path");
        }
    }
    let areas = areas(&touched);
    let mut report = Report::new("change");
    report.set("areas", json!(areas.keys().collect::<Vec<_>>()));
    crate::release_workflow::check_removal(&diff, &mut report);
    for (file, message) in misnamed(&diff, &input.head.units()?) {
        report.push(Finding::new("unit-name", file, message));
    }
    // Before the batch's members, which return early: the sum of a batch keeps it too.
    if let Some(base) = &input.base {
        report.extend(test_sleeps::check(
            input.head.as_ref(),
            base.as_ref(),
            &diff,
        )?);
        report.extend(test_time::check(input.head.as_ref(), base.as_ref(), &diff)?);
        report.extend(copies::check(input.head.as_ref(), base.as_ref(), &diff)?);
        report.note(copies::SCOPE);
        report.set("reads", json!({ "new-copy": ["rust"] }));
    }
    // A batch may cross areas where each member alone keeps the rule (hgl-ai#3075), and
    // each must keep it, also where the members' sum does. A request gives trees and no
    // commits, so it is never one.
    let batch = match &input.git {
        Some((root, base)) => batch::read(root, base)?,
        None => Batch::No,
    };
    let crossed = crossing(&diff);
    let message = match batch {
        Batch::Of(members) => {
            for member in &members {
                // A later member may take back a name that this one brings.
                for (at, change) in [
                    ("alone", &member.own),
                    ("merged onto the base", &member.landed),
                ] {
                    let found = misnamed(&change.diff, &change.units);
                    if found.is_empty() {
                        continue;
                    }
                    for (file, message) in found {
                        let message = format!(
                            "{message}; batch member #{} at {} {at}",
                            member.pr, member.head
                        );
                        report.push(Finding::new("unit-name", file, message));
                    }
                    break;
                }
                let (at, (file, names)) = if let Some(crossed) = crossing(&member.own.diff) {
                    ("alone", crossed)
                } else if let Some(crossed) = crossing(&member.landed.diff) {
                    ("merged onto the base", crossed)
                } else {
                    continue;
                };
                report.push(Finding::new(
                    "one-area",
                    file,
                    format!(
                        "{ONE_AREA} batch member #{} at {} {at} touches {names}",
                        member.pr, member.head
                    ),
                ));
            }
            return Ok(report);
        }
        // Refused whatever it touches: its sum may hide a member that crosses areas.
        Batch::Unproven(why) => Some(format!(
            "{ONE_AREA} this one touches {} and is no batch: {why}",
            areas.keys().cloned().collect::<Vec<_>>().join(" ")
        )),
        Batch::No => crossed
            .as_ref()
            .map(|(_, names)| format!("{ONE_AREA} this one touches {names}")),
    };
    if let Some(message) = message {
        let file = match crossed {
            Some((file, _)) => file,
            None => touched.first().map_or(".", |path| path).to_owned(),
        };
        report.push(Finding::new("one-area", file, message));
    }
    Ok(report)
}

/// The findings of one rule on the change from `base` to `head`, for the tests of each rule.
#[cfg(test)]
pub(crate) fn found(
    rule: &str,
    base: crate::source::Mem,
    head: crate::source::Mem,
) -> Vec<Finding> {
    let input = Input {
        head: Box::new(head),
        base: Some(Box::new(base)),
        git: None,
    };
    let report = check(&input).unwrap();
    let findings = report.findings().iter();
    findings.filter(|f| f.rule == rule).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn input(base: &[(&str, &str)], head: &[(&str, &str)]) -> Input {
        Input {
            head: Box::new(Mem::new(head.iter().copied())),
            base: Some(Box::new(Mem::new(base.iter().copied()))),
            git: None,
        }
    }

    /// The change of `files` from a base that has each one at "a".
    fn change(files: &[&str]) -> Input {
        let base: Vec<_> = files.iter().map(|f| (*f, "a")).collect();
        let head: Vec<_> = files.iter().map(|f| (*f, "b")).collect();
        input(&base, &head)
    }

    fn rules(report: &Report) -> Vec<(&'static str, &str)> {
        report
            .findings()
            .iter()
            .map(|f| (f.rule, f.file.as_str()))
            .collect()
    }

    #[test]
    fn only_a_plain_repository_path_is_usable() {
        for path in ["a", "units/tree/src/lib.rs", "kit/Cargo.toml"] {
            assert!(usable(path), "{path}");
        }
        for path in ["/etc/passwd", "crates/../Cargo.lock", "a//b", "./a", ""] {
            assert!(!usable(path), "{path}");
        }
        let error = check(&change(&["units/../x"])).err().expect("refused");
        assert!(error.to_string().contains("not a plain repository path"));
    }

    #[test]
    fn a_path_has_one_owner() {
        for (path, owner_) in [
            ("units/tree/src/lib.rs", "units/tree"),
            ("units/tree/Cargo.lock", "units/tree"),
            ("kit/src/lib.rs", "kit"),
            ("contracts/README.md", "contracts"),
            ("units/README.md", "other"),
            ("ci/v3-gate.sh", "other"),
            ("README.md", "other"),
            ("kit", "other"),
        ] {
            assert_eq!(owner(path), owner_, "{path}");
        }
    }

    #[test]
    fn one_unit_the_kit_the_contracts_or_the_rest_passes() {
        for file in [
            "units/tree/src/lib.rs",
            "kit/src/lib.rs",
            "contracts/a/b.json",
            "README.md",
        ] {
            assert!(
                check(&change(&[file])).unwrap().findings().is_empty(),
                "{file}"
            );
        }
        assert!(check(&change(&[])).unwrap().findings().is_empty());
    }

    #[test]
    fn a_change_that_touches_two_areas_is_refused() {
        for second in [
            "units/cap/src/lib.rs",
            "kit/src/lib.rs",
            "contracts/README.md",
            "ci/v3-hub-units.txt",
            "docs/units.md",
            "units/README.md",
        ] {
            let report = check(&change(&["units/tree/src/lib.rs", second])).unwrap();
            let found = rules(&report);
            assert_eq!(found.len(), 1, "{second}: {found:?}");
            assert_eq!(found[0].0, "one-area", "{second}");
            assert!(
                report.findings()[0]
                    .message
                    .starts_with("refused: a v3 change touches one of"),
                "{second}"
            );
        }
    }

    #[test]
    fn the_file_is_the_first_path_of_the_second_area() {
        let report = check(&change(&["z.md", "kit/b.rs", "kit/a.rs", "README.md"])).unwrap();
        // The areas are kit, other: the second holds README.md and z.md.
        assert_eq!(rules(&report), [("one-area", "README.md")]);
    }

    #[test]
    fn a_row_requires_its_first_entry_and_covers_every_path() {
        let table = "assets/\tunits/demo/tests/assets.rs\tcontracts/demo/examples/";
        let asset = "assets/a.txt";
        let tests = "units/demo/tests/assets.rs";
        let example = "contracts/demo/examples/ok/a.json";
        let files = BTreeSet::from([asset, "assets/b.txt", tests, example]);
        assert!(allowed_together(&files, table));
        assert!(allowed_together(&BTreeSet::from([asset, example]), table));
        assert!(!allowed_together(&BTreeSet::from([tests, example]), table));

        for extra in [
            "contracts/README.md",
            "contracts/demo/examples-old/ok/a.json",
            "units/demo/tests/assets.rs.bak",
            "units/tree/src/lib.rs",
            "kit/src/lib.rs",
        ] {
            let mut touched = files.clone();
            touched.insert(extra);
            assert!(!allowed_together(&touched, table), "{extra}");
        }
    }

    #[test]
    fn a_recipe_and_a_contract_example_touch_two_areas() {
        let recipe = "recipes/a.toml";
        let example = "contracts/builder/file.builder.recipe.v1.examples/ok/x.json";
        let report = check(&change(&[recipe, example])).unwrap();
        assert_eq!(rules(&report), [("one-area", recipe)]);
        assert_eq!(owner(example), "contracts");
    }

    #[test]
    fn only_the_kits_dependencies_may_refresh_the_lock_files() {
        let refresh = [
            "kit/Cargo.toml",
            "units/tree/Cargo.lock",
            "units/rules/Cargo.lock",
            "integration/landing/Cargo.lock",
        ];
        assert!(check(&change(&refresh)).unwrap().findings().is_empty());
        assert!(
            check(&change(&["kit/Cargo.lock", "units/tree/Cargo.lock"]))
                .unwrap()
                .findings()
                .is_empty()
        );
        // Kit source with a unit's lock, or the kit's manifest with a unit's source.
        for second in [
            ["units/rules/Cargo.lock", "kit/src/lib.rs"],
            ["kit/Cargo.toml", "units/tree/src/lib.rs"],
            ["kit/Cargo.toml", "units/tree/Cargo.toml"],
            ["kit/Cargo.toml", "units/tree/sub/Cargo.lock"],
            ["kit/Cargo.toml", "integration/landing/src/lib.rs"],
        ] {
            let found = rules(&check(&change(&second)).unwrap()).len();
            assert_eq!(found, 1, "{second:?}");
        }
        // Unit locks alone need no exception: they are one area each, and two are two.
        assert_eq!(
            check(&change(&[
                "units/tree/Cargo.lock",
                "units/rules/Cargo.lock"
            ]))
            .unwrap()
            .findings()
            .len(),
            1
        );
    }

    #[test]
    fn a_refresh_takes_only_locks_that_are_there_before_and_after() {
        let base = [
            ("kit/Cargo.toml", "a"),
            ("units/tree/Cargo.lock", "a"),
            ("units/cap/Cargo.lock", "a"),
        ];
        let refreshed = [
            ("kit/Cargo.toml", "b"),
            ("units/tree/Cargo.lock", "b"),
            ("units/cap/Cargo.lock", "b"),
        ];
        assert_eq!(rules(&check(&input(&base, &refreshed)).unwrap()), []);
        // A lock of a unit that is not there, a lock that goes, and the kit's manifest.
        let mut ghost = refreshed.to_vec();
        ghost.push(("units/ghost/Cargo.lock", "b"));
        for (head, file) in [
            (&ghost[..], "units/cap/Cargo.lock"),
            (&refreshed[..2], "units/cap/Cargo.lock"),
            (&refreshed[1..], "units/cap/Cargo.lock"),
        ] {
            let report = check(&input(&base, head)).unwrap();
            assert_eq!(rules(&report), [("one-area", file)], "{head:?}");
        }
    }

    #[test]
    fn a_change_that_adds_the_checks_manifest_again_is_not_exempt() {
        let report = check(&input(
            &[("README.md", "a")],
            &[
                ("README.md", "b"),
                ("units/checks/Cargo.toml", "[package]"),
                ("contracts/checks/hub.toml", "x"),
            ],
        ))
        .unwrap();
        assert_eq!(rules(&report), [("one-area", "README.md")]);
    }

    #[test]
    fn a_unit_does_not_take_the_name_of_another_target() {
        for name in ["kit", "contracts", "repository"] {
            let path = format!("units/{name}/src/lib.rs");
            let report = check(&change(&[&path])).unwrap();
            assert_eq!(rules(&report), [("unit-name", path.as_str())], "{name}");
        }
        for path in ["units/kits/src/lib.rs", "units/repository"] {
            assert_eq!(rules(&check(&change(&[path])).unwrap()), [], "{path}");
        }
    }

    #[test]
    fn a_misnamed_directory_may_be_removed_whole() {
        for name in ["kit", "contracts", "repository", "Bad_Name"] {
            let (one, two) = (format!("units/{name}/a.rs"), format!("units/{name}/b.rs"));
            let base = [(one.as_str(), "a"), (two.as_str(), "a")];
            let report = check(&input(&base, &[])).unwrap();
            assert_eq!(rules(&report), [], "{name}");
            // What is left of it still has the name.
            let report = check(&input(&base, &base[1..])).unwrap();
            assert_eq!(rules(&report), [("unit-name", one.as_str())], "{name}");
        }
    }

    #[test]
    fn a_name_that_is_not_a_unit_name_is_found() {
        for name in ["Bad_Name", "_x", "a b", "-x", "a.b"] {
            let path = format!("units/{name}/src/lib.rs");
            let report = check(&change(&[&path])).unwrap();
            assert_eq!(rules(&report), [("unit-name", path.as_str())], "{name}");
        }
        for name in ["tree", "0x", "a_b-c", "a1"] {
            let path = format!("units/{name}/src/lib.rs");
            assert!(
                check(&change(&[&path])).unwrap().findings().is_empty(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_change_with_no_base_is_refused() {
        let input = Input {
            head: Box::new(Mem::default()),
            base: None,
            git: None,
        };
        let error = check(&input).err().expect("refused");
        assert!(error.to_string().contains("needs a base"), "{error}");
    }
}
