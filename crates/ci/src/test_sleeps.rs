//! The ratchet on sleeps, polling loops and time-outs in test code, in every tier (hgl-ai#1941).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;

use crate::{
    common::{CountCheck, Counts, line_of, read, rust_files},
    rust_source::{
        Span, cfg_spans_in, matching_delimiter, production_files, retain_spans, rust_construct_end,
        skip_space, strip_comments,
    },
    test_time::{compiled_under_test, feature_only, file_cfg, test_modules},
};

const CHECK: CountCheck = CountCheck {
    label: "test-sleeps",
    baseline: "ci/test-sleeps-baseline.tsv",
    kinds: &["sleep", "poll", "timeout"],
};

fn test_gated(expression: &str) -> bool {
    compiled_under_test(expression)
        || feature_only(expression)
        || re!(r#"^feature\s*=\s*"test-util"$"#).is_match(expression.trim())
}

/// Items of a production file that only tests compile.
fn test_spans(code: &str, text: &str) -> Vec<Span> {
    let mut spans = cfg_spans_in(code, text, test_gated);
    spans.extend(
        re!(r"(?m)^[ \t]*#\s*\[\s*(?:tokio\s*::\s*)?test\b")
            .find_iter(code)
            .filter_map(|attr| Some((attr.start(), rust_construct_end(code, attr.end() + 1)?))),
    );
    spans
}

/// Each file with test code, cut to that code. Integration binaries, the shared
/// test hub and modules declared by test code count whole.
fn test_code(root: &Path, files: &BTreeSet<String>) -> Result<BTreeMap<String, String>> {
    let production = production_files(root, files, None)?;
    let mut found = BTreeMap::new();
    let mut whole = Vec::new();
    for path in files {
        let raw = read(root, path)?;
        let (text, code) = strip_comments(&raw);
        if !production.contains_key(path)
            || re!(r"^crates/(?:[^/]+/tests|test-hub/src)/").is_match(path)
            || file_cfg(&code, &text, test_gated)
        {
            whole.push(path.clone());
            continue;
        }
        let test = retain_spans(&raw, test_spans(&code, &text));
        if !test.trim().is_empty() {
            whole.extend(test_modules(path, &test, &raw));
            found.insert(path.clone(), test);
        }
    }
    let mut seen = BTreeSet::new();
    while let Some(path) = whole.pop() {
        if !files.contains(&path) || !seen.insert(path.clone()) {
            continue;
        }
        let raw = read(root, &path)?;
        whole.extend(test_modules(&path, &raw, &raw));
        found.insert(path, raw);
    }
    Ok(found)
}

/// The offsets of the body braces of the loop whose keyword ends at `start`.
fn loop_body(code: &str, start: usize) -> Option<Span> {
    let bytes = code.as_bytes();
    let mut depth = 0;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' if depth == 0 => return None,
            b')' | b']' => depth -= 1,
            b';' if depth == 0 => return None,
            b'{' if depth == 0 => {
                let end = matching_delimiter(code, i, b'{', b'}')?;
                // A brace before `=` or `in` closes a pattern, not the body.
                if !re!(r"^(?:=(?:[^=>]|$)|in\b)").is_match(&code[skip_space(code, end + 1)..]) {
                    return Some((i, end));
                }
                i = end;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Loops that wait by sleeping, yielding or ticking, or that re-read a clock or a
/// state in their condition. A wait counts for its innermost loop only.
fn polling_loops(code: &str) -> Vec<usize> {
    let mut loops = Vec::new();
    let mut polling = BTreeSet::new();
    for keyword in re!(r"\b(?:loop|while|for)\b").find_iter(code) {
        let Some((open, end)) = loop_body(code, keyword.end()) else {
            continue;
        };
        let header = &code[keyword.end()..open];
        // `impl Trait for Type` and `for<'a>` have no `in`.
        if keyword.as_str() == "for" && !re!(r"\bin\b").is_match(header) {
            continue;
        }
        if keyword.as_str() == "while"
            && re!(r"\bInstant\s*::\s*now\b|\.\s*(?:elapsed|exists|try_wait|is_finished)\s*\(")
                .is_match(header)
        {
            polling.insert(keyword.start());
        }
        loops.push((keyword.start(), end));
    }
    for wait in
        re!(r"\b(?:sleep|sleep_until|yield_now|spin_loop|park_timeout)\s*\(|\.\s*tick\s*\(\s*\)")
            .find_iter(code)
    {
        let innermost = loops
            .iter()
            .filter(|&&(start, end)| start < wait.start() && wait.start() < end)
            .map(|&(start, _)| start)
            .max();
        polling.extend(innermost);
    }
    polling.into_iter().collect()
}

fn defines(code: &str, name_at: usize) -> bool {
    re!(r"\bfn$").is_match(code[..name_at].trim_end())
}

fn scan(root: &Path) -> Result<Counts> {
    let mut found = Counts::new();
    for (path, text) in test_code(root, &rust_files(root)?)? {
        let (no_comments, code) = strip_comments(&text);
        // A `.sleep(...)` method is an injected clock or system, not a sleep.
        let mut sleep = re!(r"\bsleep(?:_until)?\s*\(")
            .find_iter(&code)
            .map(|m| m.start())
            .filter(|&at| !defines(&code, at) && !code[..at].trim_end().ends_with('.'))
            .collect::<Vec<_>>();
        // Sleeping child processes: a shell `sleep` in a script, or the program itself.
        sleep.extend(
            // The duration ends the command, so "sleep 2, counted 1" in a message is not one.
            re!(r#"(?m)\bsleep[ \t]+(?:\.?\d[\d.]*[smhd]?|\$\{?\w+\}?|\{\w*\}|infinity)[ \t]*(?:[;&|)<>'"`\\#]|$)|\bCommand\s*::\s*new\s*\(\s*"(?:/usr)?(?:/bin/)?sleep""#)
                .find_iter(&no_comments)
                .map(|m| m.start()),
        );
        sleep.sort_unstable();
        let timeout =
            re!(r"\b(?:timeout|timeout_at|recv_timeout|wait_timeout|wait_timeout_while)\s*\(")
                .find_iter(&code)
                .map(|m| m.start())
                .filter(|&at| !defines(&code, at))
                .collect::<Vec<_>>();
        for (kind, offsets) in [
            ("sleep", sleep),
            ("poll", polling_loops(&code)),
            ("timeout", timeout),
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
