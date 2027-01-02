//! Rules for shared libraries under `libs/<name>/` (design/v3/2-architecture.md, V4;
//! `contracts/common/file.lib.v1.schema.json`):
//!
//! - `lib-toml`: each library has a tracked `lib.toml` matching `file.lib.v1`, named after
//!   its directory, neither a reserved target name nor a unit's name, listing neither itself
//!   nor any user twice.
//! - `library`: each library has a tracked `Cargo.toml`, each listed user exists under
//!   `units/` or `libs/`, library users form no cycle, every listed user's `Cargo.toml`
//!   depends on the library by path, every path dependency on a library is listed in that
//!   library's `lib.toml`, and a unit or library depends by path only on what V4 permits.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    path::Path,
};

use anyhow::Result;
use hgl_ai_kit::testing::schema::Schemas;

use crate::{
    change::RESERVED,
    finding::{Finding, Report},
    source::Source,
    units::resolve_repo_path,
};

/// The schema of a `lib.toml`, by its path among the contracts built into this program.
const LIB_SCHEMA: &str = "contracts/common/file.lib.v1.schema.json";

const DEP_TABLES: [&str; 5] = [
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// What a `lib.toml` says that the other rules read.
#[derive(Default)]
pub(crate) struct LibToml {
    pub platforms: Vec<String>,
    pub users: Vec<String>,
}

/// Path entries extracted from a `Cargo.toml`.
pub(crate) struct ManifestPaths {
    /// Active dependency path entries (direct `path = ...` and inherited `workspace = true`).
    pub deps: Vec<String>,
    /// Override or workspace-level path entries (`[patch]`, `[replace]`, `[workspace.dependencies]`).
    /// Checked in the forward direction, but not counted as active dependency edges.
    pub overrides: Vec<String>,
    /// Non-dependency paths (`[package]`, `[lib]`, `[[bin]]`, `[[test]]`, `[workspace].members`).
    pub other: Vec<String>,
}

/// The library directories under `libs/` that have tracked files.
pub(crate) fn names(paths: &[String]) -> BTreeSet<&str> {
    paths
        .iter()
        .filter_map(|p| p.strip_prefix("libs/")?.split_once('/').map(|(l, _)| l))
        .collect()
}

/// The lock file required for every library under `libs/`.
pub(crate) fn locks_of(libs: &BTreeSet<&str>) -> Vec<String> {
    libs.iter()
        .map(|lib| format!("libs/{lib}/Cargo.lock"))
        .collect()
}

/// Validate `libs/<dir>/lib.toml` against `file.lib.v1` and the reader checks on its fields.
fn parse_lib_toml(
    schemas: &mut Schemas,
    dir: &str,
    text: &str,
    units: &BTreeSet<&str>,
    out: &mut Report,
) -> Option<LibToml> {
    let path = format!("libs/{dir}/lib.toml");
    let doc: toml::Table = match text.parse() {
        Ok(doc) => doc,
        Err(e) => {
            out.push(Finding::new(
                "lib-toml",
                path,
                format!("does not parse: {}", e.message()),
            ));
            return None;
        }
    };
    let value = match serde_json::to_value(&doc) {
        Ok(v) => v,
        Err(e) => {
            out.push(Finding::new("lib-toml", path, format!("is no JSON: {e}")));
            return None;
        }
    };
    let problems = schemas.validate(Path::new(LIB_SCHEMA), &value);
    if !problems.is_empty() {
        out.push(Finding::new(
            "lib-toml",
            path,
            format!("not file.lib.v1: {}", problems.join("; ")),
        ));
        return None;
    }
    let name = value["name"].as_str().unwrap_or_default();
    if name != dir {
        out.push(Finding::new(
            "lib-toml",
            &path,
            format!("name {name:?} is not its directory's, {dir:?}"),
        ));
    }
    if RESERVED.contains(&dir) {
        out.push(Finding::new(
            "lib-toml",
            &path,
            format!("name {dir:?} is a reserved name"),
        ));
    }
    if units.contains(dir) {
        out.push(Finding::new(
            "lib-toml",
            &path,
            format!("name {dir:?} is also a unit under units/"),
        ));
    }
    let list = |key: &str| -> Vec<String> {
        value[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .map(Into::into)
            .collect()
    };
    let users = list("users");
    let mut seen = BTreeSet::new();
    for user in &users {
        if user == dir {
            out.push(Finding::new(
                "lib-toml",
                &path,
                format!("users lists {dir:?}, its own name"),
            ));
        } else if !seen.insert(user.as_str()) {
            out.push(Finding::new(
                "lib-toml",
                &path,
                format!("users lists {user:?} more than once"),
            ));
        }
    }
    Some(LibToml {
        platforms: list("platforms"),
        users,
    })
}

/// Extract active dependency paths, override/workspace paths, and other paths from `Cargo.toml`.
pub(crate) fn manifest_paths(doc: &toml::Table) -> ManifestPaths {
    let mut ws_deps: BTreeMap<&str, String> = BTreeMap::new();
    let mut overrides = Vec::new();
    let collect_table_paths = |table: &toml::Table, out: &mut Vec<String>| {
        for dep in table.values().filter_map(toml::Value::as_table) {
            if let Some(p) = dep.get("path").and_then(toml::Value::as_str) {
                out.push(p.to_owned());
            }
        }
    };
    if let Some(ws) = doc.get("workspace").and_then(toml::Value::as_table)
        && let Some(table) = ws.get("dependencies").and_then(toml::Value::as_table)
    {
        for (name, dep) in table {
            if let Some(p) = dep
                .as_table()
                .and_then(|t| t.get("path"))
                .and_then(toml::Value::as_str)
            {
                ws_deps.insert(name.as_str(), p.to_owned());
                overrides.push(p.to_owned());
            }
        }
    }
    if let Some(table) = doc.get("replace").and_then(toml::Value::as_table) {
        collect_table_paths(table, &mut overrides);
    }
    if let Some(patches) = doc.get("patch").and_then(toml::Value::as_table) {
        for patch in patches.values().filter_map(toml::Value::as_table) {
            collect_table_paths(patch, &mut overrides);
        }
    }

    let mut deps = Vec::new();
    let collect_deps = |table: &toml::Table, out: &mut Vec<String>| {
        for (name, dep) in table {
            let Some(dep) = dep.as_table() else {
                continue;
            };
            if let Some(p) = dep.get("path").and_then(toml::Value::as_str) {
                out.push(p.to_owned());
            } else if dep.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                let ws_name = dep
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(name.as_str());
                if let Some(p) = ws_deps.get(ws_name) {
                    out.push(p.clone());
                }
            }
        }
    };
    for key in DEP_TABLES {
        if let Some(table) = doc.get(key).and_then(toml::Value::as_table) {
            collect_deps(table, &mut deps);
        }
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            for key in DEP_TABLES {
                if let Some(table) = target.get(key).and_then(toml::Value::as_table) {
                    collect_deps(table, &mut deps);
                }
            }
        }
    }

    let mut other = Vec::new();
    if let Some(pkg) = doc.get("package").and_then(toml::Value::as_table) {
        for key in ["build", "readme", "license-file", "license_file"] {
            if let Some(p) = pkg.get(key).and_then(toml::Value::as_str) {
                other.push(p.to_owned());
            }
        }
    }
    if let Some(lib) = doc.get("lib").and_then(toml::Value::as_table)
        && let Some(p) = lib.get("path").and_then(toml::Value::as_str)
    {
        other.push(p.to_owned());
    }
    for key in ["bin", "example", "test", "bench"] {
        if let Some(items) = doc.get(key).and_then(toml::Value::as_array) {
            for item in items.iter().filter_map(toml::Value::as_table) {
                if let Some(p) = item.get("path").and_then(toml::Value::as_str) {
                    other.push(p.to_owned());
                }
            }
        }
    }
    if let Some(ws) = doc.get("workspace").and_then(toml::Value::as_table)
        && let Some(members) = ws.get("members").and_then(toml::Value::as_array)
    {
        for member in members.iter().filter_map(toml::Value::as_str) {
            other.push(member.to_owned());
        }
    }
    ManifestPaths {
        deps,
        overrides,
        other,
    }
}

/// Shortest directed cycle from `start` back to `start` in `graph`, if any.
fn cycle_from<'a>(
    start: &'a str,
    graph: &BTreeMap<&'a str, BTreeSet<&'a str>>,
) -> Option<Vec<&'a str>> {
    let mut parent: BTreeMap<&'a str, &'a str> = BTreeMap::new();
    let mut queue = VecDeque::new();
    for &next in graph.get(start)? {
        if next == start {
            return Some(vec![start, start]);
        }
        if let Entry::Vacant(slot) = parent.entry(next) {
            slot.insert(start);
            queue.push_back(next);
        }
    }
    while let Some(node) = queue.pop_front() {
        for &next in graph.get(node).into_iter().flatten() {
            if next == start {
                let mut cycle = vec![start];
                let mut cur = node;
                while cur != start {
                    cycle.push(cur);
                    cur = parent[cur];
                }
                cycle.push(start);
                cycle.reverse();
                return Some(cycle);
            }
            if let Entry::Vacant(slot) = parent.entry(next) {
                slot.insert(node);
                queue.push_back(next);
            }
        }
    }
    None
}

/// Validate a resolved `libs/...` path dependency from a unit or library manifest and optionally
/// record an active dependency edge in `deps`.
fn check_lib_dep(
    manifest: &str,
    caller: &str,
    is_lib: bool,
    raw: &str,
    parts: &[String],
    known: (&BTreeSet<&str>, &BTreeMap<&str, LibToml>),
    out: (Option<&mut BTreeSet<String>>, &mut Report),
) {
    let (libs, parsed) = known;
    let (deps, report) = out;
    let Some(target) = parts.get(1).map(String::as_str) else {
        report.push(Finding::new(
            "library",
            manifest,
            format!("path dependency {raw:?} does not name a library"),
        ));
        return;
    };
    if is_lib && target == caller {
        if parts.len() == 2 {
            report.push(Finding::new(
                "library",
                manifest,
                format!("depends on itself ({raw:?})"),
            ));
        }
        return;
    }
    if parts.len() > 2 {
        report.push(Finding::new(
            "library",
            manifest,
            format!("path dependency {raw:?} points inside libs/{target} rather than its root"),
        ));
    }
    if let Some(deps) = deps {
        deps.insert(target.to_owned());
    }
    if !libs.contains(target) {
        report.push(Finding::new(
            "library",
            manifest,
            format!("depends on unknown library {target:?} ({raw:?})"),
        ));
    } else if let Some(lib_toml) = parsed.get(target)
        && !lib_toml.users.iter().any(|u| u == caller)
    {
        report.push(Finding::new(
            "library",
            manifest,
            format!(
                "depends on library {target:?} ({raw:?}), which does not list {caller:?} in libs/{target}/lib.toml"
            ),
        ));
    }
}

/// Read and parse a tracked `Cargo.toml`, reporting unreadable or invalid manifests as `library`.
fn read_manifest(head: &dyn Source, path: &str, out: &mut Report) -> Result<Option<toml::Table>> {
    let Some(text) = head.read(path)? else {
        out.push(Finding::new(
            "library",
            path,
            "tracked by git and not on the disk",
        ));
        return Ok(None);
    };
    match text.parse::<toml::Table>() {
        Ok(doc) => Ok(Some(doc)),
        Err(e) => {
            out.push(Finding::new(
                "library",
                path,
                format!("does not parse: {}", e.message()),
            ));
            Ok(None)
        }
    }
}

/// Validate a dependency or override path entry from a unit or library manifest under V4.
fn check_dep_entry(
    manifest: &str,
    caller: &str,
    is_lib: bool,
    dir: &[&str; 2],
    raw: &str,
    known: (&BTreeSet<&str>, &BTreeMap<&str, LibToml>),
    out: (Option<&mut BTreeSet<String>>, &mut Report),
) {
    let (deps, report) = out;
    let Some(parts) = resolve_repo_path(dir, raw, true) else {
        report.push(Finding::new(
            "library",
            manifest,
            format!("path dependency {raw:?} leaves the repository"),
        ));
        return;
    };
    match parts.first().map(String::as_str) {
        Some("libs") => check_lib_dep(manifest, caller, is_lib, raw, &parts, known, (deps, report)),
        Some("kit") if !is_lib && parts.len() == 1 => {}
        Some("units") if !is_lib && parts.get(1).map(String::as_str) == Some(caller) => {}
        _ => {
            let allowed = if is_lib {
                "a library that lists it"
            } else {
                "kit or a library that lists it"
            };
            let who = if is_lib { "a library" } else { "a unit" };
            report.push(Finding::new(
                "library",
                manifest,
                format!("{who} may depend by path only on {allowed}, not {raw:?}"),
            ));
        }
    }
}

/// Check `lib-toml` and `library` across `libs/`, `units/`, and `kit/`.
/// Returns the parsed `lib.toml` entries so `units` can validate each library's recipes.
pub(crate) fn check<'a>(
    head: &dyn Source,
    tracked: &BTreeSet<&str>,
    units: &BTreeSet<&str>,
    libs: &BTreeSet<&'a str>,
    schemas: &mut Schemas,
    out: &mut Report,
) -> Result<BTreeMap<&'a str, LibToml>> {
    let mut parsed: BTreeMap<&'a str, LibToml> = BTreeMap::new();
    for &lib in libs {
        let path = format!("libs/{lib}/lib.toml");
        let text = if tracked.contains(path.as_str()) {
            head.read(&path)?
        } else {
            None
        };
        match text {
            None => out.push(Finding::new("lib-toml", path, "lib.toml is missing")),
            Some(text) => {
                if let Some(toml) = parse_lib_toml(schemas, lib, &text, units, out) {
                    parsed.insert(lib, toml);
                }
            }
        }
    }

    // `kit` sits below units and never depends on a library.
    if tracked.contains("kit/Cargo.toml")
        && let Some(doc) = read_manifest(head, "kit/Cargo.toml", out)?
    {
        let paths = manifest_paths(&doc);
        for raw in paths
            .deps
            .into_iter()
            .chain(paths.overrides)
            .chain(paths.other)
        {
            if let Some(parts) = resolve_repo_path(&["kit"], &raw, true)
                && parts.first().map(String::as_str) == Some("libs")
            {
                let target = parts.get(1).map_or("", String::as_str);
                out.push(Finding::new(
                    "library",
                    "kit/Cargo.toml",
                    format!("kit may not depend on library {target:?} ({raw:?})"),
                ));
            }
        }
    }

    let mut unit_deps: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut lib_deps: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();

    for (is_lib, kind, names) in [(false, "units", units), (true, "libs", libs)] {
        for &pkg in names {
            let path = format!("{kind}/{pkg}/Cargo.toml");
            if !tracked.contains(path.as_str()) {
                if is_lib {
                    out.push(Finding::new("library", &path, "Cargo.toml is missing"));
                }
                continue;
            }
            let Some(doc) = read_manifest(head, &path, out)? else {
                continue;
            };
            let paths = manifest_paths(&doc);
            let dir = [kind, pkg];
            let dep_set = if is_lib {
                lib_deps.entry(pkg).or_default()
            } else {
                unit_deps.entry(pkg).or_default()
            };
            let mut seen_deps: BTreeSet<&str> = BTreeSet::new();
            for raw in &paths.deps {
                if seen_deps.insert(raw.as_str()) {
                    check_dep_entry(
                        &path,
                        pkg,
                        is_lib,
                        &dir,
                        raw,
                        (libs, &parsed),
                        (Some(dep_set), out),
                    );
                }
            }
            for raw in &paths.overrides {
                if seen_deps.insert(raw.as_str()) {
                    check_dep_entry(&path, pkg, is_lib, &dir, raw, (libs, &parsed), (None, out));
                }
            }
            for raw in &paths.other {
                if is_lib {
                    let allowed = resolve_repo_path(&dir, raw, true).is_some_and(|parts| {
                        (parts.first().map(String::as_str) == Some("libs")
                            && parts.get(1).map(String::as_str) == Some(pkg))
                            || parts.first().map(String::as_str) == Some("contracts")
                    });
                    if !allowed {
                        out.push(Finding::new(
                            "library",
                            &path,
                            format!("a library manifest may not read {raw:?}"),
                        ));
                    }
                } else if let Some(parts) = resolve_repo_path(&dir, raw, true)
                    && parts.first().map(String::as_str) == Some("libs")
                {
                    out.push(Finding::new(
                        "library",
                        &path,
                        format!(
                            "unit manifest may not point into libs/ outside dependencies ({raw:?})"
                        ),
                    ));
                }
            }
        }
    }

    // Reverse check: every listed user in `lib.toml` exists and depends on the library.
    let mut graph: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (&lib, toml) in &parsed {
        let path = format!("libs/{lib}/lib.toml");
        let mut checked = BTreeSet::new();
        for user in &toml.users {
            if user == lib || !checked.insert(user.as_str()) {
                continue;
            }
            if units.contains(user.as_str()) {
                if !unit_deps
                    .get(user.as_str())
                    .is_some_and(|d| d.contains(lib))
                {
                    out.push(Finding::new(
                        "library",
                        &path,
                        format!(
                            "lists user {user:?}, but units/{user}/Cargo.toml does not depend on libs/{lib}"
                        ),
                    ));
                }
            } else if let Some(&user_lib) = libs.get(user.as_str()) {
                graph.entry(lib).or_default().insert(user_lib);
                if !lib_deps.get(user_lib).is_some_and(|d| d.contains(lib)) {
                    out.push(Finding::new(
                        "library",
                        &path,
                        format!(
                            "lists user {user:?}, but libs/{user}/Cargo.toml does not depend on libs/{lib}"
                        ),
                    ));
                }
            } else {
                out.push(Finding::new(
                    "library",
                    &path,
                    format!("lists user {user:?}, which is neither a unit nor a library"),
                ));
            }
        }
    }

    // Cycle check: libraries never list each other in a circle.
    for &lib in parsed.keys() {
        if let Some(cycle) = cycle_from(lib, &graph) {
            out.push(Finding::new(
                "library",
                format!("libs/{lib}/lib.toml"),
                format!("cycle in library users: {}", cycle.join(" -> ")),
            ));
        }
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests;
