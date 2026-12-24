//! The `contracts` command (cmd.checks.contracts.v1): against the base, nothing of a
//! contract is removed or made stricter inside a major version, and a closed list of values
//! gains none; an example is never changed; an addition has an example; a major version's
//! files go only when no `unit.toml` names it. Without a base only the files are judged:
//! every JSON file under `contracts/` parses, each schema has an `ok` and a `bad` example,
//! and an open list is written as one, with an `ok` example of an unknown value.
//!
//! Moved from v2 (crates/ci): `ci v3-contracts` (`v3.rs`, `contract_errors`: the files),
//! the lost/new/kept comparison of `compare_tests::compare` (here over the files of the
//! contracts and over their properties), the comparison of a list with its copy at the
//! base of `test_sleeps::against_merge_base` (here: no base, no comparison; where the
//! base lacks a contract, only the files are judged) and `structure::tier3_errors` (a
//! new entry needs an origin: here, a new property needs an `ok` example that carries it).
//! Comparing two schemas has no v2 source (`schema.rs`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;
use hgl_ai_kit::command::{Ctx, Done};
use serde_json::{Value, json};

use crate::{
    diff::Diff,
    finding::{Finding, Report},
    options::Options,
    schema,
    source::{Input, Source, git, nul_fields},
};

const DIR: &str = "contracts/";
const SCHEMA: &str = ".schema.json";

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, true)?;
    check(&Input::read(ctx, &options, false)?)?.finish()
}

/// The contract's id and the kind of file, from a path under `contracts/`:
/// `(<dir>/<id>, "schema" | "ok" | "bad")`.
fn classify(path: &str) -> Option<(String, &'static str)> {
    if let Some(id) = path.strip_suffix(SCHEMA) {
        return Some((id.to_owned(), "schema"));
    }
    let (id, rest) = path.split_once(".examples/")?;
    let (kind, file) = rest.split_once('/')?;
    // An example is a `.json` file directly in the directory.
    if file.contains('/') || !file.ends_with(".json") {
        return None;
    }
    match kind {
        "ok" => Some((id.to_owned(), "ok")),
        "bad" => Some((id.to_owned(), "bad")),
        _ => None,
    }
}

fn contract_paths(tree: &dyn Source) -> Result<Vec<String>> {
    Ok(tree
        .paths()?
        .into_iter()
        .filter(|p| p.starts_with(DIR))
        .collect())
}

/// A base link can hide a schema root or change how a reference path resolves.
/// Detect links from Git's tree modes without following them on the checkout host.
fn base_has_links(input: &Input) -> Result<bool> {
    let Some((root, commit)) = &input.git else {
        return Ok(false);
    };
    let entries = git(root, &["ls-tree", "-r", "-z", commit, "--", DIR])?;
    Ok(nul_fields(&entries).any(|entry| entry.starts_with("120000 ")))
}

/// The same for the head, whose links can redirect a base reference: a link in the index
/// or on the disk, also one in the place of a directory. None is followed.
fn head_has_links(input: &Input, paths: &[String]) -> Result<bool> {
    let Some((root, _)) = &input.git else {
        return Ok(false);
    };
    let entries = git(root, &["ls-files", "-s", "-z", "--", DIR])?;
    if nul_fields(&entries).any(|entry| entry.starts_with("120000 ")) {
        return Ok(true);
    }
    let places: BTreeSet<&Path> = paths
        .iter()
        .flat_map(|path| Path::new(path).ancestors())
        .filter(|place| !place.as_os_str().is_empty())
        .collect();
    Ok(places.iter().any(|place| root.join(place).is_symlink()))
}

/// What is in the first list and not in the second, what is in the second and not in the
/// first, and what both have: `compare_tests::compare`, for any names (a name twice is
/// kept as often as both have it).
pub fn lost_new_kept<'a>(
    before: impl IntoIterator<Item = &'a str>,
    after: impl IntoIterator<Item = &'a str>,
) -> [Vec<&'a str>; 3] {
    fn count<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
        let mut counts = BTreeMap::new();
        for name in names {
            *counts.entry(name).or_default() += 1;
        }
        counts
    }
    let (before, after) = (count(before), count(after));
    let mut groups = [vec![], vec![], vec![]];
    let names: BTreeSet<&str> = before.keys().chain(after.keys()).copied().collect();
    for name in names {
        let old = before.get(name).copied().unwrap_or(0);
        let new = after.get(name).copied().unwrap_or(0);
        let kept = old.min(new);
        for (group, n) in groups.iter_mut().zip([old - kept, new - kept, kept]) {
            group.extend(std::iter::repeat_n(name, n));
        }
    }
    groups
}

/// The ids that the `unit.toml` files of the head name, in `provides` or `consumes`.
fn named_ids(head: &dyn Source) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for path in head.paths()? {
        let is_unit = path
            .strip_prefix("units/")
            .and_then(|p| p.strip_suffix("/unit.toml"))
            .is_some_and(|name| !name.contains('/'));
        if !is_unit {
            continue;
        }
        let Some(text) = head.read(&path)? else {
            continue;
        };
        // A unit.toml that does not parse is the units rules' to report.
        let Ok(doc) = text.parse::<toml::Table>() else {
            continue;
        };
        for key in ["provides", "consumes"] {
            if let Some(list) = doc.get(key).and_then(toml::Value::as_array) {
                ids.extend(list.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            }
        }
    }
    Ok(ids)
}

/// The file checks of `ci v3-contracts`, and with a base the comparison.
pub fn check(input: &Input) -> Result<Report> {
    let diff = if input.base.is_some() {
        input.diff()?
    } else {
        Diff::default()
    };
    check_with(input, &diff)
}

/// `check`, against the change `diff` that the base and the head make.
fn check_with(input: &Input, diff: &Diff) -> Result<Report> {
    let mut report = Report::new("contracts");
    let head = input.head.as_ref();
    let head_paths = contract_paths(head)?;
    let present: BTreeSet<&str> = head_paths.iter().map(String::as_str).collect();
    let mut head_schemas = BTreeMap::new();
    for path in &head_paths {
        if !path.ends_with(".json") {
            continue;
        }
        let text = head.read(path)?.unwrap_or_default();
        match serde_json::from_str::<Value>(&text) {
            Ok(schema) if path.ends_with(SCHEMA) => {
                head_schemas.insert(path.as_str(), schema);
            }
            Ok(_) => {}
            Err(error) => report.push(Finding::new(
                "not-json",
                path,
                format!("does not parse as JSON: {error}"),
            )),
        }
    }
    let ids: Vec<&str> = head_paths
        .iter()
        .filter_map(|p| p.strip_suffix(SCHEMA))
        .collect();
    for id in &ids {
        for kind in ["ok", "bad"] {
            let found = head_paths
                .iter()
                .any(|p| classify(p).is_some_and(|(i, k)| i == *id && k == kind));
            if !found {
                report.push(Finding::new(
                    "no-example",
                    format!("{id}{SCHEMA}"),
                    format!("no {kind} example in {id}.examples/{kind}/"),
                ));
            }
        }
    }
    for (path, schema) in &head_schemas {
        open_lists(&mut report, head, &head_paths, path, schema)?;
    }
    let Some(base) = &input.base else {
        report.set("compared", json!(false));
        return Ok(report);
    };
    report.set("compared", json!(true));
    let base_paths = contract_paths(base.as_ref())?;
    let [lost, added, _kept] = lost_new_kept(
        base_paths.iter().map(String::as_str),
        head_paths.iter().map(String::as_str),
    );
    let named = named_ids(head)?;
    // Files that are gone: an example of a contract that stays is a changed example; a
    // contract that is gone, with its files, is a major version that went.
    for path in &lost {
        let Some((id, kind)) = classify(path) else {
            continue;
        };
        let schema_stays = present.contains(format!("{id}{SCHEMA}").as_str());
        if kind == "schema" {
            let bare = id.rsplit('/').next().unwrap_or(&id);
            if named.contains(bare) {
                report.push(Finding::new(
                    "version-in-use",
                    *path,
                    format!("{bare} goes, and a unit.toml names it"),
                ));
            }
        } else if schema_stays {
            report.push(Finding::new(
                "example-changed",
                *path,
                "an example is never removed inside a major version",
            ));
        }
    }
    // The examples that this change adds, whole: a new property needs one that carries it.
    let mut new_examples: Vec<(String, Value)> = Vec::new();
    for path in &added {
        if !classify(path).is_some_and(|(_, kind)| kind == "ok") {
            continue;
        }
        let text = head.read(path)?;
        if let Some(value) = text.and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            new_examples.push(((*path).to_owned(), value));
        }
    }
    let was: BTreeSet<&str> = base_paths.iter().map(String::as_str).collect();
    // Reuse unchanged schemas, but read changed and removed referrers at the base.
    let touched = diff.touched();
    let mut before = BTreeMap::new();
    for &path in &touched {
        if path.ends_with(SCHEMA)
            && was.contains(path)
            && let Some(text) = base.read(path)?
            && let Ok(schema) = serde_json::from_str::<Value>(&text)
        {
            before.insert(path, schema);
        }
    }
    let mut old_schemas: BTreeMap<_, _> = head_schemas
        .iter()
        .filter(|(path, _)| !touched.contains(**path))
        .chain(&before)
        .map(|(&path, schema)| (path, schema))
        .collect();
    // Follow references through files of any suffix when the base tree's
    // paths are sufficient to resolve them.
    let mut unresolved = base_has_links(input)? || head_has_links(input, &head_paths)?;
    let mut pending = Vec::new();
    if !unresolved {
        for (path, schema) in &old_schemas {
            schema::referenced_files(path, schema, &mut pending);
        }
    }
    let mut aliases = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(path) = pending.pop() {
        if !was.contains(path.as_str()) {
            unresolved = true;
            break;
        }
        if old_schemas.contains_key(path.as_str()) || !seen.insert(path.clone()) {
            continue;
        }
        let Some(value) = base
            .read(&path)?
            .and_then(|text| serde_json::from_str(&text).ok())
        else {
            unresolved = true;
            break;
        };
        schema::referenced_files(&path, &value, &mut pending);
        aliases.push((path, value));
    }
    // No comparison reads an alias. One that changed can lead an old caller to another
    // target, which knows less than the caller did of its fields.
    for (path, was) in &aliases {
        let now = head
            .read(path)?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        unresolved |= now.as_ref() != Some(was);
    }
    old_schemas.extend(aliases.iter().map(|(path, value)| (path.as_str(), value)));
    let shared = schema::shared_targets(&old_schemas);
    for path in touched {
        if !present.contains(path) || !was.contains(path) {
            continue;
        }
        let Some((id, kind)) = classify(path) else {
            continue;
        };
        // A kept file that the change touched and that differs: whether git shows it as
        // modified, typechanged or the target of a rename over it.
        if kind == "schema" {
            if let (Some(old), Some(new)) = (before.get(path), head_schemas.get(path))
                && old != new
            {
                // An unresolved or redirected edge could lead to any target.
                let found =
                    schema::compare_in_context(old, new, unresolved || shared.contains(path));
                changed_schema(&mut report, found, path, &id, &new_examples);
            }
        } else if base.read(path)? != head.read(path)? {
            report.push(Finding::new(
                "example-changed",
                path,
                "an example is never changed inside a major version",
            ));
        }
    }
    Ok(report)
}

/// Each open list of a schema is written as one, and an `ok` example holds a value that
/// its description does not name.
fn open_lists(
    report: &mut Report,
    head: &dyn Source,
    head_paths: &[String],
    path: &str,
    schema: &Value,
) -> Result<()> {
    let lists = schema::open_lists(schema);
    if lists.is_empty() {
        return Ok(());
    }
    let id = path.strip_suffix(SCHEMA).unwrap_or(path);
    let mut examples = Vec::new();
    for example in head_paths {
        if classify(example).is_some_and(|(i, kind)| i == id && kind == "ok") {
            let text = head.read(example)?.unwrap_or_default();
            // One that does not parse is `not-json`.
            examples.extend(serde_json::from_str::<Value>(&text).ok());
        }
    }
    for list in lists {
        let unknown = |v: &Value| {
            v.as_str()
                .is_some_and(|v| !list.known.iter().any(|k| k == v))
        };
        let shown = examples
            .iter()
            .any(|e| schema::values_at(e, &list.at).into_iter().any(unknown));
        let wrong = match list.wrong {
            Some(wrong) => wrong,
            None if !shown => "no ok example has a value that its description does not name",
            None => continue,
        };
        let at = if list.at.is_empty() {
            "the schema"
        } else {
            &list.at
        };
        report.push(Finding::new("open-list", path, format!("{at}: {wrong}")));
    }
    Ok(())
}

/// A schema that is in both trees and differs.
fn changed_schema(
    report: &mut Report,
    found: schema::Comparison,
    path: &str,
    id: &str,
    new_examples: &[(String, Value)],
) {
    for change in found.refused {
        report.push(Finding::new(
            change.kind.rule(),
            path,
            format!("{}: {}", change.at, change.message),
        ));
    }
    let ok_dir = format!("{id}.examples/ok/");
    for property in found.added {
        let has_origin = new_examples
            .iter()
            .any(|(p, v)| p.starts_with(&ok_dir) && schema::carries_at(v, &property));
        if !has_origin {
            report.push(Finding::new(
                "no-example",
                path,
                format!("{property} is new and no new ok example carries it at that place"),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    #[test]
    fn a_kept_file_that_git_shows_as_a_rename_target_is_still_compared() {
        // Git reports a deleted file and a kept one it resembles as `R old -> kept`: the
        // kept path is then in `moved` and not in `modified`. Its content decides.
        let base = contract(&schema(""));
        let mut head = contract(&schema("").replace(r#""id":{"type":"string"},"#, ""));
        head[1].1 = r#"{"id":"b"}"#.into();
        let diff = Diff {
            moved: [(
                format!("{ID}.schema.json"),
                "contracts/demo/gone".to_owned(),
            )]
            .into(),
            removed: ["contracts/demo/gone".to_owned()].into(),
            ..Diff::default()
        };
        let mut both = diff;
        both.moved.insert(
            format!("{ID}.examples/ok/one.json"),
            "contracts/demo/gone2".into(),
        );
        let report = check_with(&input(head, Some(base)), &both).unwrap();
        let rules: Vec<&str> = report.findings().iter().map(|f| f.rule).collect();
        assert!(rules.contains(&"field-removed"), "{rules:?}");
        assert!(rules.contains(&"example-changed"), "{rules:?}");
    }

    const ID: &str = "contracts/demo/evt.demo.done.v1";

    fn schema(extra: &str) -> String {
        format!(
            r#"{{"type":"object","required":["id"],"properties":{{"id":{{"type":"string"}},"n":{{"type":"integer","minimum":0}}{extra}}}}}"#
        )
    }

    fn contract(sch: &str) -> Vec<(String, String)> {
        vec![
            (format!("{ID}.schema.json"), sch.to_owned()),
            (format!("{ID}.examples/ok/one.json"), r#"{"id":"a"}"#.into()),
            (format!("{ID}.examples/bad/one.json"), r#"{"n":1}"#.into()),
        ]
    }

    fn input(head: Vec<(String, String)>, base: Option<Vec<(String, String)>>) -> Input {
        Input {
            head: Box::new(Mem::new(head)),
            base: base.map(|b| Box::new(Mem::new(b)) as Box<dyn Source>),
            git: None,
        }
    }

    fn found(
        head: Vec<(String, String)>,
        base: Option<Vec<(String, String)>>,
    ) -> Vec<(String, String)> {
        let report = check(&input(head, base)).unwrap();
        report
            .findings()
            .iter()
            .map(|f| (f.rule.to_owned(), f.file.clone()))
            .collect()
    }

    fn rules(head: Vec<(String, String)>, base: Option<Vec<(String, String)>>) -> Vec<String> {
        let mut r: Vec<String> = found(head, base)
            .into_iter()
            .map(|(rule, _)| rule)
            .collect();
        r.sort();
        r
    }

    fn with(mut files: Vec<(String, String)>, path: &str, text: &str) -> Vec<(String, String)> {
        files.retain(|(p, _)| p != path);
        files.push((path.to_owned(), text.to_owned()));
        files
    }

    fn without(mut files: Vec<(String, String)>, path: &str) -> Vec<(String, String)> {
        files.retain(|(p, _)| p != path);
        files
    }

    #[test]
    fn each_contract_parses_and_has_an_ok_and_a_bad_example() {
        let complete = contract(&schema(""));
        assert!(rules(complete.clone(), None).is_empty());
        let empty = input(vec![], None);
        assert!(check(&empty).unwrap().findings().is_empty());
        let lacking = without(complete.clone(), &format!("{ID}.examples/bad/one.json"));
        assert_eq!(
            found(lacking, None),
            [("no-example".into(), format!("{ID}.schema.json"))]
        );
        let broken = with(
            complete.clone(),
            &format!("{ID}.examples/bad/one.json"),
            "{",
        );
        assert_eq!(
            found(broken, None),
            [("not-json".into(), format!("{ID}.examples/bad/one.json"))]
        );
        // An example only in a nested directory is not one of the contract's examples.
        let nested = with(
            without(complete, &format!("{ID}.examples/ok/one.json")),
            &format!("{ID}.examples/ok/more/one.json"),
            "{}",
        );
        assert_eq!(rules(nested, None), ["no-example"]);
    }

    #[test]
    fn a_closed_list_gains_no_value_inside_a_major_version() {
        let kind = |values: &str| {
            contract(&schema(&format!(
                r#","kind":{{"type":"string","enum":[{values}]}}"#
            )))
        };
        let base = kind(r#""a""#);
        assert!(rules(base.clone(), Some(base.clone())).is_empty());
        // Neither an example of the new value nor its absence changes that.
        let grown = with(
            kind(r#""a","b""#),
            &format!("{ID}.examples/ok/two.json"),
            r#"{"id":"a","kind":"b"}"#,
        );
        assert_eq!(rules(grown.clone(), Some(base)), ["closed-list"]);
        assert!(rules(grown, None).is_empty());
    }

    #[test]
    fn an_open_list_has_an_example_of_an_unknown_value() {
        let open = |rest: &str| {
            contract(&schema(&format!(
                r#","kind":{{"type":"string",{rest}"description":"Open list: `a`; a reader takes any other as \"other\"."}}"#
            )))
        };
        let list = open(r#""pattern":"^[a-z]+$","#);
        let two = format!("{ID}.examples/ok/two.json");
        assert_eq!(rules(list.clone(), None), ["open-list"]);
        let known = with(list.clone(), &two, r#"{"id":"a","kind":"a"}"#);
        assert_eq!(rules(known, None), ["open-list"]);
        let bad = format!("{ID}.examples/bad/two.json");
        let refused = with(list.clone(), &bad, r#"{"id":"a","kind":"b"}"#);
        assert_eq!(rules(refused, None), ["open-list"]);
        let shown = with(list, &two, r#"{"env":{},"body":{"id":"a","kind":"b"}}"#);
        assert!(rules(shown, None).is_empty());
        let closed = with(
            open(r#""enum":["a","b"],"#),
            &two,
            r#"{"id":"a","kind":"b"}"#,
        );
        assert_eq!(rules(closed, None), ["open-list"]);
    }

    #[test]
    fn without_a_base_nothing_is_compared() {
        let report = check(&input(contract(&schema("")), None)).unwrap();
        assert!(report.findings().is_empty());
    }

    #[test]
    fn a_change_that_only_grows_passes() {
        let base = contract(&schema(""));
        let grown = with(
            with(
                base.clone(),
                &format!("{ID}.schema.json"),
                &schema(r#","note":{"type":"string"}"#),
            ),
            &format!("{ID}.examples/ok/two.json"),
            r#"{"id":"a","note":"x"}"#,
        );
        assert!(rules(grown, Some(base.clone())).is_empty());
        assert!(rules(base.clone(), Some(base)).is_empty());
    }

    #[test]
    fn exclusion_branches_of_a_new_one_of_need_no_example() {
        use hgl_ai_kit::testing::schema::Schemas;
        let optional = r#","m":{"type":"string"}"#;
        let base = contract(&schema(optional));
        let head = |example: &str| {
            let mut new: Value =
                serde_json::from_str(&schema(&format!(r#"{optional},"b":{{"type":"string"}}"#)))
                    .unwrap();
            // Each exclusion needs the old optional field too, so that an example
            // without it matches only the unconditional branch.
            new["oneOf"] = json!([
                {},
                // (a) mentions the old optional `n`: b with n >= 10 is refused.
                {"required": ["b", "n"], "properties": {"n": {"minimum": 10}}},
                // (b) forbids the combination of b and m.
                {"required": ["b", "m"], "properties": {"m": {}}},
            ]);
            let mut files = with(base.clone(), &format!("{ID}.schema.json"), &new.to_string());
            files.push((format!("{ID}.examples/ok/two.json"), example.into()));
            (new, files)
        };
        let ok = r#"{"id":"a","b":"y"}"#;
        let (new, files) = head(ok);
        // The example is valid under the kit, and the exclusions do exclude.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("contracts/demo/s.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, new.to_string()).unwrap();
        let mut kit = Schemas::new(&[dir.path().join("contracts")]);
        let valid = |kit: &mut Schemas, text: &str| {
            kit.validate(&file, &serde_json::from_str(text).unwrap())
                .is_empty()
        };
        assert!(valid(&mut kit, ok));
        assert!(!valid(&mut kit, r#"{"id":"a","b":"y","n":10}"#));
        assert!(!valid(&mut kit, r#"{"id":"a","b":"y","m":"z"}"#));
        // Neither exclusion needs an example that carries what it mentions.
        assert!(rules(files, Some(base.clone())).is_empty());
        // Were an exclusion's path required, this valid example would lack it.
        let example: Value = serde_json::from_str(ok).unwrap();
        assert!(!crate::schema::carries_at(
            &example,
            "oneOf[1].properties.n"
        ));
        assert!(!crate::schema::carries_at(
            &example,
            "oneOf[2].properties.m"
        ));
        // The new top-level property still needs an example that carries it.
        assert_eq!(rules(head(r#"{"id":"a"}"#).1, Some(base)), ["no-example"]);
    }

    #[test]
    fn a_referrer_can_already_declare_the_new_field() {
        let old = json!({"type": "object", "properties": {"a": {}}});
        let mut new = old.clone();
        new["properties"]["b"] = json!({"type": "string"});
        new["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
        let target = "../demo/evt.demo.done.v1.schema.json";
        let request = |field: &str| {
            json!({
                "properties": {"request": {"properties": {"env": {"$ref": target}}}},
                "oneOf": [{"properties": {"request": {"properties": {
                    (field): {"properties": {"b": {}}}
                }}}}]
            })
        };
        for (caller, expected) in [
            (json!({"$ref": target}), vec![]),
            (request("body"), vec![]),
            (request("env"), vec!["stricter"]),
            (
                json!({"$ref": target, "properties": {"b": {}}}),
                vec!["stricter"],
            ),
            (json!({"$ref": target, "required": ["b"]}), vec!["stricter"]),
            (
                json!({"properties": {"b": {}}, "oneOf": [{"$ref": target}]}),
                vec!["stricter"],
            ),
            (
                json!({"$ref": "#/properties/alias", "required": ["b"],
                "properties": {"alias": {"$ref": target}}}),
                vec!["stricter"],
            ),
        ] {
            let mut base = contract(&old.to_string());
            base.extend(
                contract(&caller.to_string())
                    .into_iter()
                    .map(|(path, text)| (path.replace(ID, "contracts/other/caller.v1"), text)),
            );
            let mut head = with(base.clone(), &format!("{ID}.schema.json"), &new.to_string());
            // Even if the caller drops its requirement, b was an old field.
            if caller.get("required").is_some() && caller["$ref"] == target {
                head = with(
                    head,
                    "contracts/other/caller.v1.schema.json",
                    &json!({"$ref": target}).to_string(),
                );
            }
            head.push((
                format!("{ID}.examples/ok/two.json"),
                json!({"b":"y"}).to_string(),
            ));
            assert_eq!(rules(head, Some(base)), expected, "{caller}");
        }
    }

    #[test]
    fn a_reference_can_pass_through_a_file_of_any_name() {
        let old = json!({"type": "object", "properties": {"a": {}}});
        let mut new = old.clone();
        new["properties"]["b"] = json!({});
        new["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
        let files = |id: &str, schema: Value, ok: Value| {
            [
                (
                    format!("contracts/demo/{id}.v1.schema.json"),
                    schema.to_string(),
                ),
                (
                    format!("contracts/demo/{id}.v1.examples/ok/one.json"),
                    ok.to_string(),
                ),
                (
                    format!("contracts/demo/{id}.v1.examples/bad/one.json"),
                    "1".into(),
                ),
            ]
        };
        for name in ["alias.json", "alias"] {
            let mut base = Vec::from(files("target", old.clone(), json!({"a": "x"})));
            base.extend(files(
                "caller",
                json!({"$ref": name, "required": ["b"]}),
                json!({"b": "y"}),
            ));
            let alias = format!("contracts/demo/{name}");
            base.push((
                alias.clone(),
                json!({"$ref": "target.v1.schema.json"}).to_string(),
            ));
            let mut head = with(
                base.clone(),
                "contracts/demo/target.v1.schema.json",
                &new.to_string(),
            );
            head.push((
                "contracts/demo/target.v1.examples/ok/two.json".into(),
                r#"{"b":"y"}"#.into(),
            ));
            for tree in [
                head.clone(),
                with(head.clone(), &alias, "{}"),
                without(head.clone(), &alias),
            ] {
                assert_eq!(rules(tree, Some(base.clone())), ["stricter"], "{name}");
            }
            // A readable head cannot fill a gap in the base reference chain.
            for incomplete in [
                without(base.clone(), &alias),
                with(base.clone(), &alias, "target.v1.schema.json"),
            ] {
                assert_eq!(
                    rules(head.clone(), Some(incomplete)),
                    ["stricter"],
                    "{name}"
                );
            }
            // Without a sibling constraint, an alias is just a bare reference.
            let caller = "contracts/demo/caller.v1.schema.json";
            let bare = json!({"$ref": name}).to_string();
            assert!(rules(with(head, caller, &bare), Some(with(base, caller, &bare))).is_empty());
        }
    }

    #[test]
    fn a_changed_alias_can_lead_an_old_caller_to_the_new_one_of() {
        let old = r#"{"type":"object","properties":{"a":{}}}"#;
        let grown = r#"{"type":"object","properties":{"a":{},"b":{}}}"#;
        let exclusion =
            r#"{"type":"object","properties":{"a":{},"b":{}},"oneOf":[{},{"required":["a","b"]}]}"#;
        let redirect = r#"{"$ref":"evt.demo.done.v1.schema.json"}"#;
        let spaced = old.replace(':', ": ");
        let constrained = r#"{"$ref":"../demo/alias","required":["b"]}"#;
        let bare = r#"{"$ref":"../demo/alias"}"#;
        for (caller, was, now, target, expected) in [
            (constrained, old, redirect, exclusion, vec!["stricter"]),
            (constrained, old, redirect, grown, vec![]),
            // The alias itself knew the field.
            (bare, grown, redirect, exclusion, vec!["stricter"]),
            // An alias that says the same leads nowhere else.
            (constrained, old, old, exclusion, vec![]),
            (constrained, old, spaced.as_str(), exclusion, vec![]),
        ] {
            let alias = "contracts/demo/alias";
            let mut base = contract(old);
            base.extend(
                contract(caller)
                    .into_iter()
                    .map(|(path, text)| (path.replace(ID, "contracts/other/caller.v1"), text)),
            );
            base.push((alias.into(), was.into()));
            let head = with(base.clone(), &format!("{ID}.schema.json"), target);
            let head = with(head, alias, now);
            let head = with(head, &format!("{ID}.examples/ok/two.json"), r#"{"b":"y"}"#);
            assert_eq!(rules(head, Some(base)), expected, "{caller} {now} {target}");
        }
    }

    #[test]
    fn an_addition_has_an_example_that_carries_it() {
        let base = contract(&schema(""));
        let bare = with(
            base.clone(),
            &format!("{ID}.schema.json"),
            &schema(r#","note":{"type":"string"}"#),
        );
        assert_eq!(rules(bare.clone(), Some(base.clone())), ["no-example"]);
        // An example that does not carry it is no origin; an old one is no origin either.
        let other = with(
            bare.clone(),
            &format!("{ID}.examples/ok/two.json"),
            r#"{"id":"b"}"#,
        );
        assert_eq!(rules(other, Some(base.clone())), ["no-example"]);
        let old = with(
            bare,
            &format!("{ID}.examples/ok/one.json"),
            r#"{"id":"a","note":"x"}"#,
        );
        let mut with_old = rules(old, Some(base));
        with_old.sort();
        assert_eq!(with_old, ["example-changed", "no-example"]);
    }

    #[test]
    fn a_new_contract_needs_both_kinds_of_example() {
        let base = contract(&schema(""));
        let other = "contracts/demo/evt.demo.other.v1";
        let mut head = base.clone();
        head.push((format!("{other}.schema.json"), schema("")));
        head.push((
            format!("{other}.examples/ok/one.json"),
            r#"{"id":"a"}"#.into(),
        ));
        assert_eq!(
            found(head.clone(), Some(base.clone())),
            [("no-example".into(), format!("{other}.schema.json"))]
        );
        head.push((format!("{other}.examples/bad/one.json"), "{}".into()));
        assert!(rules(head, Some(base)).is_empty());
    }

    #[test]
    fn a_schema_that_loses_or_tightens_something_is_refused() {
        let base = contract(&schema(""));
        let at = |sch: &str| with(base.clone(), &format!("{ID}.schema.json"), sch);
        let tests: [(&str, &str); 4] = [
            (
                r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"}}}"#,
                "field-removed",
            ),
            (
                r#"{"type":"object","required":["id","n"],"properties":{"id":{"type":"string"},"n":{"type":"integer","minimum":0}}}"#,
                "required-added",
            ),
            (
                r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"n":{"type":"integer","minimum":1}}}"#,
                "stricter",
            ),
            (
                r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","pattern":"^a"},"n":{"type":"integer","minimum":0}}}"#,
                "stricter",
            ),
        ];
        for (sch, rule) in tests {
            assert_eq!(
                found(at(sch), Some(base.clone())),
                [(rule.to_owned(), format!("{ID}.schema.json"))],
                "{sch}"
            );
        }
    }

    #[test]
    fn an_example_is_never_changed_or_removed() {
        let base = contract(&schema(""));
        let ok = format!("{ID}.examples/ok/one.json");
        let changed = with(base.clone(), &ok, r#"{"id":"b"}"#);
        assert_eq!(
            found(changed, Some(base.clone())),
            [("example-changed".into(), ok.clone())]
        );
        let removed = without(base.clone(), &ok);
        let mut got = found(removed, Some(base.clone()));
        got.sort();
        // The file checks also see that the contract now has no ok example.
        assert_eq!(
            got,
            [
                ("example-changed".into(), ok),
                ("no-example".into(), format!("{ID}.schema.json")),
            ]
        );
    }

    #[test]
    fn a_major_version_goes_only_when_no_unit_names_it() {
        let unit = |ids: &str| {
            (
                "units/tree/unit.toml".to_owned(),
                format!("name = \"tree\"\njob = \"x\"\nplatforms = []\nconsumes = {ids}\n"),
            )
        };
        let mut base = contract(&schema(""));
        base.push(unit(r#"["evt.demo.done.v1"]"#));
        let mut gone = vec![unit(r#"["evt.demo.done.v1"]"#)];
        assert_eq!(
            found(gone.clone(), Some(base.clone())),
            [("version-in-use".into(), format!("{ID}.schema.json"))]
        );
        gone = vec![unit("[]")];
        assert!(rules(gone, Some(base)).is_empty());
        // A new major version beside the old one is no change to it.
        let v1 = contract(&schema(""));
        let mut both = v1.clone();
        both.extend(
            contract(&schema(""))
                .into_iter()
                .map(|(p, t)| (p.replace(".v1", ".v2"), t)),
        );
        assert!(rules(both, Some(v1)).is_empty());
    }

    #[test]
    fn lost_new_and_kept_count_each_name_as_often_as_it_is_there() {
        let [lost, new, kept] = lost_new_kept(["a", "b", "b"], ["b", "c", "a"]);
        assert_eq!((lost, new, kept), (vec!["b"], vec!["c"], vec!["a", "b"]));
        let [lost, new, kept] = lost_new_kept([], ["a"]);
        assert_eq!((lost.len(), new, kept.len()), (0, vec!["a"], 0));
    }

    #[test]
    fn a_new_entry_has_an_origin_and_a_gone_entry_is_a_removal() {
        // v2's tier3: a new entry needs an origin (here: an example that carries it), and
        // an entry left for a path that this change removed is refused (here: the removed
        // example of a contract that stays).
        let base = contract(&schema(""));
        let added = with(
            with(
                base.clone(),
                &format!("{ID}.schema.json"),
                &schema(r#","note":{"type":"string"}"#),
            ),
            &format!("{ID}.examples/ok/two.json"),
            r#"{"note":"x"}"#,
        );
        assert!(rules(added.clone(), Some(base.clone())).is_empty());
        let gone = without(added, &format!("{ID}.examples/ok/one.json"));
        assert_eq!(rules(gone, Some(base)), ["example-changed"]);
    }
}
