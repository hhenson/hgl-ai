use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;

use crate::{
    common::{
        CountCheck, Counts, line_of, normalize_join, parent, preceding_line, prefix, read,
        rust_files,
    },
    rust_source::{
        Span, cfg_predicate, cfg_spans, mask, matching_delimiter, module_decls, module_dir,
        path_attr, predicate_args, production_files, retain_spans, rust_construct_end, skip_space,
        split_predicates, strip_comments,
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

fn holds(expression: &str, test: bool, os: &str) -> bool {
    let expression = expression.trim();
    if expression == "test" {
        return test;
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
        "not" => parts.next().is_some_and(|part| !holds(part, test, os)),
        "all" => parts.all(|part| holds(part, test, os)),
        _ => parts.any(|part| holds(part, test, os)),
    }
}

/// Whether some supported platform compiles the item only for its tests.
fn compiled_under_test(expression: &str) -> bool {
    PLATFORMS
        .iter()
        .any(|os| holds(expression, true, os) && !holds(expression, false, os))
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

pub(crate) fn inner_cfg(code: &str) -> Option<&str> {
    let mut pos = skip_space(code, 0);
    loop {
        let rest = &code[pos..];
        let end = if rest.starts_with("//") {
            rest.find('\n').map_or(rest.len(), |n| n + 1)
        } else if rest.starts_with("/*") {
            rest.find("*/").map_or(rest.len(), |n| n + 2)
        } else {
            break;
        };
        pos = skip_space(code, pos + end);
    }
    let attr = re!(r"^#\s*!\s*\[").find(&code[pos..])?;
    let opening = pos + attr.end() + code[pos + attr.end()..].find('(')?;
    let closing = matching_delimiter(code, opening, b'(', b')')?;
    Some(cfg_predicate(&code[opening + 1..closing]))
}

fn integration_spans(code: &str) -> Vec<Span> {
    if inner_cfg(code).is_some_and(feature_only) {
        return vec![(0, code.len())];
    }
    cfg_spans(code, feature_only)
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

fn test_modules(path: &str, text: &str, raw: &str) -> Vec<String> {
    let base = if test_binary(path) {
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
                format!("{mod_base}/{name}.rs"),
                format!("{mod_base}/{name}/mod.rs"),
            ]);
        }
    }
    candidates
}

fn unit_test_files(
    root: &Path,
    files: &BTreeSet<String>,
) -> Result<BTreeMap<String, (String, String)>> {
    let production = production_files(root, files, None)?;
    let mut texts = BTreeMap::new();
    let mut pending = Vec::new();
    for path in files {
        let raw = read(root, path)?;
        let selected = if production.contains_key(path) {
            retain_spans(&raw, cfg_spans(&raw, compiled_under_test))
        } else {
            raw.clone()
        };
        // Spans from the original: selecting test code can blank an integration
        // attribute stacked above it.
        let test = mask(&selected, &integration_spans(&raw));
        if (production.contains_key(path) && !test.trim().is_empty()) || test_binary(path) {
            pending.push(path.clone());
        }
        texts.insert(path.clone(), (test, raw));
    }
    let mut reached = BTreeMap::new();
    while let Some(path) = pending.pop() {
        if let Some((mut test, raw)) = texts.remove(&path) {
            pending.extend(test_modules(&path, &test, &raw));
            if path == "crates/roles/src/tests.rs" {
                test = without_watchdogs(&test);
            }
            reached.insert(path, (test, raw));
        }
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
    for (path, (text, full)) in unit_test_files(root, &rust_files(root)?)? {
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
