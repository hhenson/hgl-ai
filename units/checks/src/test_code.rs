//! Which of v3's Rust code only tests compile, for `test-sleeps` (all tiers) and `test-time`
//! (unit tier). From v2: `crates/ci/src/test_sleeps.rs` (`test_spans`, `test_code`),
//! `test_time.rs` (the `cfg` predicates, `Cargo.toml` test-target gating and the module walk)
//! and `rust_source.rs` (`module_dir`, `module_decls`, `path_attr`), with v3's test feature
//! `integration` and its test directories, and reading the files that it is given in place of
//! a checkout.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use regex::Captures;

use crate::rust_source::{
    Span, cfg_predicate, cfg_spans_in, mask, matching_delimiter, predicate_args, re, retain_spans,
    rust_construct_end, skip_space, split_predicates, strip_comments,
};

/// Supported `(target_os, target_arch)` pairs for v3 units (all `unix`).
const TARGETS: &[(&str, &str)] = &[
    ("linux", "x86_64"),
    ("linux", "aarch64"),
    ("macos", "aarch64"),
];
/// The features that only a test build turns on: v3's, and two that copied code names.
const FEATURES: [&str; 3] = ["integration", "integration-tests", "test-util"];

/// 3-valued evaluation of a `cfg(...)` predicate on `(test, features, os, arch)`:
/// `Some(true)` = enabled, `Some(false)` = disabled, `None` = depends on an unmodeled
/// condition (such as `debug_assertions`).
fn eval_cfg(expr: &str, test: bool, features: &[&str], os: &str, arch: &str) -> Option<bool> {
    let expr = expr.trim();
    if expr == "test" {
        return Some(test);
    }
    if let Some(feature) = re!(r#"^feature\s*=\s*"([^"]*)"$"#).captures(expr) {
        return Some(features.contains(&&feature[1]));
    }
    if expr == "unix" {
        return Some(true);
    }
    if expr == "windows" {
        return Some(false);
    }
    if let Some(family) = re!(r#"^target_family\s*=\s*"([^"]*)"$"#).captures(expr) {
        return Some(&family[1] == "unix");
    }
    if let Some(target) = re!(r#"^target_os\s*=\s*"([^"]*)"$"#).captures(expr) {
        return Some(&target[1] == os);
    }
    if let Some(target) = re!(r#"^target_arch\s*=\s*"([^"]*)"$"#).captures(expr) {
        return Some(&target[1] == arch);
    }
    let call = re!(r"^(not|all|any)\s*\(").captures(expr)?;
    let args = predicate_args(expr, &call)?;
    let parts = split_predicates(args);
    match &call[1] {
        "not" => parts
            .first()
            .and_then(|part| eval_cfg(part, test, features, os, arch))
            .map(|value| !value),
        "all" => {
            let mut unknown = false;
            for part in parts {
                match eval_cfg(part, test, features, os, arch) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            (!unknown).then_some(true)
        }
        _ => {
            let mut unknown = false;
            for part in parts {
                match eval_cfg(part, test, features, os, arch) {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            (!unknown).then_some(false)
        }
    }
}

/// Whether the predicate needs `test` or a test feature, whatever its other
/// conditions (a target, say) turn out to be.
fn requires_test(expression: &str) -> bool {
    let expression = expression.trim();
    if expression == "test"
        || re!(r#"^feature\s*=\s*"(?:integration|integration-tests|test-util)"$"#)
            .is_match(expression)
    {
        return true;
    }
    let Some(call) = re!(r"^(all|any)\s*\(").captures(expression) else {
        return false;
    };
    let Some(args) = predicate_args(expression, &call) else {
        return false;
    };
    let mut parts = split_predicates(args).into_iter();
    if &call[1] == "all" {
        parts.any(requires_test)
    } else {
        parts.all(requires_test)
    }
}

/// Whether the target `(os, arch)` may compile the item under `test` and never without `test`.
fn compiled_under_test(expr: &str, features: &[&str], os: &str, arch: &str) -> bool {
    eval_cfg(expr, true, features, os, arch) != Some(false)
        && eval_cfg(expr, false, features, os, arch) == Some(false)
}

/// Whether `expr` disables the item in default unit tests on `(os, arch)`.
fn excluded_in_unit_tests(expr: &str, defaults: &[&str], os: &str, arch: &str) -> bool {
    eval_cfg(expr, true, defaults, os, arch) == Some(false)
}

/// Whether `expr` disables the item in default non-test builds on `(os, arch)`.
fn excluded_in_production(expr: &str, defaults: &[&str], os: &str, arch: &str) -> bool {
    eval_cfg(expr, false, defaults, os, arch) == Some(false)
}

/// Whether the item is test code: it needs a test configuration, or some supported target
/// compiles it only in one.
fn test_gated(expression: &str) -> bool {
    requires_test(expression)
        || TARGETS.iter().any(|&(os, arch)| {
            eval_cfg(expression, false, &[], os, arch) != Some(true)
                && [&FEATURES[..0], &FEATURES[..]].iter().any(|features| {
                    eval_cfg(expression, true, features, os, arch) == Some(true)
                        || eval_cfg(expression, false, features, os, arch) == Some(true)
                })
        })
}

/// Whether a leading `#![cfg(...)]` of the file has a predicate `keep` accepts. `code` has
/// comments and literals blanked; `text` keeps the literals at the same offsets.
fn file_cfg(code: &str, text: &str, keep: impl Fn(&str) -> bool) -> bool {
    let mut pos = skip_space(code, 0);
    while let Some(attr) = re!(r"^#\s*!\s*\[").find(&code[pos..]) {
        let bracket = pos + attr.end() - 1;
        let Some(end) = matching_delimiter(code, bracket, b'[', b']') else {
            break;
        };
        if let Some(cfg) = re!(r"^\s*cfg\s*\(").find(&code[bracket + 1..end]) {
            let opening = bracket + cfg.end();
            if matching_delimiter(code, opening, b'(', b')')
                .is_some_and(|closing| keep(cfg_predicate(&text[opening + 1..closing])))
            {
                return true;
            }
        }
        pos = skip_space(code, end + 1);
    }
    false
}

fn excluded_unit_spans(
    code: &str,
    text: &str,
    defaults: &[&str],
    os: &str,
    arch: &str,
) -> Vec<Span> {
    let excluded = |expr: &str| excluded_in_unit_tests(expr, defaults, os, arch);
    if file_cfg(code, text, excluded) {
        return vec![(0, code.len())];
    }
    cfg_spans_in(code, text, excluded)
}

fn test_fn_spans(code: &str) -> Vec<Span> {
    re!(r"#\s*\[\s*(?:tokio\s*::\s*)?test\b")
        .find_iter(code)
        .filter_map(|attr| {
            let bracket = attr.start() + attr.as_str().find('[')?;
            let end = matching_delimiter(code, bracket, b'[', b']')? + 1;
            Some((attr.start(), rust_construct_end(code, end)?))
        })
        .collect()
}

/// Items of a production file that only tests compile.
fn test_spans(code: &str, text: &str) -> Vec<Span> {
    let mut spans = cfg_spans_in(code, text, test_gated);
    spans.extend(test_fn_spans(code));
    spans
}

/// Test programs in both tiers, benches and the kit's shared test support.
fn test_directory(path: &str) -> bool {
    re!(r"^(?:units/[^/]+|kit)/(?:tests|integration|benches)/|^kit/src/testing(?:/|\.rs$)")
        .is_match(path)
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn normalize_join(base: &str, path: &str) -> String {
    let mut result = PathBuf::new();
    for part in Path::new(base).join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            _ => result.push(part),
        }
    }
    result
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

fn module_dir(path: &str) -> &str {
    let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
    if matches!(name, "lib.rs" | "main.rs" | "mod.rs") || directory.ends_with("/bin") {
        directory
    } else {
        path.strip_suffix(".rs").unwrap_or(path)
    }
}

fn module_decls(text: &str) -> impl Iterator<Item = Captures<'_>> {
    re!(r"\b(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;")
        .captures_iter(text)
        .filter(|m| {
            let start = m.get(0).map_or(0, |m| m.start());
            !text[..start].ends_with('#')
        })
}

/// The unit or the kit that holds a Rust file.
pub(crate) fn rust_target(path: &str) -> Option<&str> {
    let rest = path.strip_suffix(".rs")?;
    if rest.starts_with("kit/") {
        return Some("kit");
    }
    let unit = rest.strip_prefix("units/")?.split_once('/')?.0;
    Some(&path[.."units/".len() + unit.len()])
}

fn path_attr(line: &str) -> Option<&str> {
    re!(r#"#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]\s*$"#)
        .captures(line)
        .and_then(|attr| attr.get(1))
        .map(|path| path.as_str())
}

/// A `#[path = "..."]` attribute in the contiguous outer attributes before `offset`.
fn preceding_path_attr<'a>(text: &'a str, code: &str, offset: usize) -> Option<&'a str> {
    let bytes = code.as_bytes();
    let mut end = code[..offset].trim_end().len();
    while end > 0 && bytes[end - 1] == b']' {
        let mut depth = 0usize;
        let mut i = end;
        let mut open = None;
        while i > 0 {
            i -= 1;
            match bytes[i] {
                b']' => depth += 1,
                b'[' => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let open = open?;
        let before_bracket = code[..open].trim_end();
        let before_hash = before_bracket.strip_suffix('#')?;
        if let Some(path) = path_attr(&text[before_hash.len()..end]) {
            return Some(path);
        }
        end = before_hash.trim_end().len();
    }
    None
}

fn inline_modules(raw_text: &str, raw_code: &str) -> Vec<(usize, usize, String)> {
    re!(r"\b(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*\{")
        .captures_iter(raw_code)
        .filter_map(|m| {
            let attr = m.get(0)?;
            if raw_code[..attr.start()].ends_with('#') {
                return None;
            }
            let opening = attr.end() - 1;
            let closing = matching_delimiter(raw_code, opening, b'{', b'}')?;
            let path = preceding_path_attr(raw_text, raw_code, attr.start());
            let segment = path.unwrap_or(&m[1]);
            Some((opening, closing, segment.to_owned()))
        })
        .collect()
}

/// The files that `text` declares as modules, resolved from `path`.
fn modules(path: &str, text: &str, raw: &str, is_root: bool) -> Vec<String> {
    let base = if is_root {
        parent(path)
    } else {
        module_dir(path)
    };
    let (raw_text, raw_code) = strip_comments(raw);
    let (_, text_code) = strip_comments(text);
    let inline = inline_modules(&raw_text, &raw_code);
    let mut candidates = Vec::new();
    // A crate wrapper can include its implementation at the crate root.
    for m in re!(r#"\binclude!\s*\(\s*"([^"]+\.rs)"\s*\)"#).captures_iter(&raw_text) {
        if text_code[m.get(0).unwrap().start()..].starts_with("include!") {
            candidates.push(normalize_join(parent(path), &m[1]));
        }
    }
    for m in module_decls(&text_code) {
        let offset = m.get(0).map_or(0, |m| m.start());
        let enclosed = inline
            .iter()
            .filter(|(start, end, _)| *start < offset && offset < *end)
            .map(|(_, _, segment)| segment.as_str())
            .collect::<Vec<_>>();
        let mod_base = if enclosed.is_empty() {
            base.to_owned()
        } else {
            normalize_join(base, &enclosed.join("/"))
        };
        if let Some(attr) = preceding_path_attr(&raw_text, &raw_code, offset) {
            let directory = if enclosed.is_empty() {
                parent(path)
            } else {
                &mod_base
            };
            candidates.push(normalize_join(directory, attr));
        } else {
            let name = &m[1];
            candidates.extend([
                normalize_join(&mod_base, &format!("{name}.rs")),
                normalize_join(&mod_base, &format!("{name}/mod.rs")),
            ]);
        }
    }
    candidates
}

/// The files that `text`, a file's test code, declares as modules.
fn test_modules(path: &str, text: &str, raw: &str) -> Vec<String> {
    let binary = re!(r"^(?:units/[^/]+|kit)/tests/[^/]+\.rs$").is_match(path);
    modules(path, text, raw, binary)
}

/// Each file with test code, cut to that code; its lines stay where they were.
/// Test directories and modules declared only by test code count whole.
pub fn test_code(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    // An integration harness can include the library or import a private
    // production module. Keep scanning its test spans without treating every
    // deadline in the program under test as a test deadline.
    let roots = files
        .keys()
        .filter(|p| p.ends_with("/src/lib.rs") || p.ends_with("/src/main.rs"))
        .cloned()
        .collect();
    let production = production_files(files, &roots, test_gated);
    let mut found = BTreeMap::new();
    let mut whole = Vec::new();
    for (path, raw) in files {
        let (text, code) = strip_comments(raw);
        if test_directory(path) || file_cfg(&code, &text, test_gated) {
            whole.push(path.clone());
            continue;
        }
        let test = retain_spans(raw, test_spans(&code, &text));
        if !test.trim().is_empty() {
            whole.extend(test_modules(path, &test, raw));
            found.insert(path.clone(), test);
        }
    }
    let mut seen = BTreeSet::new();
    while let Some(path) = whole.pop() {
        let Some(raw) = files.get(&path) else {
            continue;
        };
        if seen.insert(path.clone()) {
            whole.extend(
                test_modules(&path, raw, raw)
                    .into_iter()
                    .filter(|child| !production.contains(child)),
            );
            found.insert(path, raw.clone());
        }
    }
    found
}

struct TargetConfig {
    default_features: BTreeSet<String>,
    prod_roots: BTreeSet<String>,
    enabled_tests: BTreeSet<String>,
}

pub(crate) fn features_from(table: &toml::Table, root: &str) -> BTreeSet<String> {
    let Some(features) = table.get("features").and_then(toml::Value::as_table) else {
        return BTreeSet::new();
    };
    let mut pending = vec![root.to_owned()];
    let mut enabled = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if !enabled.insert(name.clone()) {
            continue;
        }
        if let Some(deps) = features.get(&name).and_then(toml::Value::as_array) {
            for dep in deps.iter().filter_map(toml::Value::as_str) {
                pending.push(dep.to_owned());
            }
        }
    }
    enabled
}

fn required_features_met(entry: &toml::Table, defaults: &BTreeSet<String>) -> bool {
    entry
        .get("required-features")
        .and_then(toml::Value::as_array)
        .is_none_or(|reqs| {
            reqs.iter()
                .all(|v| v.as_str().is_some_and(|f| defaults.contains(f)))
        })
}

fn is_auto_entry(path: &str, dir_prefix: &str) -> bool {
    let Some(rest) = path.strip_prefix(dir_prefix) else {
        return false;
    };
    if let Some(stem) = rest.strip_suffix(".rs")
        && !stem.is_empty()
        && !stem.contains('/')
    {
        return true;
    }
    rest.strip_suffix("/main.rs")
        .is_some_and(|dir| !dir.is_empty() && !dir.contains('/'))
}

fn target_config(
    target: &str,
    manifest: Option<&str>,
    files: &BTreeMap<String, String>,
) -> TargetConfig {
    let mut defaults = BTreeSet::new();
    let mut autotests = true;
    let mut autobins = true;
    let mut lib_path = None;
    let mut lib_test = true;
    let mut enabled_bins = BTreeSet::new();
    let mut disabled_bins = BTreeSet::new();
    let mut enabled_tests = BTreeSet::new();
    let mut disabled_tests = BTreeSet::new();

    if let Some(table) = manifest.and_then(|text| toml::from_str::<toml::Table>(text).ok()) {
        defaults = features_from(&table, "default");
        defaults.remove("default");
        let package = table.get("package").and_then(toml::Value::as_table);
        let pkg_name = package
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str);
        if let Some(v) = package
            .and_then(|p| p.get("autotests"))
            .and_then(toml::Value::as_bool)
        {
            autotests = v;
        }
        if let Some(v) = package
            .and_then(|p| p.get("autobins"))
            .and_then(toml::Value::as_bool)
        {
            autobins = v;
        }
        if let Some(lib) = table.get("lib").and_then(toml::Value::as_table) {
            if lib.get("test").and_then(toml::Value::as_bool) == Some(false) {
                lib_test = false;
            }
            if let Some(path) = lib.get("path").and_then(toml::Value::as_str) {
                lib_path = Some(normalize_join(target, path));
            }
        }
        for bin in table
            .get("bin")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
        {
            let enabled = required_features_met(bin, &defaults)
                && bin.get("test").and_then(toml::Value::as_bool) != Some(false);
            let paths = if let Some(path) = bin.get("path").and_then(toml::Value::as_str) {
                vec![normalize_join(target, path)]
            } else if let Some(name) = bin.get("name").and_then(toml::Value::as_str) {
                let mut candidates = vec![
                    format!("{target}/src/bin/{name}.rs"),
                    format!("{target}/src/bin/{name}/main.rs"),
                ];
                if pkg_name == Some(name) {
                    candidates.push(format!("{target}/src/main.rs"));
                }
                candidates
            } else {
                Vec::new()
            };
            for path in paths {
                if enabled {
                    if files.contains_key(&path) {
                        enabled_bins.insert(path);
                    }
                } else {
                    disabled_bins.insert(path);
                }
            }
        }
        for test in table
            .get("test")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
        {
            let enabled = required_features_met(test, &defaults)
                && test.get("test").and_then(toml::Value::as_bool) != Some(false);
            let paths = if let Some(path) = test.get("path").and_then(toml::Value::as_str) {
                vec![normalize_join(target, path)]
            } else if let Some(name) = test.get("name").and_then(toml::Value::as_str) {
                vec![
                    format!("{target}/tests/{name}.rs"),
                    format!("{target}/tests/{name}/main.rs"),
                ]
            } else {
                Vec::new()
            };
            for path in paths {
                if enabled {
                    if files.contains_key(&path) {
                        enabled_tests.insert(path);
                    }
                } else {
                    disabled_tests.insert(path);
                }
            }
        }
    }

    let mut prod_roots = BTreeSet::new();
    if lib_test {
        let lib = lib_path.unwrap_or_else(|| format!("{target}/src/lib.rs"));
        if files.contains_key(&lib) {
            prod_roots.insert(lib);
        }
    }
    prod_roots.extend(enabled_bins);
    if autobins {
        let main = format!("{target}/src/main.rs");
        if files.contains_key(&main) && !disabled_bins.contains(&main) {
            prod_roots.insert(main);
        }
        let bin_prefix = format!("{target}/src/bin/");
        for path in files.keys() {
            if is_auto_entry(path, &bin_prefix) && !disabled_bins.contains(path) {
                prod_roots.insert(path.clone());
            }
        }
    }
    if autotests {
        let tests_prefix = format!("{target}/tests/");
        for path in files.keys() {
            if is_auto_entry(path, &tests_prefix) && !disabled_tests.contains(path) {
                enabled_tests.insert(path.clone());
            }
        }
    }
    if manifest.is_none() && prod_roots.is_empty() {
        let src_prefix = format!("{target}/src/");
        for path in files.keys() {
            if path.starts_with(&src_prefix) {
                prod_roots.insert(path.clone());
            }
        }
    }

    TargetConfig {
        default_features: defaults,
        prod_roots,
        enabled_tests,
    }
}

/// A file's `(test_slice, active_full_file)` view for one supported `(target_os, target_arch)`
/// target, with byte offsets and lines preserved.
pub type UnitTestView = (String, String);

fn production_files(
    files: &BTreeMap<String, String>,
    roots: &BTreeSet<String>,
    non_prod_cfg: impl Fn(&str) -> bool + Copy,
) -> BTreeSet<String> {
    let mut production = BTreeSet::new();
    let mut prod_pending: Vec<String> = roots.iter().cloned().collect();
    while let Some(path) = prod_pending.pop() {
        let Some(raw) = files.get(&path) else {
            continue;
        };
        if !production.insert(path.clone()) {
            continue;
        }
        let (text, code) = strip_comments(raw);
        if file_cfg(&code, &text, non_prod_cfg) {
            continue;
        }
        let mut non_prod = cfg_spans_in(&code, &text, non_prod_cfg);
        non_prod.extend(test_fn_spans(&code));
        let prod_only = mask(&code, &non_prod);
        for child in modules(&path, &prod_only, raw, roots.contains(&path)) {
            if files.contains_key(&child) {
                prod_pending.push(child);
            }
        }
    }

    production
}

fn unit_test_code_for_target_platform(
    cfg: &TargetConfig,
    defaults: &[&str],
    files: &BTreeMap<String, String>,
    os: &str,
    arch: &str,
) -> BTreeMap<String, UnitTestView> {
    let production = production_files(files, &cfg.prod_roots, |expr| {
        excluded_in_production(expr, defaults, os, arch)
    });
    let mut found = BTreeMap::new();
    let mut whole: Vec<String> = cfg.enabled_tests.iter().cloned().collect();
    for path in &production {
        if cfg.enabled_tests.contains(path) {
            continue;
        }
        let raw = &files[path];
        let (text, code) = strip_comments(raw);
        let excluded = excluded_unit_spans(&code, &text, defaults, os, arch);
        let unit_cfg = |expr: &str| {
            compiled_under_test(expr, &[], os, arch)
                || compiled_under_test(expr, defaults, os, arch)
        };
        let selected = if file_cfg(&code, &text, unit_cfg) {
            raw.clone()
        } else {
            let mut spans = cfg_spans_in(&code, &text, unit_cfg);
            spans.extend(test_fn_spans(&code));
            retain_spans(raw, spans)
        };
        // Mask inactive gates from the original so stacked attributes stay intact.
        let test = mask(&selected, &excluded);
        if !test.trim().is_empty() {
            whole.extend(modules(path, &test, raw, cfg.prod_roots.contains(path)));
            let active_full = mask(raw, &excluded);
            found.insert(path.clone(), (test, active_full));
        }
    }

    let mut seen = BTreeSet::new();
    while let Some(path) = whole.pop() {
        let Some(raw) = files.get(&path) else {
            continue;
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let (text, code) = strip_comments(raw);
        let excluded = excluded_unit_spans(&code, &text, defaults, os, arch);
        let test = mask(raw, &excluded);
        if !test.trim().is_empty() {
            let is_root = cfg.enabled_tests.contains(&path) || cfg.prod_roots.contains(&path);
            whole.extend(modules(&path, &test, raw, is_root));
            found.insert(path, (test.clone(), test));
        }
    }
    found
}

fn unit_test_code_for_target(
    target: &str,
    files: &BTreeMap<String, String>,
    manifest: Option<&str>,
) -> BTreeMap<String, Vec<UnitTestView>> {
    let cfg = target_config(target, manifest, files);
    let defaults: Vec<&str> = cfg.default_features.iter().map(String::as_str).collect();
    let mut found: BTreeMap<String, Vec<UnitTestView>> = BTreeMap::new();
    for &(os, arch) in TARGETS {
        for (path, view) in unit_test_code_for_target_platform(&cfg, &defaults, files, os, arch) {
            let entry = found.entry(path).or_default();
            if !entry.contains(&view) {
                entry.push(view);
            }
        }
    }
    found
}

/// Each file with unit-tier test code, returning distinct `(test, active_full)` views across
/// supported `(target_os, target_arch)` targets with byte offsets and lines preserved.
/// Inactive `#[cfg(...)]` / `#![cfg(...)]` gates under default features and `Cargo.toml`
/// `[[test]]` entries gated by `required-features` are excluded.
pub fn unit_test_code(
    files: &BTreeMap<String, String>,
    manifests: &BTreeMap<String, String>,
) -> BTreeMap<String, Vec<UnitTestView>> {
    let mut by_target: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for (path, text) in files {
        if let Some(target) = rust_target(path) {
            by_target
                .entry(target)
                .or_default()
                .insert(path.clone(), text.clone());
        }
    }
    let mut found = BTreeMap::new();
    for (target, target_files) in by_target {
        let manifest = manifests.get(target).map(String::as_str);
        found.extend(unit_test_code_for_target(target, &target_files, manifest));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gated_checks_all_supported_os_and_arch_targets() {
        let lib = concat!(
            "#[cfg(any(test, target_arch = \"x86_64\"))]\n",
            "mod cases { fn f() { let _ = 1; } }\n",
        );
        let files = BTreeMap::from([("units/demo/src/lib.rs".to_owned(), lib.to_owned())]);
        let found = test_code(&files);
        assert!(
            found
                .get("units/demo/src/lib.rs")
                .is_some_and(|code| code.contains("mod cases")),
            "{found:?}"
        );
    }
}
