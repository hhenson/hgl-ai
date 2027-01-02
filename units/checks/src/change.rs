//! The `change` command: the change touches one unit, or one library, or the kit, or the
//! contracts, or none of the four (rule 1 of `units/README.md`). A batch (`batch.rs`) may
//! touch more where each of its members alone keeps the rule.
//!
//! From v2: `crates/ci/src/select.rs` (`usable`, `owner`), split: a changed path to its
//! one owner is the core here, and the owners are a unit, a library, the kit, the contracts
//! and the rest in place of a package. The path comparison with the base is `diff.rs` (v2's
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
/// directory under `units/` or `libs/` may have its name (hgl-ai#2656, #3535, #8458).
pub(crate) const RESERVED: [&str; 3] = ["contracts", "kit", "repository"];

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

/// The one owner of a path: `units/<unit>`, `libs/<lib>`, `kit`, `contracts` or `other`.
pub fn owner(path: &str) -> String {
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("units"), Some(unit), Some(_)) => format!("units/{unit}"),
        (Some("libs"), Some(lib), Some(_)) => format!("libs/{lib}"),
        (Some("kit"), Some(_), _) => "kit".into(),
        (Some("contracts"), Some(_), _) => "contracts".into(),
        _ => "other".into(),
    }
}

/// Whether `path` is `libs/<name>/lib.toml`.
pub(crate) fn is_lib_toml(path: &str) -> bool {
    path.strip_prefix("libs/")
        .and_then(|rest| rest.strip_suffix("/lib.toml"))
        .is_some_and(|lib| !lib.is_empty() && !lib.contains('/'))
}

#[derive(Debug, PartialEq, Eq)]
enum ArrayToken<'a> {
    User(&'a str),
    /// A `#` comment inside `users = [...]`: its text, the entry on the same line before it
    /// (if any), and for a standalone comment the entry immediately following it (if any).
    Comment(&'a str, Option<&'a str>, Option<&'a str>),
}

/// Tokenize the `users = [...]` slice into user entries (aligned with `users`) and comments
/// with their line/neighbor attachment.
fn users_array_tokens<'a>(slice: &'a str, users: &'a [String]) -> Option<Vec<ArrayToken<'a>>> {
    let bytes = slice.as_bytes();
    let mut raw: Vec<(bool, Option<&'a str>)> = Vec::new();
    let mut user_idx = 0usize;
    let mut line_user: Option<&'a str> = None;
    let mut tokens: Vec<ArrayToken<'a>> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                line_user = None;
                i += 1;
            }
            b'"' | b'\'' => {
                let quote = bytes[i];
                let triple = bytes.get(i..i + 3) == Some(&[quote, quote, quote]);
                i += if triple { 3 } else { 1 };
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i += 2;
                    } else if triple && bytes.get(i..i + 3) == Some(&[quote, quote, quote]) {
                        i += 3;
                        break;
                    } else if !triple && bytes[i] == quote {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                let u = users.get(user_idx)?.as_str();
                user_idx += 1;
                line_user = Some(u);
                tokens.push(ArrayToken::User(u));
                raw.push((false, Some(u)));
            }
            b'#' => {
                let start = i;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                let text = slice[start..i].trim_end_matches('\r');
                tokens.push(ArrayToken::Comment(text, line_user, None));
                raw.push((true, None));
            }
            _ => i += 1,
        }
    }
    if user_idx != users.len() {
        return None;
    }
    // Attach each standalone comment (no user before it on the same line) to the next user.
    let mut next_user: Option<&'a str> = None;
    for (token, &(is_comment, user)) in tokens.iter_mut().rev().zip(raw.iter().rev()) {
        if !is_comment {
            next_user = user;
        } else if let ArrayToken::Comment(_, None, after) = token {
            *after = next_user;
        }
    }
    Some(tokens)
}

/// Whether editing `before` to `after` on a `lib.toml` only adds or removes `user` in `users`
/// and changes nothing else in the file, including comments and text outside `users`
/// (hgl-ai#8559, #8564).
fn users_only_change(before: &str, after: &str, user: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct LibUsers {
        users: toml::Spanned<Vec<String>>,
    }
    let (Ok(mut before_doc), Ok(mut after_doc)) =
        (before.parse::<toml::Table>(), after.parse::<toml::Table>())
    else {
        return false;
    };
    if before_doc.remove("users").is_none()
        || after_doc.remove("users").is_none()
        || before_doc != after_doc
    {
        return false;
    }
    let (Ok(before_spanned), Ok(after_spanned)) = (
        toml::from_str::<LibUsers>(before),
        toml::from_str::<LibUsers>(after),
    ) else {
        return false;
    };
    let (b_span, a_span) = (before_spanned.users.span(), after_spanned.users.span());
    if before.get(..b_span.start) != after.get(..a_span.start)
        || before.get(b_span.end..) != after.get(a_span.end..)
    {
        return false;
    }
    let (Some(b_slice), Some(a_slice)) = (before.get(b_span), after.get(a_span)) else {
        return false;
    };
    let (before_users, after_users) = (
        before_spanned.users.into_inner(),
        after_spanned.users.into_inner(),
    );
    let before_count = before_users.iter().filter(|u| u.as_str() == user).count();
    let after_count = after_users.iter().filter(|u| u.as_str() == user).count();
    let added = before_count == 0 && after_count == 1;
    let removed = before_count >= 1 && after_count == 0;
    if !added && !removed {
        return false;
    }
    let (Some(b_tokens), Some(a_tokens)) = (
        users_array_tokens(b_slice, &before_users),
        users_array_tokens(a_slice, &after_users),
    ) else {
        return false;
    };
    b_tokens
        .iter()
        .filter(|t| !matches!(t, ArrayToken::User(u) if *u == user))
        .eq(a_tokens
            .iter()
            .filter(|t| !matches!(t, ArrayToken::User(u) if *u == user)))
}

/// Third exception to `one-area` (hgl-ai#8559, #8564): a change of a unit or a library may
/// also add or remove its own name in `users` of one or more `libs/<name>/lib.toml` files,
/// and touch nothing else in those libraries.
fn users_only_allowed(
    diff: &Diff,
    areas: &BTreeMap<String, Vec<&str>>,
    read_before: &dyn Fn(&str) -> Result<Option<String>>,
    read_after: &dyn Fn(&str) -> Result<Option<String>>,
) -> Result<bool> {
    for primary in areas.keys() {
        let Some(user) = primary
            .strip_prefix("units/")
            .or_else(|| primary.strip_prefix("libs/"))
        else {
            continue;
        };
        let mut ok = true;
        for (other, paths) in areas {
            if other == primary {
                continue;
            }
            let Some(provider) = other.strip_prefix("libs/") else {
                ok = false;
                break;
            };
            let lib_toml = format!("libs/{provider}/lib.toml");
            if paths.as_slice() != [lib_toml.as_str()]
                || !diff.modified.contains(lib_toml.as_str())
                || diff.irregular.contains(lib_toml.as_str())
                || diff.mode_changed.contains(lib_toml.as_str())
            {
                ok = false;
                break;
            }
            let (Some(before), Some(after)) = (read_before(&lib_toml)?, read_after(&lib_toml)?)
            else {
                ok = false;
                break;
            };
            if !users_only_change(&before, &after, user) {
                ok = false;
                break;
            }
        }
        if ok {
            return Ok(true);
        }
    }
    Ok(false)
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
fn crossing(
    diff: &Diff,
    read_before: &dyn Fn(&str) -> Result<Option<String>>,
    read_after: &dyn Fn(&str) -> Result<Option<String>>,
) -> Result<Option<(String, String)>> {
    let touched = diff.touched();
    let areas = areas(&touched);
    let Some((_, second)) = areas.iter().nth(1) else {
        return Ok(None);
    };
    // Each is a regular file before and after: a lock that comes, goes or is a link is no
    // refresh.
    let only_dependencies = touched.iter().any(|p| kit_dependency(p))
        && touched.iter().all(|p| {
            diff.modified.contains(*p)
                && !diff.irregular.contains(*p)
                && (kit_dependency(p) || lock(p))
        });
    if only_dependencies
        || allowed_together(&touched, ONE_AREA_TSV)
        || users_only_allowed(diff, &areas, read_before, read_after)?
    {
        return Ok(None);
    }
    let names: Vec<&str> = areas.keys().map(String::as_str).collect();
    Ok(Some((second[0].to_owned(), names.join(" "))))
}

/// The `unit-name` rule on one change: the first path in each directory under `units/` or
/// `libs/` that it touches and that may not have its name, and why. `units` and `libs` are
/// the directories that the change leaves there: one that it removes whole is a cleanup.
fn misnamed(
    diff: &Diff,
    units: &BTreeSet<String>,
    libs: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (area, paths) in areas(&diff.touched()) {
        let (name, kind, present) = if let Some(unit) = area.strip_prefix("units/") {
            (unit, "unit", units.contains(unit))
        } else if let Some(lib) = area.strip_prefix("libs/") {
            (lib, "library", libs.contains(lib))
        } else {
            continue;
        };
        if !present {
            continue;
        }
        let why = if !unit_name(name) {
            format!("not a {kind} name ([a-z0-9][a-z0-9_-]*)")
        } else if RESERVED.contains(&name) {
            "a reserved name, which a target that is no unit has".into()
        } else {
            continue;
        };
        found.push((paths[0].to_owned(), format!("{area}: {why}")));
    }
    found
}

const ONE_AREA: &str = "refused: a v3 change touches one of one unit, one library, the kit, the contracts or the rest;";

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
    for (file, message) in misnamed(&diff, &input.head.units()?, &input.head.libs()?) {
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
    let read_before = |path: &str| -> Result<Option<String>> {
        match &input.base {
            Some(base) => base.read(path),
            None => Ok(None),
        }
    };
    let read_after = |path: &str| -> Result<Option<String>> { input.head.read(path) };
    let crossed = crossing(&diff, &read_before, &read_after)?;
    let message = match batch {
        Batch::Of(members) => {
            for member in &members {
                // A later member may take back a name that this one brings.
                for (at, change) in [
                    ("alone", &member.own),
                    ("merged onto the base", &member.landed),
                ] {
                    let found = misnamed(&change.diff, &change.units, &change.libs);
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
                let member_crossing = |change: &batch::Change| {
                    crossing(
                        &change.diff,
                        &|p| Ok(change.before_lib_tomls.get(p).cloned()),
                        &|p| Ok(change.after_lib_tomls.get(p).cloned()),
                    )
                };
                let (at, (file, names)) = if let Some(crossed) = member_crossing(&member.own)? {
                    ("alone", crossed)
                } else if let Some(crossed) = member_crossing(&member.landed)? {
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

    #[test]
    fn a_library_is_an_area_of_its_own() {
        for (path, owner_) in [
            ("libs/recipe/lib.toml", "libs/recipe"),
            ("libs/recipe/src/lib.rs", "libs/recipe"),
            ("libs/README.md", "other"),
            ("libs", "other"),
        ] {
            assert_eq!(owner(path), owner_, "{path}");
        }
        assert!(
            check(&change(&["libs/recipe/src/lib.rs"]))
                .unwrap()
                .findings()
                .is_empty()
        );
        for second in [
            "libs/capcall/src/lib.rs",
            "units/builder/src/lib.rs",
            "kit/src/lib.rs",
            "contracts/README.md",
            "README.md",
        ] {
            let report = check(&change(&["libs/recipe/src/lib.rs", second])).unwrap();
            assert_eq!(rules(&report).len(), 1, "{second}");
            assert_eq!(rules(&report)[0].0, "one-area", "{second}");
        }
    }

    #[test]
    fn a_library_cannot_have_a_reserved_or_invalid_name_unless_removed_whole() {
        for name in ["kit", "contracts", "repository", "Bad_Name"] {
            let path = format!("libs/{name}/src/lib.rs");
            let report = check(&change(&[&path])).unwrap();
            assert_eq!(rules(&report), [("unit-name", path.as_str())], "{name}");
            let base = [(path.as_str(), "a")];
            let report = check(&input(&base, &[])).unwrap();
            assert_eq!(rules(&report), [], "remove {name}");
        }
    }

    #[test]
    fn a_unit_or_library_may_add_or_remove_only_its_own_name_in_a_providers_lib_toml() {
        let lib_toml = |name: &str, users: &str| {
            format!(
                "name = \"{name}\"\njob = \"Shared {name}.\"\nplatforms = [\"linux-x86_64\"]\nusers = [{users}]\n"
            )
        };
        let recipe = "libs/recipe/lib.toml";
        let capcall = "libs/capcall/lib.toml";

        // Unit adds its own name to one provider, then removes it.
        let before = lib_toml("recipe", "\"tester\"");
        let after = lib_toml("recipe", "\"builder\", \"tester\"");
        let ok_add = input(
            &[("units/builder/Cargo.toml", "a"), (recipe, before.as_str())],
            &[("units/builder/Cargo.toml", "b"), (recipe, after.as_str())],
        );
        let report = check(&ok_add).unwrap();
        assert_eq!(rules(&report), []);
        let ok_remove = input(
            &[("units/builder/Cargo.toml", "b"), (recipe, after.as_str())],
            &[("units/builder/Cargo.toml", "a"), (recipe, before.as_str())],
        );
        assert_eq!(rules(&check(&ok_remove).unwrap()), []);

        // Library adds its own name to two providers in the same change.
        let r_before = lib_toml("recipe", "\"builder\"");
        let r_after = lib_toml("recipe", "\"builder\", \"engine\"");
        let c_before = lib_toml("capcall", "\"builder\"");
        let c_after = lib_toml("capcall", "\"builder\", \"engine\"");
        let lib_ok = input(
            &[
                ("libs/engine/Cargo.toml", "a"),
                (recipe, r_before.as_str()),
                (capcall, c_before.as_str()),
            ],
            &[
                ("libs/engine/Cargo.toml", "b"),
                (recipe, r_after.as_str()),
                (capcall, c_after.as_str()),
            ],
        );
        assert_eq!(rules(&check(&lib_ok).unwrap()), []);

        // Disallowed edits to provider lib.toml are refused.
        let commented_before = format!("# provider note\n{before}");
        let commented_after = format!("# provider note\n{after}");
        let ok_commented = input(
            &[
                ("units/builder/Cargo.toml", "a"),
                (recipe, commented_before.as_str()),
            ],
            &[
                ("units/builder/Cargo.toml", "b"),
                (recipe, commented_after.as_str()),
            ],
        );
        assert_eq!(rules(&check(&ok_commented).unwrap()), []);

        let dropped_comment = after.clone();
        let rewritten_comment = format!("# edited note\n{after}");
        let inside_before = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\n    # keep\n    \"tester\",\n]\n";
        let inside_ok = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\n    \"builder\",\n    # keep\n    \"tester\",\n]\n";
        let inside_stolen = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\n    # keep\n    \"builder\",\n    \"tester\",\n]\n";
        let inside_dropped = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\n    \"builder\",\n    \"tester\",\n]\n";
        let inline_before = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\"tester\", # tester only\n]\n";
        let inline_ok = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\"tester\", # tester only\n    \"builder\",\n]\n";
        let inline_stolen = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\"tester\", \"builder\", # tester only\n]\n";
        for (before_t, after_t) in [(inside_before, inside_ok), (inline_before, inline_ok)] {
            assert_eq!(
                rules(
                    &check(&input(
                        &[("units/builder/Cargo.toml", "a"), (recipe, before_t)],
                        &[("units/builder/Cargo.toml", "b"), (recipe, after_t)],
                    ))
                    .unwrap()
                ),
                []
            );
        }
        for (before_t, after_t) in [
            (inside_before, inside_dropped),
            (inside_before, inside_stolen),
            (inline_before, inline_stolen),
        ] {
            assert_eq!(
                rules(
                    &check(&input(
                        &[("units/builder/Cargo.toml", "a"), (recipe, before_t)],
                        &[("units/builder/Cargo.toml", "b"), (recipe, after_t)],
                    ))
                    .unwrap()
                ),
                [("one-area", "units/builder/Cargo.toml")]
            );
        }
        for (label, bad_after) in [
            ("dropped comment", dropped_comment),
            ("rewritten comment", rewritten_comment),
        ] {
            let bad = input(
                &[
                    ("units/builder/Cargo.toml", "a"),
                    (recipe, commented_before.as_str()),
                ],
                &[
                    ("units/builder/Cargo.toml", "b"),
                    (recipe, bad_after.as_str()),
                ],
            );
            assert_eq!(
                rules(&check(&bad).unwrap()),
                [("one-area", "units/builder/Cargo.toml")],
                "{label}"
            );
        }

        let wrong_user = lib_toml("recipe", "\"tester\", \"other\"");
        let changed_job = after.replace("Shared recipe.", "Changed.");
        let dropped_other = lib_toml("recipe", "\"builder\"");
        let duplicate = lib_toml("recipe", "\"builder\", \"builder\", \"tester\"");
        let noop_comment = format!("{before}# comment\n");
        for (label, bad_after) in [
            ("other user", wrong_user),
            ("job changed", changed_job),
            ("dropped peer", dropped_other),
            ("duplicate self", duplicate),
            ("no-op edit", noop_comment),
        ] {
            let bad = input(
                &[("units/builder/Cargo.toml", "a"), (recipe, before.as_str())],
                &[
                    ("units/builder/Cargo.toml", "b"),
                    (recipe, bad_after.as_str()),
                ],
            );
            assert_eq!(
                rules(&check(&bad).unwrap()),
                [("one-area", "units/builder/Cargo.toml")],
                "{label}"
            );
        }

        // Touching another file in the provider library is refused.
        let extra_file = input(
            &[
                ("units/builder/Cargo.toml", "a"),
                (recipe, before.as_str()),
                ("libs/recipe/src/lib.rs", "a"),
            ],
            &[
                ("units/builder/Cargo.toml", "b"),
                (recipe, after.as_str()),
                ("libs/recipe/src/lib.rs", "b"),
            ],
        );
        assert_eq!(rules(&check(&extra_file).unwrap()).len(), 1);
        assert_eq!(rules(&check(&extra_file).unwrap())[0].0, "one-area");

        // Adding a new lib.toml in the provider is refused.
        let added_lib = input(
            &[("units/builder/Cargo.toml", "a")],
            &[("units/builder/Cargo.toml", "b"), (recipe, after.as_str())],
        );
        assert_eq!(rules(&check(&added_lib).unwrap())[0].0, "one-area");

        // Kit cannot use this exception.
        let kit_after = lib_toml("recipe", "\"kit\", \"tester\"");
        let kit_try = input(
            &[("kit/Cargo.toml", "a"), (recipe, before.as_str())],
            &[("kit/Cargo.toml", "b"), (recipe, kit_after.as_str())],
        );
        assert_eq!(rules(&check(&kit_try).unwrap())[0].0, "one-area");
    }
}
