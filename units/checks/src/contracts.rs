//! The `contracts` command (cmd.checks.contracts.v1): against the base, nothing of a
//! contract is removed or made stricter inside a major version, and a closed list of values
//! gains none; an example is never changed; an addition has an example; a major version's
//! files go only when no `unit.toml` names it, and a file that a remaining schema
//! references, also through a link, stays; an existing `Level:` declaration is kept and a
//! new task- or worker-state contract names its level; a new schema, or a new reference in an
//! old one, refers to no other version of its own id. Without a base only the files are
//! judged: every JSON file under
//! `contracts/` parses, each schema has an `ok` and a `bad` example, an open list is written
//! as one with an `ok` example of an unknown value, and any top-level `Level:` declaration
//! is valid.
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
    callers::{Callers, Tree},
    diff::Diff,
    finding::{Finding, Report},
    options::Options,
    schema,
    source::{Input, Source, checkout_path, git_bytes, nul_byte_fields},
    versions::{self, Manifests},
};

const DIR: &str = "contracts/";
const SCHEMA: &str = ".schema.json";
/// The links that one reference can pass, as on Linux; a cycle ends here.
const MAX_LINKS: usize = 40;

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, true)?;
    check(&Input::read(ctx, &options, false)?)?
        .only(&options.rules)
        .finish()
}

/// The contract's id and the kind of file, from a path under `contracts/`:
/// `(<dir>/<id>, "schema" | "ok" | "bad")`.
fn classify(path: &str) -> Option<(String, &'static str)> {
    if let Some(id) = path.strip_suffix(SCHEMA) {
        return Some((id.to_owned(), "schema"));
    }
    classify_example(path.as_bytes()).map(|(id, kind)| (id.to_owned(), kind))
}

/// The example's file name can contain raw Git bytes. Its parent must name a contract.
fn classify_example(path: &[u8]) -> Option<(&str, &'static str)> {
    let slash = path.iter().rposition(|&byte| byte == b'/')?;
    if !path[slash + 1..].ends_with(b".json") {
        return None;
    }
    let (id, kind) = std::str::from_utf8(&path[..slash])
        .ok()?
        .split_once(".examples/")?;
    match kind {
        "ok" => Some((id, "ok")),
        "bad" => Some((id, "bad")),
        _ => None,
    }
}

struct ContractPaths {
    files: Vec<String>,
    directories: BTreeSet<String>,
    non_utf8_json: BTreeSet<Vec<u8>>,
}

fn contract_paths(tree: &dyn Source) -> Result<ContractPaths> {
    let mut files = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut non_utf8_json = BTreeSet::new();
    for path in tree.path_bytes()? {
        if !path.starts_with(DIR.as_bytes()) {
            continue;
        }
        // A directory can have a UTF-8 name even if its children do not.
        for (end, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
            if let Ok(directory) = std::str::from_utf8(&path[..end]) {
                directories.insert(directory.to_owned());
            }
        }
        // Contract paths and link targets are interpreted as UTF-8.
        match String::from_utf8(path) {
            Ok(file) => {
                files.insert(file);
            }
            Err(error) if error.as_bytes().ends_with(b".json") => {
                non_utf8_json.insert(error.into_bytes());
            }
            Err(_) => {}
        }
    }
    Ok(ContractPaths {
        files: files.into_iter().collect(),
        directories,
        non_utf8_json,
    })
}

fn escaped_path(path: &[u8]) -> String {
    path.iter()
        .flat_map(|&byte| std::ascii::escape_default(byte))
        .map(char::from)
        .collect()
}

/// Detect links in each Git snapshot by mode. The checkout can also have links
/// on disk that differ from the index, including in place of directories.
fn link_paths(entries: &[u8]) -> BTreeSet<Vec<u8>> {
    nul_byte_fields(entries)
        .filter(|entry| entry.starts_with(b"120000 "))
        .filter_map(|entry| {
            let tab = entry.iter().position(|&byte| byte == b'\t')?;
            Some(entry[tab + 1..].to_vec())
        })
        .collect()
}

struct ReferencePaths<'a> {
    windows: bool,
    files: &'a BTreeSet<&'a str>,
    links: BTreeSet<Vec<u8>>,
    directories: BTreeSet<String>,
    checkout: Option<&'a Path>,
}

struct ReferenceTarget {
    path: String,
    traversable: bool,
}

impl ReferencePaths<'_> {
    fn reachable(&self, target: &ReferenceTarget) -> bool {
        // A missing file behind an absent component still needs base evidence.
        target.traversable || (self.windows && self.files.contains(target.path.as_str()))
    }

    fn is_link(&self, path: &str) -> bool {
        self.links.contains(path.as_bytes())
            || self.checkout.is_some_and(|root| {
                !checkout_path(path)
                    || std::fs::symlink_metadata(root.join(path))
                        .is_ok_and(|meta| crate::link::is_link(&meta))
            })
    }

    fn contains_link(&self, path: &str) -> bool {
        let ancestors: Vec<_> = Path::new(path)
            .ancestors()
            .filter_map(Path::to_str)
            .filter(|path| !path.is_empty())
            .collect();
        ancestors.into_iter().rev().any(|path| self.is_link(path))
    }

    // For a canceled Windows component only the snapshot matters. Never
    // probe an untracked junction or anything underneath it.
    fn is_directory(&self, path: &str) -> bool {
        match self.checkout {
            Some(root) if !self.windows => checkout_path(path) && root.join(path).is_dir(),
            _ => self.directories.contains(path),
        }
    }

    /// The kit joins a reference to a canonical parent. Windows folds away
    /// canceled components before any lookup. Unix traverses them in order.
    fn resolve(&self, caller: &str, file: &str) -> Option<ReferenceTarget> {
        if file.is_empty() {
            return Some(ReferenceTarget {
                path: caller.to_owned(),
                traversable: true,
            });
        }
        if file.starts_with('/')
            || matches!(file.rsplit('/').next()?, "" | "." | "..")
            || (self.windows && (file.contains('\\') || file.contains(':')))
        {
            return None;
        }
        let (parent, _) = caller.rsplit_once('/')?;
        let mut parts: Vec<_> = parent.split('/').collect();
        let mut traversable = true;
        for part in file.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    traversable &= self.is_directory(&parts.join("/"));
                    parts.pop()?;
                }
                _ => {
                    parts.push(part);
                    if parts[0] != "contracts" || (!self.windows && self.is_link(&parts.join("/")))
                    {
                        return None;
                    }
                }
            }
        }
        let path = parts.join("/");
        path.starts_with(DIR)
            .then_some(ReferenceTarget { path, traversable })
    }

    fn target(&self, caller: &str, file: &str) -> Option<ReferenceTarget> {
        let target = self.resolve(caller, file)?;
        (!self.windows || !self.contains_link(&target.path)).then_some(target)
    }

    /// Where a reference leads through links, component by component as the file system
    /// goes, by the links and directories of this tree alone: a link that is only on the
    /// disk hides no removed file. `None` where it leaves the contracts.
    fn follow(
        &self,
        tree: &dyn Source,
        caller: &str,
        file: &str,
    ) -> Result<Option<ReferenceTarget>> {
        let Some((parent, _)) = caller.rsplit_once('/') else {
            return Ok(None);
        };
        // Expand tracked links only along the path Windows would actually open.
        let (mut parts, mut next, mut traversable) = if self.windows {
            let Some(target) = self.resolve(caller, file) else {
                return Ok(None);
            };
            (Vec::new(), Some(target.path), target.traversable)
        } else {
            (
                parent.split('/').map(str::to_owned).collect(),
                Some(file.to_owned()),
                true,
            )
        };
        let mut pending: Vec<String> = Vec::new();
        let mut links = 0;
        loop {
            if let Some(text) = next.take() {
                if text.starts_with('/')
                    || (self.windows && (text.contains('\\') || text.contains(':')))
                {
                    return Ok(None);
                }
                pending.extend(text.split('/').rev().map(str::to_owned));
            }
            let Some(part) = pending.pop() else {
                break;
            };
            if matches!(part.as_str(), "" | "." | "..") {
                traversable &=
                    parts.is_empty() || self.directories.contains(parts.join("/").as_str());
                if part == ".." && parts.pop().is_none() {
                    return Ok(None);
                }
                continue;
            }
            parts.push(part);
            if parts[0] != "contracts" {
                return Ok(None);
            }
            let path = parts.join("/");
            if self.links.contains(path.as_bytes()) {
                links += 1;
                if links > MAX_LINKS {
                    return Ok(None);
                }
                next = self.link_text(tree, &path)?;
                if next.is_none() {
                    return Ok(None);
                }
                parts.pop();
            }
        }
        let path = parts.join("/");
        Ok(path
            .starts_with(DIR)
            .then_some(ReferenceTarget { path, traversable }))
    }

    /// `None` where the index has a link and the disk has something else, whose text is no
    /// path, and where the text is not UTF-8: read lossily, it could name another file.
    fn link_text(&self, tree: &dyn Source, path: &str) -> Result<Option<String>> {
        if self
            .checkout
            .is_some_and(|root| !checkout_path(path) || !root.join(path).is_symlink())
        {
            return Ok(None);
        }
        Ok(tree
            .read_bytes(path)?
            .and_then(|text| String::from_utf8(text).ok()))
    }
}

#[derive(Default)]
struct Aliases {
    files: Vec<(String, Value)>,
    missing: BTreeSet<(String, String)>,
    targets: BTreeMap<(String, String), String>,
    blocked: BTreeSet<(String, String)>,
    incomplete: bool,
}

/// Follow references through files of any suffix, retaining resolved files even
/// when some edges cannot be followed. A link is followed to find a removed file; the
/// walk still counts as incomplete.
fn aliases(
    tree: &dyn Source,
    schemas: &BTreeMap<&str, &Value>,
    references: &ReferencePaths<'_>,
) -> Result<Aliases> {
    let mut result = Aliases {
        incomplete: !references.links.is_empty(),
        ..Aliases::default()
    };
    let mut pending = Vec::new();
    let mut enqueue = |caller: &str, file: &str| {
        pending.push((caller.to_owned(), file.to_owned()));
    };
    for (path, schema) in schemas {
        if references.contains_link(path) {
            result.incomplete = true;
            continue;
        }
        schema::referenced_files(path, schema, &mut enqueue);
    }
    let mut seen = BTreeSet::new();
    while let Some((caller, file)) = pending.pop() {
        let target = match references.target(&caller, &file) {
            Some(target) => Some(target),
            None => {
                result.incomplete = true;
                references.follow(tree, &caller, &file)?
            }
        };
        let Some(target) = target else {
            continue;
        };
        // On Windows the same caller can spell one target as both "payload"
        // and "sub/../payload". Unix needs the original traversal as evidence.
        let key = if references.windows {
            target.path.clone()
        } else {
            file
        };
        if !references.reachable(&target) {
            result.incomplete = true;
            result.blocked.insert((caller, key));
            continue;
        }
        let path = target.path;
        if !references.files.contains(path.as_str()) {
            result.incomplete = true;
            result.missing.insert((caller, path));
            continue;
        }
        // The disk has a link where the tree has a file: its text is no schema.
        if references.contains_link(&path) {
            result.incomplete = true;
            continue;
        }
        result.targets.insert((caller, key), path.clone());
        if schemas.contains_key(path.as_str()) || !seen.insert(path.clone()) {
            continue;
        }
        let Some(value) = tree
            .read(&path)?
            .and_then(|text| serde_json::from_str(&text).ok())
        else {
            result.incomplete = true;
            continue;
        };
        schema::referenced_files(&path, &value, &mut |caller, file| {
            pending.push((caller.to_owned(), file.to_owned()));
        });
        result.files.push((path, value));
    }
    Ok(result)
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

/// The file checks of `ci v3-contracts`, and with a base the comparison.
pub fn check(input: &Input) -> Result<Report> {
    let diff = if input.base.is_some() {
        input.diff()?
    } else {
        Diff::default()
    };
    check_with(input, &diff, cfg!(windows))
}

/// `check`, against the change `diff` that the base and the head make.
fn check_with(input: &Input, diff: &Diff, windows: bool) -> Result<Report> {
    let mut report = Report::new("contracts");
    let head = input.head.as_ref();
    let ContractPaths {
        files: head_paths,
        directories: head_directories,
        non_utf8_json: head_non_utf8_json,
    } = contract_paths(head)?;
    let present: BTreeSet<&str> = head_paths.iter().map(String::as_str).collect();
    for path in &head_non_utf8_json {
        report.push(Finding::new(
            "not-json",
            escaped_path(path),
            "cannot check contract JSON at a path that is not UTF-8",
        ));
    }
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
    version_inventory(&ids, &head_schemas, &mut report);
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
        if let schema::StateLevel::Invalid(reason) = schema::state_level(schema) {
            report.push(Finding::new("level", *path, reason));
        }
    }
    let Some(base) = &input.base else {
        report.set("compared", json!(false));
        return Ok(report);
    };
    report.set("compared", json!(true));
    let ContractPaths {
        files: base_paths,
        directories: base_directories,
        non_utf8_json: base_non_utf8_json,
    } = contract_paths(base.as_ref())?;
    for path in base_non_utf8_json.difference(&head_non_utf8_json) {
        if let Some((id, _)) = classify_example(path)
            && present.contains(format!("{id}{SCHEMA}").as_str())
        {
            report.push(Finding::new(
                "example-changed",
                escaped_path(path),
                "an example is never removed inside a major version",
            ));
        }
    }
    let [lost, added, _kept] = lost_new_kept(
        base_paths.iter().map(String::as_str),
        head_paths.iter().map(String::as_str),
    );
    let manifests = Manifests::read(head)?;
    let named = manifests.ids();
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
    // Follow references through files of any suffix, in each tree by its own paths.
    let (base_links, head_links, checkout) = if let Some((root, commit)) = &input.git {
        let base_entries = git_bytes(root, &["ls-tree", "-r", "-z", commit, "--", DIR])?;
        let head_entries = git_bytes(root, &["ls-files", "-s", "-z", "--", DIR])?;
        (
            link_paths(&base_entries),
            link_paths(&head_entries),
            Some(root.as_path()),
        )
    } else {
        (BTreeSet::new(), BTreeSet::new(), None)
    };
    let base_refs = ReferencePaths {
        windows,
        files: &was,
        links: base_links,
        directories: base_directories,
        checkout: None,
    };
    let head_refs = ReferencePaths {
        windows,
        files: &present,
        links: head_links,
        directories: head_directories,
        checkout,
    };
    let base_aliases = aliases(base.as_ref(), &old_schemas, &base_refs)?;
    let mut new_schemas: BTreeMap<&str, &Value> = head_schemas
        .iter()
        .map(|(&path, schema)| (path, schema))
        .collect();
    let head_aliases = aliases(head, &new_schemas, &head_refs)?;
    let unresolved = base_aliases.incomplete
        || head_aliases.incomplete
        || head_paths.iter().any(|path| head_refs.contains_link(path));
    for (path, value) in &base_aliases.files {
        old_schemas.insert(path, value);
    }
    for (path, value) in &head_aliases.files {
        new_schemas.insert(path, value);
    }
    // A removed schema can break a caller whose file did not change. When a
    // canceled directory is also gone, require a loaded base target for that reference.
    let mut missing: BTreeSet<_> = head_aliases
        .missing
        .iter()
        .filter(|(_, target)| was.contains(target.as_str()))
        .map(|(caller, target)| (caller, target))
        .collect();
    for reference in &head_aliases.blocked {
        if let Some(target) = base_aliases.targets.get(reference)
            && old_schemas.contains_key(target.as_str())
            && !present.contains(target.as_str())
        {
            missing.insert((&reference.0, target));
        }
    }
    for (caller, target) in missing {
        report.push(Finding::new(
            "version-in-use",
            caller,
            format!("references removed file {target}"),
        ));
    }
    // A reference to another version of the schema's own id, unless the base has it.
    for (&path, schema) in &head_schemas {
        let old = before.get(path);
        if was.contains(path) && (!touched.contains(path) || old == Some(schema)) {
            continue;
        }
        let kept = old.map(|old| own_versions(path, old)).unwrap_or_default();
        for reference in own_versions(path, schema).difference(&kept) {
            report.push(Finding::new("own-version", path, reference.message()));
        }
    }
    for path in &added {
        if !classify(path).is_some_and(|(_, kind)| kind == "schema") {
            continue;
        }
        let Some(schema) = head_schemas.get(*path) else {
            continue;
        };
        if schema::state_level(schema) != schema::StateLevel::Absent {
            continue;
        }
        let carries_state = !head_refs.contains_link(path)
            && schema::requires_level_with(path, schema, &new_schemas, &|caller, file| {
                head_refs
                    .target(caller, file)
                    .filter(|target| head_refs.reachable(target))
                    .map(|target| target.path)
            });
        if carries_state || prior_major_has_level(base.as_ref(), &base_paths, path)? {
            report.push(Finding::new(
                "level",
                *path,
                "state contract must declare `Level: the task's.` or `Level: the model's.` in top description",
            ));
        }
    }
    // A caller can start to constrain its target in this change.
    let mut shared = schema::shared_targets(&old_schemas);
    shared.extend(schema::shared_targets(&new_schemas));
    let callers = (!unresolved).then(|| {
        let old = Tree::new(&old_schemas);
        let mut new = Tree::new(&new_schemas);
        // No comparison reads an alias, so one can lead its callers elsewhere.
        for (path, was) in &base_aliases.files {
            if let Some(now) = new_schemas.get(path.as_str()) {
                shared.extend(new.redirect(was, now));
            }
        }
        Callers { old, new }
    });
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
                if schema::state_level(old) != schema::StateLevel::Absent
                    && schema::state_level(new) == schema::StateLevel::Absent
                {
                    report.push(Finding::new(
                        "level",
                        path,
                        "Level: declaration was removed; a contract of state keeps its level",
                    ));
                }
                // An unresolved edge could lead to any target in its tree.
                let shared = unresolved || shared.contains(path);
                let found = schema::compare_in_context(old, new, shared, callers.as_ref());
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

/// The version debt that the change rules leave in place: every published family with more
/// than one version, and every reference between versions of one id.
fn version_inventory(ids: &[&str], schemas: &BTreeMap<&str, Value>, report: &mut Report) {
    let mut published: BTreeMap<&str, BTreeMap<u32, &str>> = BTreeMap::new();
    for id in ids {
        let bare = id.rsplit('/').next().unwrap_or(id);
        let Some((family, version)) = versions::split(bare) else {
            continue;
        };
        published.entry(family).or_default().insert(version, id);
    }
    for (family, versions) in published {
        if versions.len() < 2 {
            continue;
        }
        let list = versions
            .keys()
            .map(|version| format!("v{version}"))
            .collect::<Vec<_>>()
            .join(", ");
        let newest = versions.last_key_value().expect("two or more versions").1;
        report.push(
            Finding::new(
                "version-count",
                format!("{newest}{SCHEMA}"),
                format!("{family} has {} published versions: {list}", versions.len()),
            )
            .advisory(),
        );
    }
    for (&path, schema) in schemas {
        let others: BTreeSet<String> = own_versions(path, schema)
            .into_iter()
            .map(|reference| reference.other)
            .collect();
        if others.is_empty() {
            continue;
        }
        report.push(
            Finding::new(
                "version-ref",
                path,
                format!(
                    "refers to other version(s) of its own id: {}",
                    others.into_iter().collect::<Vec<_>>().join(", ")
                ),
            )
            .advisory(),
        );
    }
}

/// One `$ref` in a schema to another version of its own id, keyed by its place in the
/// schema, resolved target path and JSON Pointer fragment so a second reference to the
/// same version (or a changed fragment) is never masked by an existing one.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct OwnVersionRef {
    at: Vec<schema::RefStep>,
    target: String,
    other: String,
    fragment: String,
}

impl OwnVersionRef {
    fn message(&self) -> String {
        let mut at = String::new();
        for step in &self.at {
            if !at.is_empty() {
                at.push('.');
            }
            match step {
                schema::RefStep::Property(name) => {
                    at.push_str("properties.");
                    at.push_str(name);
                }
                schema::RefStep::Items => at.push_str("items"),
                schema::RefStep::AdditionalProperties => at.push_str("additionalProperties"),
                schema::RefStep::OneOf(i) => at.push_str(&format!("oneOf[{i}]")),
            }
        }
        let target = if self.fragment.is_empty() {
            self.other.clone()
        } else {
            format!("{}#{}", self.other, self.fragment)
        };
        if at.is_empty() {
            format!("refers to {target}, another version of its own id: a version stands alone")
        } else {
            format!(
                "{at}: refers to {target}, another version of its own id: a version stands alone"
            )
        }
    }
}

/// The `$ref`s in the schema at `path` to other versions of its own id.
fn own_versions(path: &str, schema: &Value) -> BTreeSet<OwnVersionRef> {
    let id = |path: &str| -> Option<String> {
        let file = path.rsplit('/').next()?;
        Some(file.strip_suffix(SCHEMA)?.to_owned())
    };
    let mut found = BTreeSet::new();
    let Some(own) = id(path) else {
        return found;
    };
    let Some((family, version)) = versions::split(&own) else {
        return found;
    };
    schema::schema_refs(schema, &mut |at, file, fragment| {
        if let Some(other) = id(file)
            && versions::split(&other).is_some_and(|(f, v)| f == family && v != version)
        {
            found.insert(OwnVersionRef {
                at: at.to_vec(),
                target: schema::target_path(path, file),
                other,
                fragment: fragment.to_owned(),
            });
        }
    });
    found
}

/// The contract family prefix before `.v<digits>.schema.json`, e.g.
/// `contracts/usage/evt.usage.cost.v2.schema.json` -> `contracts/usage/evt.usage.cost`.
fn version_family(path: &str) -> Option<&str> {
    let id = path.strip_suffix(SCHEMA)?;
    let (prefix, version) = id.rsplit_once(".v")?;
    if version.is_empty() || !version.as_bytes().iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(prefix)
}

/// Whether `base` holds another major version of the same contract that declared `Level:`.
fn prior_major_has_level(base: &dyn Source, base_paths: &[String], path: &str) -> Result<bool> {
    let Some(family) = version_family(path) else {
        return Ok(false);
    };
    for other in base_paths {
        if version_family(other) != Some(family) {
            continue;
        }
        if let Some(text) = base.read(other)?
            && let Ok(old) = serde_json::from_str::<Value>(&text)
            && schema::state_level(&old) != schema::StateLevel::Absent
        {
            return Ok(true);
        }
    }
    Ok(false)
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

    /// hgl-ai#8619: a new version stands alone, and the references of the base stay.
    #[test]
    fn a_schema_gains_no_reference_to_another_version_of_its_own_id() {
        let version = |v: u32, target: &str| {
            let extra = match target {
                "" => String::new(),
                target => format!(r#","old":{{"$ref":"{target}"}}"#),
            };
            let id = ID.replace(".v1", &format!(".v{v}"));
            let mut files = contract(&schema(&extra));
            for (path, text) in &mut files {
                *path = path.replace(ID, &id);
                // The example carries the field, which `no-example` asks of an addition.
                if path.contains("/ok/") && !target.is_empty() {
                    *text = r#"{"id":"a","old":{"id":"b"}}"#.into();
                }
            }
            files
        };
        let found = |base: &[Vec<(String, String)>], head: &[Vec<(String, String)>]| {
            let found = found(head.concat(), Some(base.concat()));
            let own = found.into_iter().filter(|(rule, _)| rule == "own-version");
            own.map(|(_, file)| file).collect::<Vec<_>>()
        };
        let (v1, v2) = (version(1, ""), version(2, ""));
        let old = "evt.demo.done.v2.schema.json";
        let third = ID.replace(".v1", ".v3") + SCHEMA;
        let both = [v1.clone(), v2.clone()];
        for target in [old, "./evt.demo.done.v2.schema.json#/properties/id"] {
            let v3 = version(3, target);
            let head = [v1.clone(), v2.clone(), v3.clone()];
            assert_eq!(found(&both, &head), [third.as_str()], "{target}");
            // What the base has stays, also where the schema changes beside it.
            assert_eq!(found(&head, &head), [""; 0], "{target}");
            let mut more = head.clone();
            more[2][0].1 = more[2][0].1.replace(r#""minimum":0"#, r#""minimum":-1"#);
            assert_ne!(more, head);
            assert_eq!(found(&head, &more), [""; 0], "{target}");
            // A schema of the base gains none.
            let plain = [v1.clone(), v2.clone(), version(3, "")];
            assert_eq!(found(&plain, &head), [third.as_str()], "{target}");
            // Replacing non-JSON text (malformed JSON or a non-JSON link target) at base
            // with a schema that refers to another version of its own id is also refused.
            let mut malformed = plain;
            malformed[2][0].1 = "{".into();
            assert_eq!(found(&malformed, &head), [third.as_str()], "{target}");
        }
        // Itself, and another id that only starts alike.
        for target in ["#/properties/id", "evt.demo.done-late.v2.schema.json"] {
            let head = [v1.clone(), v2.clone(), version(3, target)];
            assert_eq!(found(&both, &head), [""; 0], "{target}");
        }
    }

    #[test]

    fn published_version_debt_is_advisory_even_without_a_base() {
        let v1 = format!("{ID}.schema.json");
        let v2 = ID.replace(".v1", ".v2") + SCHEMA;
        let files = vec![
            (
                v1.clone(),
                json!({"properties": {"old": {"$ref": "evt.demo.done.v2.schema.json"}}})
                    .to_string(),
            ),
            (v2.clone(), schema("")),
            (
                "contracts/demo/evt.demo.other.v1.schema.json".into(),
                schema(""),
            ),
        ];
        let report = check(&input(files, None)).unwrap();
        let found: Vec<_> = report
            .findings()
            .iter()
            .filter(|finding| matches!(finding.rule, "version-count" | "version-ref"))
            .collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|finding| finding.advisory));
        let count = found
            .iter()
            .find(|finding| finding.rule == "version-count")
            .unwrap();
        assert_eq!(count.file, v2);
        assert!(count.message.contains("2 published versions: v1, v2"));
        let reference = found
            .iter()
            .find(|finding| finding.rule == "version-ref")
            .unwrap();
        assert_eq!(reference.file, v1);
        assert!(reference.message.contains("evt.demo.done.v2"));
    }

    #[test]

    fn a_schema_with_an_own_version_ref_gains_no_second_one_or_new_fragment() {
        let third = ID.replace(".v1", ".v3");
        let third_schema = format!("{third}{SCHEMA}");
        let make = |v: u32, extra: &str, ok: &str| {
            let id = ID.replace(".v1", &format!(".v{v}"));
            let mut files = contract(&schema(extra));
            for (path, text) in &mut files {
                *path = path.replace(ID, &id);
                if path.contains("/ok/") {
                    *text = ok.to_owned();
                }
            }
            files
        };
        let own_findings = |base: &[Vec<(String, String)>], head: &[Vec<(String, String)>]| {
            found(head.concat(), Some(base.concat()))
                .into_iter()
                .filter(|(rule, _)| rule == "own-version")
                .map(|(_, file)| file)
                .collect::<Vec<_>>()
        };
        let v2 = make(2, "", r#"{"id":"a"}"#);
        let first = r#","old":{"$ref":"evt.demo.done.v2.schema.json#/properties/id"}"#;
        let base = [v2.clone(), make(3, first, r#"{"id":"a","old":"b"}"#)];

        // Adding a second property referring to another fragment of the same version is refused.
        let second_fragment = format!(
            r#"{first},"status":{{"$ref":"evt.demo.done.v2.schema.json#/properties/status"}}"#
        );
        let head_second_fragment = [
            v2.clone(),
            make(3, &second_fragment, r#"{"id":"a","old":"b","status":"ok"}"#),
        ];
        assert_eq!(
            own_findings(&base, &head_second_fragment),
            [third_schema.as_str()]
        );

        // Adding a second property referring to the exact same fragment is also refused.
        let same_fragment = format!(
            r#"{first},"other_id":{{"$ref":"evt.demo.done.v2.schema.json#/properties/id"}}"#
        );
        let head_same_fragment = [
            v2.clone(),
            make(3, &same_fragment, r#"{"id":"a","old":"b","other_id":"c"}"#),
        ];
        assert_eq!(
            own_findings(&base, &head_same_fragment),
            [third_schema.as_str()]
        );

        // Changing the existing reference's fragment is also refused.
        let changed_fragment =
            r#","old":{"$ref":"evt.demo.done.v2.schema.json#/properties/status"}"#;
        let head_changed_fragment = [
            v2.clone(),
            make(3, changed_fragment, r#"{"id":"a","old":"b"}"#),
        ];
        assert_eq!(
            own_findings(&base, &head_changed_fragment),
            [third_schema.as_str()]
        );

        // Keeping the existing reference and adding an ordinary property (or a literal
        // inside `default`) passes `own-version`.
        let plain_addition = format!(
            r#"{first},"note":{{"type":"string","default":{{"$ref":"evt.demo.done.v2.schema.json"}}}}"#
        );
        let head_plain = [
            v2.clone(),
            make(3, &plain_addition, r#"{"id":"a","old":"b","note":"x"}"#),
        ];
        assert_eq!(own_findings(&base, &head_plain), [""; 0]);

        // Equivalent spelling (`./`) of the same reference at the same location is not a new ref.
        let dot_slash = r#","old":{"$ref":"./evt.demo.done.v2.schema.json#/properties/id"}"#;
        let head_dot_slash = [v2.clone(), make(3, dot_slash, r#"{"id":"a","old":"b"}"#)];
        assert_eq!(own_findings(&base, &head_dot_slash), [""; 0]);

        // A second reference added inside `oneOf` or `items` is also caught.
        let one_of_base_schema =
            r#"{"type":"object","oneOf":[{"$ref":"evt.demo.done.v2.schema.json#/properties/id"}]}"#;
        let one_of_head_schema = r#"{"type":"object","oneOf":[{"$ref":"evt.demo.done.v2.schema.json#/properties/id"},{"$ref":"evt.demo.done.v2.schema.json#/properties/id"}]}"#;
        let raw_v3 = |sch: &str| {
            contract(sch)
                .into_iter()
                .map(|(p, t)| (p.replace(ID, &third), t))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            own_findings(
                &[v2.clone(), raw_v3(one_of_base_schema)],
                &[v2, raw_v3(one_of_head_schema)],
            ),
            [third_schema.as_str()]
        );
    }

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
        let report = check_with(&input(head, Some(base)), &both, cfg!(windows)).unwrap();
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
            .filter(|f| !f.advisory)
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
            (json!({"$ref": target, "default": {"b": "y"}}), vec![]),
            (
                json!({"$ref": target, "properties": {"a": {}}, "default": {"b": "y"}}),
                vec![],
            ),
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

    /// The target is shared only once the change makes a caller say more, or leaves one
    /// whose reference cannot be followed.
    #[test]
    fn a_caller_that_starts_to_name_the_new_field_makes_it_known() {
        let path = "contracts/other/caller.v1";
        let target = "../demo/evt.demo.done.v1.schema.json";
        let tree = |schema: &Value, caller: &Value| {
            let mut files = contract(&schema.to_string());
            let other = contract(&caller.to_string()).into_iter();
            files.extend(other.map(|(p, text)| (p.replace(ID, path), text)));
            files
        };
        let plain = json!({"type": "object", "properties": {"a": {}}});
        let mut choice = plain.clone();
        choice["oneOf"] = json!([{}]);
        for old in [plain, choice] {
            let mut new = old.clone();
            new["properties"]["b"] = json!({});
            new["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
            for (caller, refused) in [
                (json!({"$ref": target}), false),
                (json!({"$ref": target, "properties": {"a": {}}}), false),
                (json!({"$ref": target, "properties": {"b": {}}}), true),
                (json!({"$ref": "gone.json"}), true),
            ] {
                let base = tree(&old, &json!({"$ref": target}));
                let two = format!("{ID}.examples/ok/two.json");
                let head = with(tree(&new, &caller), &two, r#"{"b":"y"}"#);
                let rules: Vec<String> = found(head, Some(base))
                    .into_iter()
                    .filter(|(_, file)| file.starts_with(ID))
                    .map(|(rule, _)| rule)
                    .collect();
                let expected: &[&str] = if refused { &["stricter"] } else { &[] };
                assert_eq!(rules, expected, "{old} {caller}");
            }
        }
    }

    /// What a caller says of a part counts for the schema that the part goes through.
    #[test]
    fn a_map_and_a_list_are_judged_by_their_own_parts() {
        let old = json!({"type": "object", "properties": {"a": {}}});
        let mut new = old.clone();
        new["properties"]["b"] = json!({});
        new["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
        let value = json!({"$ref": "../demo/evt.demo.done.v1.schema.json", "type": "object"});
        let names = json!({"required": ["b"]});
        for (caller, refused) in [
            // The map declares `fixed`, which so never goes through the target.
            (
                json!({"properties": {"fixed": names}, "additionalProperties": value}),
                false,
            ),
            (
                json!({"additionalProperties": value,
                    "enum": [{"k": {"a": "x"}}, {"fixed": {"b": "y"}}],
                    "properties": {"fixed": {}}}),
                false,
            ),
            // A branch beside the map speaks of a name that the map does not declare.
            (
                json!({"additionalProperties": value,
                    "oneOf": [{"properties": {"k": names}}]}),
                true,
            ),
            (
                json!({"additionalProperties": value, "const": {"k": {"b": "y"}}}),
                true,
            ),
            (
                json!({"items": value, "enum": [[{"a": "x"}], ["b"]]}),
                false,
            ),
            (json!({"items": value, "enum": [[{"b": "y"}]]}), true),
        ] {
            let tree = |schema: &Value| {
                let mut files = contract(&schema.to_string());
                let other = contract(&caller.to_string()).into_iter();
                files.extend(other.map(|(p, text)| (p.replace(ID, "contracts/other/c.v1"), text)));
                files
            };
            let two = format!("{ID}.examples/ok/two.json");
            let head = with(tree(&new), &two, r#"{"b":"y"}"#);
            let expected: &[&str] = if refused { &["stricter"] } else { &[] };
            assert_eq!(rules(head, Some(tree(&old))), expected, "{caller}");
        }
    }

    const ENVELOPE: &str = "contracts/common/envelope.v1";

    fn envelope() -> Value {
        serde_json::from_str(include_str!(
            "../../../contracts/common/envelope.v1.schema.json"
        ))
        .unwrap()
    }

    /// `envelope.v1` with what refers to it: `aside.v1` as it is, and a record that holds
    /// `env` as `doc.builder.build.v2` does, under a choice in a file with a reference.
    fn callers(envelope: &Value, env: &Value, request: &Value) -> Vec<(String, String)> {
        let mut holds = json!({"type": "object", "properties": {"env": env}});
        let words = request.as_object().unwrap().clone();
        holds.as_object_mut().unwrap().extend(words);
        let record = json!({
            "$ref": "summary.v1.schema.json",
            "type": "object",
            "properties": {"asked": {
                "type": "object",
                "properties": {"request": holds, "event": {}},
                "oneOf": [{"required": ["request"]}, {"required": ["event"]}]
            }}
        });
        let aside = include_str!("../../../contracts/common/aside.v1.schema.json");
        [
            (ENVELOPE, envelope.to_string()),
            ("contracts/common/aside.v1", aside.to_owned()),
            ("contracts/demo/record.v1", record.to_string()),
            ("contracts/demo/summary.v1", schema("")),
        ]
        .into_iter()
        .flat_map(|(id, text)| {
            [
                (format!("{id}.schema.json"), text),
                (format!("{id}.examples/ok/one.json"), "{}".to_owned()),
                (format!("{id}.examples/bad/one.json"), "1".to_owned()),
            ]
        })
        .collect()
    }

    /// The rules that refuse the envelope's change, with an example that carries it.
    fn refused(
        base: Vec<(String, String)>,
        head: Vec<(String, String)>,
        example: &str,
    ) -> Vec<String> {
        let head = with(head, &format!("{ENVELOPE}.examples/ok/new.json"), example);
        let mut rules: Vec<String> = found(head, Some(base))
            .into_iter()
            .filter(|(_, file)| file.starts_with(ENVELOPE))
            .map(|(rule, _)| rule)
            .collect();
        rules.sort();
        rules
    }

    /// The change of hgl-ai#2768: `host`, and the branch that allows it on a request only.
    #[test]
    fn the_envelope_gains_an_exclusion_for_a_property_that_no_caller_names() {
        let mut new = envelope();
        let branches = new["oneOf"].as_array_mut().unwrap();
        let host = branches
            .iter()
            .position(|b| b["required"] == json!(["host"]))
            .unwrap();
        branches.truncate(host + 1);
        let mut old = new.clone();
        old["oneOf"].as_array_mut().unwrap().truncate(host);
        old["properties"].as_object_mut().unwrap().remove("host");
        let example = include_str!(
            "../../../contracts/common/envelope.v1.examples/ok/request-with-host.json"
        );
        let target = json!({"$ref": "../common/envelope.v1.schema.json"});
        let beside = |words: Value| {
            let mut env = target.clone();
            let words = words.as_object().unwrap().clone();
            env.as_object_mut().unwrap().extend(words);
            env
        };
        let none = json!({});
        let bare = |schema: &Value| callers(schema, &target, &none);
        assert!(refused(bare(&old), bare(&new), example).is_empty());
        // Words that do not name it.
        for words in [
            json!({"properties": {"kind": {}}, "required": ["about"]}),
            json!({"oneOf": [{"required": ["seat"]}, {"required": ["to"]}]}),
            json!({"enum": [{"kind": "req.demo.run"}]}),
            json!({"default": {"host": "a"}}),
            json!({"required": ["about"], "default": {"host": "a"}}),
            json!({"default": {"$ref": "../common/envelope.v1.schema.json"}}),
        ] {
            let env = beside(words);
            let [old, new] = [&old, &new].map(|schema| callers(schema, &env, &none));
            assert!(refused(old, new, example).is_empty(), "{env}");
        }
        for request in [
            json!({"enum": [{"env": {"kind": "req.demo.run"}}, {"host": "a"}, 1]}),
            json!({"const": {"env": {"about": {"host": "a"}}}}),
        ] {
            let [old, new] = [&old, &new].map(|schema| callers(schema, &target, &request));
            assert!(refused(old, new, example).is_empty(), "{request}");
        }
        let mut naming = vec![];
        for words in [
            json!({"properties": {"host": {"type": "string"}}}),
            json!({"required": ["host"]}),
            json!({"additionalProperties": {"type": "string"}}),
            json!({"const": {"host": "a"}}),
            json!({"enum": [{"kind": "a"}, {"host": "a"}]}),
            json!({"oneOf": [{}, {"required": ["host"]}]}),
            // No word of a contract.
            json!({"dependentRequired": {"about": ["host"]}}),
        ] {
            naming.push((beside(words), none.clone()));
        }
        // What encloses the reference says it.
        for words in [
            json!({"oneOf": [{"properties": {"env": {"required": ["host"]}}}]}),
            json!({"enum": [{"env": {"host": "a"}}]}),
            json!({"allOf": [{"properties": {"env": target}}]}),
        ] {
            naming.push((target.clone(), words));
        }
        for (env, request) in naming {
            let named = |schema: &Value| callers(schema, &env, &request);
            // In both trees, in the old one, and first in this change.
            for (old, new) in [
                (named(&old), named(&new)),
                (named(&old), bare(&new)),
                (bare(&old), named(&new)),
            ] {
                assert_eq!(refused(old, new, example), ["stricter"], "{env} {request}");
            }
        }
        // A caller whose reference cannot be followed.
        let lost = callers(&old, &json!({"$ref": "gone.json"}), &none);
        assert_eq!(refused(lost, bare(&new), example), ["stricter"]);
    }

    /// `seat_parts` refers to `to_parts`, and a branch of the envelope constrains it.
    #[test]
    fn a_pointer_target_is_judged_with_what_its_callers_say() {
        let target = json!({"$ref": "../common/envelope.v1.schema.json"});
        let tree = |schema: &Value| callers(schema, &target, &json!({}));
        let grow = |old: &Value| {
            let mut new = old.clone();
            let parts = &mut new["properties"]["to_parts"];
            parts["properties"]["pool"] = json!({"type": "string"});
            let branches = parts["oneOf"].as_array_mut().unwrap();
            branches.push(json!({"required": ["pool"]}));
            new
        };
        let example = r#"{"to_parts":{"pool":"a"},"seat_parts":{"pool":"a"}}"#;
        // No branch there matches everything, so the list grows. No old value matches twice.
        let old = envelope();
        let rules = refused(tree(&old), tree(&grow(&old)), example);
        assert_eq!(rules, ["closed-list"]);
        // A property of that name on the envelope is another instance's.
        let mut other = old.clone();
        other["properties"]["pool"] = json!({});
        let rules = refused(tree(&other), tree(&grow(&other)), example);
        assert_eq!(rules, ["closed-list"]);
        let mut beside = old.clone();
        beside["properties"]["seat_parts"]["properties"] = json!({"pool": {}});
        let mut branch = old.clone();
        let constrains = branch["oneOf"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|b| b.get_mut("properties")?.get_mut("seat_parts"))
            .unwrap();
        constrains["properties"]["pool"] = json!({});
        for named in [beside, branch] {
            for (old, new) in [(&named, grow(&named)), (&old, grow(&named))] {
                let rules = refused(tree(old), tree(&new), example);
                assert_eq!(rules, ["closed-list", "stricter"], "{old}");
            }
        }
    }

    /// `about` stands beside the envelope's choice, which says nothing of it.
    #[test]
    fn a_new_choice_in_a_shared_schema_is_judged_with_its_holder() {
        let target = json!({"$ref": "../common/envelope.v1.schema.json"});
        let tree = |schema: &Value| callers(schema, &target, &json!({}));
        let grow = |old: &Value| {
            let mut new = old.clone();
            let about = &mut new["properties"]["about"];
            about["properties"]["pool"] = json!({"type": "string"});
            about["oneOf"] = json!([{}, {"required": ["pool", "pr"]}]);
            new
        };
        let example = r#"{"about":{"pool":"a"}}"#;
        let mut old = envelope();
        assert!(refused(tree(&old), tree(&grow(&old)), example).is_empty());
        let says = json!({"required": ["about"], "properties": {"about": {"required": ["pool"]}}});
        old["oneOf"].as_array_mut().unwrap().push(says);
        let rules = refused(tree(&old), tree(&grow(&old)), example);
        assert_eq!(rules, ["stricter"]);
    }

    #[test]
    fn windows_removal_compares_loaded_alias_targets_by_folded_path() {
        let alias = "contracts/demo/alias";
        let payload = "contracts/demo/payload";
        let caller = contract(r#"{"$ref":"alias"}"#);
        let reference = |name: &str| with(caller.clone(), alias, &json!({"$ref":name}).to_string());
        for (before, after, contents, rejected) in [
            ("payload", "sub/../payload", "{}", true),
            ("sub/../payload", "payload", "{}", true),
            ("sub/../payload", "other/../payload", "{}", true),
            ("payload", "sub/../payload", "legacy notes", false),
            ("payload", "sub/../other", "{}", false),
        ] {
            let base = with(reference(before), payload, contents);
            let tree = input(reference(after), Some(base));
            let diff = tree.diff().unwrap();
            let report = check_with(&tree, &diff, true).unwrap();
            let findings = report.findings();
            if rejected {
                assert_eq!(findings.len(), 1, "{before} -> {after}");
                assert_eq!(findings[0].rule, "version-in-use");
                assert_eq!(findings[0].file, alias);
            } else {
                assert!(findings.is_empty(), "{before} -> {after}: {findings:?}");
            }
        }
    }

    #[test]
    fn only_windows_folds_links_before_traversal() {
        let state = "contracts/demo/state";
        let caller = "contracts/demo/evt.demo.snapshot.v1.schema.json";
        let mut refs = ReferencePaths {
            windows: true,
            files: &BTreeSet::from([state]),
            links: BTreeSet::from([b"contracts/demo/sub".to_vec()]),
            directories: BTreeSet::new(),
            checkout: None,
        };
        let target = refs.target(caller, "sub/../state").unwrap();
        assert_eq!(target.path, state);
        assert!(refs.reachable(&target));
        assert!(refs.target(caller, "sub/state").is_none());
        assert!(refs.target(caller, "x/../sub/state").is_none());
        refs.windows = false;
        assert!(refs.target(caller, "sub/../state").is_none());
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
            for tree in [head.clone(), with(head.clone(), &alias, "{}")] {
                assert_eq!(rules(tree, Some(base.clone())), ["stricter"], "{name}");
            }
            assert_eq!(
                rules(without(head.clone(), &alias), Some(base.clone())),
                ["stricter", "version-in-use"],
                "{name}"
            );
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
        let documented = r#"{"$ref":"evt.demo.done.v1.schema.json","description":"doc"}"#;
        let described = r#"{"type":"object","properties":{"a":{}},"description":"doc"}"#;
        let literal = r#"{"enum":[{},{"$ref":"evt.demo.done.v1.schema.json"}]}"#;
        let elsewhere = r#"{"properties":{"x":{},"y":{"$ref":"evt.demo.done.v1.schema.json"}}}"#;
        let x = r#"{"$ref":"elsewhere#/properties/x"}"#;
        let y = r#"{"$ref":"elsewhere#/properties/y"}"#;
        let part = r#"{"$ref":"evt.demo.done.v1.schema.json#/properties/a"}"#;
        let spaced = old.replace(':', ": ");
        let constrained = r#"{"$ref":"../demo/alias","required":["b"]}"#;
        let bare = r#"{"$ref":"../demo/alias"}"#;
        for (caller, was, now, target, expected) in [
            (constrained, old, redirect, exclusion, vec!["stricter"]),
            (constrained, old, redirect, grown, vec![]),
            // The alias itself knew the field.
            (bare, grown, redirect, exclusion, vec!["stricter"]),
            // It still leads to the target, or not to it, whatever else it says.
            (bare, redirect, documented, exclusion, vec![]),
            (
                constrained,
                redirect,
                documented,
                exclusion,
                vec!["stricter"],
            ),
            (constrained, old, described, exclusion, vec![]),
            // A value in a literal is no reference.
            (bare, r#"{"enum":[{}]}"#, literal, exclusion, vec![]),
            // Only what a pointer names is reached.
            (bare, grown, x, exclusion, vec![]),
            (bare, grown, y, exclusion, vec!["stricter"]),
            (bare, grown, part, exclusion, vec![]),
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
            base.push(("contracts/demo/elsewhere".into(), elsewhere.into()));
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
    fn a_branch_can_repeat_a_parent_requirement_but_not_add_one() {
        use hgl_ai_kit::testing::schema::Schemas;
        let base = json!({
            "type": "object",
            "required": ["kind"],
            "properties": {"kind": {"type": "string"}, "id": {"type": "string"}},
            "oneOf": [
                {"properties": {"kind": {"const": "a"}}},
                {"properties": {"kind": {"const": "b"}}}
            ]
        });
        let snapshot = |schema: &Value| {
            with(
                contract(&schema.to_string()),
                &format!("{ID}.examples/ok/one.json"),
                r#"{"kind":"a","id":"kept"}"#,
            )
        };
        let mut redundant = base.clone();
        redundant["oneOf"][0]["required"] = json!(["kind"]);
        assert!(rules(snapshot(&redundant), Some(snapshot(&base))).is_empty());

        let mut stricter = base.clone();
        stricter["oneOf"][0]["required"] = json!(["id"]);
        assert_eq!(
            rules(snapshot(&stricter), Some(snapshot(&base))),
            ["required-added"]
        );

        let dir = tempfile::tempdir().unwrap();
        for (name, schema, accepts_missing_id) in [
            ("base.json", &base, true),
            ("redundant.json", &redundant, true),
            ("stricter.json", &stricter, false),
        ] {
            let file = dir.path().join(name);
            std::fs::write(&file, schema.to_string()).unwrap();
            let mut kit = Schemas::new(&[dir.path().to_owned()]);
            for (value, accepted) in [
                (json!({"kind":"a","id":"kept"}), true),
                (json!({"kind":"a"}), accepts_missing_id),
                (json!({"kind":"b"}), true),
                (json!({"kind":"c"}), false),
                (json!({}), false),
            ] {
                let errors = kit.validate(&file, &value);
                assert_eq!(errors.is_empty(), accepted, "{name} {value}: {errors:?}");
            }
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

    #[test]
    fn level_declarations_are_validated_and_preserved_against_base() {
        let with_desc = |desc: &str| {
            let mut value: Value = serde_json::from_str(&schema("")).unwrap();
            value["description"] = json!(desc);
            contract(&value.to_string())
        };
        let task = with_desc("Row. Level: the task's.");
        let task_note = with_desc("Row. Level: the task's (moves with the task).");
        let model = with_desc("Row. Level: the model's, for `session`.");
        let bad = with_desc("Row. Level: unknown.");
        let repeated = with_desc("Level: the task's. Level: the model's.");
        let plain = contract(&schema(""));

        assert!(rules(task.clone(), None).is_empty());
        assert!(rules(task_note.clone(), Some(task.clone())).is_empty());
        assert!(rules(model.clone(), None).is_empty());
        assert!(rules(model, Some(task.clone())).is_empty());
        assert_eq!(
            found(bad.clone(), None),
            [("level".into(), format!("{ID}.schema.json"))]
        );
        assert_eq!(rules(bad, Some(task.clone())), ["level"]);
        assert_eq!(rules(repeated, None), ["level"]);
        assert_eq!(
            found(plain, Some(task)),
            [("level".into(), format!("{ID}.schema.json"))]
        );
    }

    #[test]
    fn new_state_contracts_require_a_valid_level_against_base() {
        let mut base = contract(&schema(""));
        let add_contract = |mut files: Vec<(String, String)>, id: &str, sch: Value| {
            files.push((format!("{id}.schema.json"), sch.to_string()));
            files.push((format!("{id}.examples/ok/one.json"), "{}".into()));
            files.push((format!("{id}.examples/bad/one.json"), "1".into()));
            files
        };
        base = add_contract(
            base,
            "contracts/state/doc.state.task.v3",
            json!({"type": "object", "description": "Task row. Level: the task's."}),
        );
        base = add_contract(
            base,
            "contracts/seat/cmd.seat.run.v1",
            json!({
                "type": "object",
                "description": "Run turn. Level: the model's.",
                "properties": {"result": {"properties": {"session_id": {"type": "string"}}}}
            }),
        );
        base = add_contract(
            base,
            "contracts/bridge/seat-parts.v1",
            json!({"type": "object", "properties": {"name": {"type": "string"}}}),
        );
        base = add_contract(
            base,
            "contracts/usage/evt.usage.cost.v1",
            json!({
                "type": "object",
                "description": "Cost. Level: the task's.",
                "properties": {
                    "workers": {
                        "items": {
                            "properties": {
                                "worker": {"properties": {"kind": {"const": "worker"}}}
                            }
                        }
                    }
                }
            }),
        );
        let state_cases = [
            (
                "contracts/demo/doc.demo.task.v1",
                json!({"type": "object", "properties": {"id": {"type": "string"}}}),
                "Level: the task's.",
            ),
            (
                "contracts/state/doc.state.snapshot.v1",
                json!({"$ref": "./doc.state.task.v3.schema.json"}),
                "Level: the task's.",
            ),
            (
                "contracts/bridge/doc.bridge.checkpoint.v1",
                json!({"type": "object", "properties": {"record": {"$ref": "../roles/handoff.v1.schema.json"}}}),
                "Level: the task's.",
            ),
            (
                "contracts/bridge/doc.bridge.session.v1",
                json!({"type": "object", "oneOf": [{"properties": {"session": {"type": "string"}}}]}),
                "Level: the model's.",
            ),
            (
                "contracts/roles/handoff.v1",
                json!({"type": "object"}),
                "Level: the task's.",
            ),
            (
                "contracts/roles/file.roles.checkpoint.v1",
                json!({"$ref": "./handoff.v1.schema.json"}),
                "Level: the task's.",
            ),
            (
                "contracts/seat/cmd.seat.export.v1",
                json!({"type": "object", "properties": {"request": {"properties": {"binding": {"type": "integer"}}}}}),
                "Level: the model's.",
            ),
            (
                "contracts/seat/cmd.seat.resume.v1",
                json!({"$ref": "./cmd.seat.run.v1.schema.json"}),
                "Level: the model's.",
            ),
            (
                "contracts/seat/cmd.seat.resume.v2",
                json!({"$ref": "./cmd.seat.run.v1.schema.json#/properties/result/properties/session_id"}),
                "Level: the model's.",
            ),
            (
                "contracts/tree/cmd.tree.make.v1",
                json!({"type": "object"}),
                "Level: the task's.",
            ),
            (
                "contracts/usage/evt.usage.snapshot.v1",
                json!({"type": "object", "required": ["cost", "task", "workers"], "properties": {"task": {}}}),
                "Level: the task's.",
            ),
        ];
        for (id, mut sch, level) in state_cases {
            let missing = add_contract(base.clone(), id, sch.clone());
            assert_eq!(
                found(missing, Some(base.clone())),
                [("level".into(), format!("{id}.schema.json"))],
                "{id}"
            );
            sch["description"] = json!(format!("{id}. {level}"));
            let declared = add_contract(base.clone(), id, sch);
            assert!(rules(declared, Some(base.clone())).is_empty(), "{id}");
        }
        let alias = "contracts/demo/state-alias";
        let unrelated_file = "contracts/demo/unrelated";
        let alias_base = add_contract(
            with(
                base.clone(),
                alias,
                r#"{"$ref":"../state/doc.state.task.v3.schema.json"}"#,
            ),
            "contracts/demo/zz.legacy.v1",
            json!({"properties": {"optional": {"$ref": "unrelated"}}}),
        );
        let snapshot = "contracts/demo/evt.demo.snapshot.v1";
        for alias_base in [with(alias_base.clone(), unrelated_file, "{}"), alias_base] {
            let mut event = json!({"$ref": "state-alias"});
            let missing = add_contract(alias_base.clone(), snapshot, event.clone());
            assert_eq!(
                found(missing, Some(alias_base.clone())),
                [("level".into(), format!("{snapshot}.schema.json"))],
            );
            event["description"] = json!("Snapshot. Level: the task's.");
            let declared = add_contract(alias_base.clone(), snapshot, event);
            assert!(rules(declared, Some(alias_base)).is_empty());
        }
        // Non-state contracts need no Level: declaration.
        let empty = json!({"type": "object"});
        for (id, sch) in [
            ("contracts/demo/evt.demo.other.v1", empty.clone()),
            (
                "contracts/demo/evt.demo.control.v1",
                json!({"type": "object", "properties": {"control": {"$ref": "../bridge/seat-parts.v1.schema.json#/properties/name"}}}),
            ),
            (
                "contracts/demo/evt.demo.kind.v1",
                json!({"type": "object", "properties": {"label": {"$ref": "../usage/evt.usage.cost.v1.schema.json#/properties/workers/items/properties/worker/properties/kind"}}}),
            ),
            (
                "contracts/demo/doc.demo.host.v1",
                json!({"type": "object", "required": ["host"], "properties": {"host": {"type": "string"}}}),
            ),
            (
                "contracts/seat/cmd.seat.ping.v1",
                json!({"type": "object", "properties": {"exit": {"type": "integer"}}}),
            ),
        ] {
            let added = add_contract(base.clone(), id, sch);
            assert!(rules(added, Some(base.clone())).is_empty(), "{id}");
        }
        // A new major version of a contract that declared Level: in base must keep one.
        let mut v1: Value = serde_json::from_str(&schema("")).unwrap();
        v1["description"] = json!("Event. Level: the task's.");
        let base_with_level = contract(&v1.to_string());
        let v2_id = "contracts/demo/evt.demo.done.v2";
        let v2_missing = add_contract(base_with_level.clone(), v2_id, empty);
        assert_eq!(
            found(v2_missing, Some(base_with_level.clone())),
            [("level".into(), format!("{v2_id}.schema.json"))]
        );
        let v2_ok = add_contract(
            base_with_level.clone(),
            v2_id,
            json!({"type": "object", "description": "Event v2. Level: the task's."}),
        );
        assert!(rules(v2_ok, Some(base_with_level)).is_empty());
        // An existing state schema that already lacked Level: on base is not failed.
        let legacy_base = add_contract(
            base,
            "contracts/demo/doc.demo.task.v1",
            json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        );
        assert!(rules(legacy_base.clone(), Some(legacy_base)).is_empty());
    }
}
