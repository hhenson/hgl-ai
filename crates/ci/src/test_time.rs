use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;

use crate::{
    common::{
        CountCheck, Counts, line_of, normalize_join, parent, preceding_line, prefix, read, tracked,
    },
    rust_source::{
        Span, cfg_predicate, cfg_spans_in, mask, matching_delimiter, module_decls, module_dir,
        path_attr, predicate_args, production_files, production_files_from, retain_spans,
        rust_construct_end, skip_space, split_predicates, strip_comments,
    },
};

const CHECK: CountCheck = CountCheck {
    label: "test-time",
    baseline: "ci/test-time-baseline.tsv",
    kinds: &["sleep", "clock", "process", "hub"],
};

const WATCHDOGS: &[&str] = &[
    "eventually",
    "paused_until",
    "settle",
    "join_paused",
    "stop_paused",
    "turn_lock_paused",
    "stop",
];

/// The `target_os` values the workspace supports; both are `unix`.
const PLATFORMS: &[&str] = &["linux", "macos"];

fn holds(expression: &str, test: bool, features: &[&str], os: &str) -> bool {
    let expression = expression.trim();
    if expression == "test" {
        return test;
    }
    if let Some(feature) = re!(r#"^feature\s*=\s*"([^"]*)"$"#).captures(expression) {
        return features.contains(&&feature[1]);
    }
    if expression == "unix" {
        return true;
    }
    if let Some(family) = re!(r#"^target_family\s*=\s*"([^"]*)"$"#).captures(expression) {
        return &family[1] == "unix";
    }
    if let Some(target) = re!(r#"^target_os\s*=\s*"([^"]*)"$"#).captures(expression) {
        return &target[1] == os;
    }
    let Some(call) = re!(r"^(not|all|any)\s*\(").captures(expression) else {
        return false;
    };
    let Some(args) = predicate_args(expression, &call) else {
        return false;
    };
    let mut parts = split_predicates(args).into_iter();
    match &call[1] {
        "not" => parts
            .next()
            .is_some_and(|part| !holds(part, test, features, os)),
        "all" => parts.all(|part| holds(part, test, features, os)),
        _ => parts.any(|part| holds(part, test, features, os)),
    }
}

/// Whether some supported platform compiles the item only for its tests.
fn compiled_under_test(expression: &str, features: &[&str]) -> bool {
    PLATFORMS
        .iter()
        .any(|os| holds(expression, true, features, os) && !holds(expression, false, features, os))
}

/// Whether the predicate needs `test` or a test feature, whatever its other
/// conditions (a target, say) turn out to be.
fn requires_test(expression: &str) -> bool {
    let expression = expression.trim();
    if expression == "test"
        || re!(r#"^feature\s*=\s*"(?:integration-tests|test-util)"$"#).is_match(expression)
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

/// Whether the item is test code: it needs a test configuration, or some platform
/// compiles it only in one.
pub(crate) fn test_gated(expression: &str) -> bool {
    const FEATURES: [&[&str]; 4] = [
        &[],
        &["integration-tests"],
        &["test-util"],
        &["integration-tests", "test-util"],
    ];
    requires_test(expression)
        || PLATFORMS.iter().any(|os| {
            !holds(expression, false, &[], os)
                && FEATURES.iter().any(|features| {
                    holds(expression, true, features, os) || holds(expression, false, features, os)
                })
        })
}

pub(crate) fn feature_only(expression: &str) -> bool {
    let expression = expression.trim();
    if re!(r#"^feature\s*=\s*"integration-tests"$"#).is_match(expression) {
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
        parts.any(feature_only)
    } else {
        parts.all(feature_only)
    }
}

/// Whether a leading `#![cfg(...)]` puts the whole file in the integration tier.
/// `code` has comments and literals blanked; `text` keeps the literals at the same offsets.
pub(crate) fn integration_only_file(code: &str, text: &str) -> bool {
    file_cfg(code, text, feature_only)
}

/// Whether a leading `#![cfg(...)]` of the file has a predicate `keep` accepts.
pub(crate) fn file_cfg(code: &str, text: &str, keep: impl Fn(&str) -> bool) -> bool {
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

fn integration_spans(code: &str, text: &str) -> Vec<Span> {
    if integration_only_file(code, text) {
        return vec![(0, code.len())];
    }
    cfg_spans_in(code, text, feature_only)
}

fn without_watchdogs(code: &str) -> String {
    let spans: Vec<_> = re!(r"\bfn\s+([A-Za-z_]\w*)\b")
        .captures_iter(code)
        .filter_map(|c| {
            if !WATCHDOGS.contains(&&c[1]) {
                return None;
            }
            let start = c.get(0)?.start();
            Some((start, rust_construct_end(code, start)?))
        })
        .collect();
    mask(code, &spans)
}

fn paused_spans(code: &str) -> Vec<Span> {
    re!(r"#\s*\[\s*[^\[\]]*start_paused[^\[\]]*\]")
        .find_iter(code)
        .filter_map(|attr| Some((attr.start(), rust_construct_end(code, attr.end())?)))
        .collect()
}

fn inline_modules(raw: &str) -> Vec<(usize, usize, String)> {
    let (_, code) = strip_comments(raw);
    re!(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*\{")
        .captures_iter(&code)
        .filter_map(|m| {
            let attr = m.get(0)?;
            let opening = attr.end() - 1;
            let closing = matching_delimiter(&code, opening, b'{', b'}')?;
            let segment = path_attr(preceding_line(raw, attr.start())).unwrap_or(&m[1]);
            Some((opening, closing, segment.to_owned()))
        })
        .collect()
}

fn test_binary(path: &str) -> bool {
    re!(r"^crates/[^/]+/tests/[^/]+\.rs$").is_match(path)
}

pub(crate) fn test_modules(path: &str, text: &str, raw: &str) -> Vec<String> {
    modules(path, text, raw, test_binary(path))
}

fn modules(path: &str, text: &str, raw: &str, binary: bool) -> Vec<String> {
    let base = if binary {
        parent(path)
    } else {
        module_dir(path)
    };
    let inline = inline_modules(raw);
    let mut candidates = Vec::new();
    for m in module_decls(text) {
        let offset = m.get(0).unwrap().start();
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
        if let Some(attr) = path_attr(preceding_line(text, offset)) {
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

fn unit_test_files(
    root: &Path,
    files: &BTreeSet<String>,
) -> Result<BTreeMap<String, (String, String)>> {
    let mut production: BTreeMap<String, Vec<Vec<&str>>> = BTreeMap::new();
    let mut roots = BTreeSet::new();
    let mut binaries = BTreeMap::<String, bool>::new();
    let targets;
    if root.join("Cargo.toml").is_file() {
        targets = crate::select::unit_test_targets(root)?;
        for package in &targets {
            let flags: Vec<_> = package.features.iter().map(String::as_str).collect();
            roots.extend(package.inline.iter().cloned());
            for path in
                production_files_from(root, files, None, package.inline.clone())?.into_keys()
            {
                production.entry(path).or_default().push(flags.clone());
            }
            for path in &package.binaries {
                *binaries.entry(path.clone()).or_default() |= flags.contains(&"integration-tests");
            }
        }
    } else {
        // Source-only fixtures have no Cargo workspace.
        for path in production_files(root, files, None)?.into_keys() {
            production.insert(path, vec![vec![]]);
        }
        binaries.extend(
            files
                .iter()
                .filter(|p| test_binary(p))
                .map(|p| (p.clone(), false)),
        );
    }
    let mut pending: Vec<_> = production
        .iter()
        .map(|(p, sets)| {
            (
                p.clone(),
                sets.iter().any(|f| f.contains(&"integration-tests")),
            )
        })
        .collect();
    pending.extend(binaries.iter().map(|(p, &enabled)| (p.clone(), enabled)));
    let mut reached = BTreeMap::new();
    let mut enabled = BTreeSet::new();
    while let Some((path, integration)) = pending.pop() {
        // A shared module can be reached by two packages with different
        // defaults. The enabled visit covers both, regardless of order.
        if !files.contains(&path)
            || (integration && !enabled.insert(path.clone()))
            || (!integration && reached.contains_key(&path))
        {
            continue;
        }
        let raw = read(root, &path)?;
        let (text, code) = strip_comments(&raw);
        let binary = binaries.contains_key(&path);
        let selected = if let Some(sets) = production.get(&path)
            && !binary
        {
            retain_spans(
                &raw,
                cfg_spans_in(&code, &text, |cfg| {
                    compiled_under_test(cfg, &[])
                        || sets.iter().any(|flags| compiled_under_test(cfg, flags))
                }),
            )
        } else {
            raw.clone()
        };
        // Spans from the original: selecting test code can blank an integration
        // attribute stacked above it.
        let mut test = if integration {
            selected
        } else {
            mask(&selected, &integration_spans(&code, &text))
        };
        if !test.trim().is_empty() {
            pending.extend(
                modules(&path, &test, &raw, binary || roots.contains(&path))
                    .into_iter()
                    .map(|p| (p, integration)),
            );
        }
        if path == "crates/roles/src/tests.rs" {
            test = without_watchdogs(&test);
        }
        reached.insert(path, (test, raw));
    }
    Ok(reached)
}

fn instant_is_wall(offset: usize, full_text: &str, counted: &str) -> bool {
    let window = prefix(counted, offset, 60);
    if re!(r"(?:^|[^:\w])(?:std\s*::\s*)time\s*::\s*$").is_match(window) {
        return true;
    }
    if re!(r"(?:^|[^:\w])(?:tokio\s*::\s*)?time\s*::\s*$").is_match(window) {
        return false;
    }
    !re!(r"\buse\s+(?:tokio\s*::\s*time|time)\s*::\s*(?:Instant\s*;|\{[^}]*\bInstant\b[^}]*\})")
        .is_match(full_text)
        || re!(r"\buse\s+std\s*::\s*time\s*::\s*(?:Instant\s*;|\{[^}]*\bInstant\b[^}]*\})")
            .is_match(full_text)
}

fn scan(root: &Path) -> Result<Counts> {
    let mut found = Counts::new();
    for (path, (text, full)) in unit_test_files(root, &tracked(root, &["*.rs"])?)? {
        if text.trim().is_empty() {
            continue;
        }
        let (_, code) = strip_comments(&text);
        let paused = paused_spans(&code);
        let sleep =
            re!(r"\b(?:thread\s*::\s*sleep|tokio\s*::\s*time\s*::\s*sleep)\s*\(|\btimeout\s*\(")
                .find_iter(&code)
                .filter(|m| {
                    !paused
                        .iter()
                        .any(|&(start, end)| start <= m.start() && m.start() < end)
                });
        let clock = re!(r"\b(?:Instant|SystemTime)\s*::\s*now\b")
            .find_iter(&code)
            .filter(|m| {
                m.as_str().starts_with("SystemTime") || instant_is_wall(m.start(), &full, &code)
            });
        let process = re!(r"\bCommand\s*::\s*new\s*\(").find_iter(&code);
        let hub = re!(r"\b(?:TestHub|HubOptions)\s*::\s*(?:start|try_start)\s*\(")
            .find_iter(&code)
            .chain(
                re!(r"\.\s*(?:start|try_start)\s*\(")
                    .find_iter(&code)
                    .filter(|m| prefix(&code, m.start(), 600).contains("HubOptions")),
            );
        for (kind, offsets) in [
            ("sleep", sleep.map(|m| m.start()).collect::<Vec<_>>()),
            ("clock", clock.map(|m| m.start()).collect()),
            ("process", process.map(|m| m.start()).collect()),
            ("hub", hub.map(|m| m.start()).collect()),
        ] {
            if let Some(&first) = offsets.first() {
                found
                    .entry(path.clone())
                    .or_default()
                    .insert(kind, (offsets.len(), line_of(&code, first)));
            }
        }
    }
    Ok(found)
}

pub(crate) fn run(root: &Path, print: bool) -> Result<u8> {
    CHECK.run(root, print, || scan(root))
}
