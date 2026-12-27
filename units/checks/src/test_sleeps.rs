//! The `test-sleeps` rule of `change` (hgl-ai#3250): the test code of a unit and of the
//! kit, in every tier, gains no sleep, polling loop, time-out or interval timer
//! (hgl-ai#1941). The counting is v2's (`crates/ci/src/test_sleeps.rs`), with interval
//! timers and `SystemTime` loops added (hgl-ai#5350). v2 keeps a baseline file; here the
//! base of the change is the baseline, so nothing is written down and a count that falls
//! needs no edit.
//!
//! The counts are of one target, a unit or the kit, so a test may move between its files.
//! A hang guard around an event wait is a time-out that stays: a comment
//! `// test-sleeps: exception: <why>` on its line, or above it, leaves it out of the count.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use regex::Regex;

use crate::{
    diff::Diff,
    finding::Finding,
    rust_source::{Span, matching_delimiter, re, skip_space, string_literals, strip_comments},
    source::Source,
    test_code::{
        imports::{Imports, extract_path_before},
        sleep_cfg_views, test_code,
    },
};

const RULE: &str = "test-sleeps";
const KINDS: [&str; 4] = ["sleep", "poll", "timeout", "timer"];

const WAIT_NAMES: &[&str] = &[
    "sleep",
    "sleep_until",
    "timeout",
    "timeout_at",
    "yield_now",
    "spin_loop",
    "park_timeout",
    "interval",
    "interval_at",
    "SystemTime",
];

/// Spell calls by the import bound in this configuration. Keep their original
/// offsets so the same site counts once across configurations.
fn unaliased(code: String, full: &str) -> (String, Vec<AliasEdit>) {
    let imports = Imports::parse(full);
    let mut normalized = String::with_capacity(code.len());
    let mut edits = Vec::new();
    let mut start = 0;
    for matched in re!(r"\b([A-Za-z_]\w*)\s*\(").captures_iter(&code) {
        let alias = matched.get(1).unwrap();
        let Some((path_at, path)) = extract_path_before(&code, alias.end()) else {
            continue;
        };
        if code[..path_at].trim_end().ends_with('.') || defines(&code, path_at) {
            continue;
        }
        let resolved = imports.resolve_value(path_at, path);
        let (range, name) = if resolved
            .strip_suffix("::now")
            .is_some_and(|ty| ty.rsplit("::").next() == Some("SystemTime"))
            && let Some(separator) = code[..alias.start()].trim_end().strip_suffix("::")
            && let Some((type_at, ty)) = extract_path_before(&code, separator.len())
        {
            let end = type_at + ty.len();
            let last = ty.rsplit("::").next().unwrap_or(ty).trim();
            (end - last.len()..end, "SystemTime")
        } else {
            (
                alias.range(),
                resolved.rsplit("::").next().unwrap_or(&resolved),
            )
        };
        if name == &code[range.clone()] || !WAIT_NAMES.contains(&name) {
            continue;
        }
        normalized.push_str(&code[start..range.start]);
        let begin = normalized.len();
        normalized.push_str(name);
        start = range.end;
        edits.push(AliasEdit {
            begin,
            end: normalized.len(),
            original: range,
        });
    }
    normalized.push_str(&code[start..]);
    (normalized, edits)
}

struct AliasEdit {
    begin: usize,
    end: usize,
    original: std::ops::Range<usize>,
}

fn original_offset(edits: &[AliasEdit], offset: usize) -> usize {
    let index = edits.partition_point(|edit| edit.begin <= offset);
    let Some(edit) = index.checked_sub(1).map(|index| &edits[index]) else {
        return offset;
    };
    if offset < edit.end {
        return edit.original.start;
    }
    edit.original.end + (offset - edit.end)
}

/// The offsets of the body braces of the block whose keyword ends at `start`.
fn block_body(code: &str, start: usize) -> Option<Span> {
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
                // A brace before `in` or an operator closes a pattern or an
                // `unsafe` block of the condition, not the body.
                if !re!(r"\bunsafe$").is_match(code[..i].trim_end())
                    && !re!(r"^(?:=(?:[^>]|$)|!=|&&|\|\||in\b)")
                        .is_match(&code[skip_space(code, end + 1)..])
                {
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

/// A condition that reads a clock or a state which changes on its own.
fn probes_state(condition: &str) -> bool {
    re!(
        r"\b(?:Instant|SystemTime)\s*::\s*now\b|\.\s*(?:elapsed|exists|try_exists|is_file|is_dir|try_wait|is_finished|load|try_lock)\s*\(|\bTcpStream\s*::\s*connect\b|\bfs\s*::\s*(?:read|read_to_string|read_dir|metadata)\s*\("
    )
    .is_match(condition)
}

fn braces_open(code: &str) -> usize {
    code.matches('{')
        .count()
        .saturating_sub(code.matches('}').count())
}

/// Whether the wait at `at`, in the `if` condition of the statement at `start`, is
/// skipped only as the loop ends: its block leaves by a `break` or `return`
/// statement of its own, every `||` before the wait joins whole operands of the
/// condition, and no `&&` follows the last.
fn skipped_only_on_exit(block: &str, start: usize, at: usize) -> bool {
    let Some(keyword) = re!(r"^\s*if\b").find(&block[start..at]) else {
        return false;
    };
    let condition = &block[start + keyword.end()..at];
    let mut operand = None;
    for (offset, or) in condition.match_indices("||") {
        let before = &condition[..offset];
        // Inside parentheses the `||` may be negated or joined to a `&&`.
        if before.matches('(').count() != before.matches(')').count() {
            return false;
        }
        operand = Some(offset + or.len());
    }
    operand.is_some_and(|operand| !condition[operand..].contains("&&"))
        && block_body(block, start + keyword.end()).is_some_and(|(open, end)| {
            let taken = &block[open..end];
            !re!(r"\bcontinue\b").is_match(taken)
                && re!(r"\b(?:break|return)\b").find_iter(taken).any(|exit| {
                    // Inside an expression, as in `flag && break`, it may not run.
                    let before = &taken[..exit.start()];
                    braces_open(before) == 1 && before.trim_end().ends_with(['{', ';', '}'])
                })
        })
}

/// Whether each retry waits for an event: a blocking or awaited receive in the
/// loop's condition or directly in its body, which no path to the next pass skips.
/// A wait in a branch or a nested block, after `else` or `continue`, short-circuited
/// on the way to another pass, and any other await, leave the loop spinning.
fn event_gated(header: &str, block: &str) -> Result<bool> {
    let wait = re!(
        r"\.\s*(?:recv|wait|wait_while)\s*\(|\.\s*(?:notified|changed|next|next_line|next_message|accept|join_next|wait_for|acquire|acquire_owned)\s*\([^;{}]*\)\s*\.\s*await\b|\.\s*(?:read|read_exact|read_buf|read_line)\s*\(\s*&mut\b[^;{}]*\)\s*\.\s*await\b"
    );
    // A false `&&` ends the loop, so in the condition only `||` skips a wait.
    let tested = |at: usize| braces_open(&header[..at]) == 0 && !header[..at].contains("||");
    let direct = |at: usize| {
        let before = &block[..at];
        let start = before.rfind([';', '{', '}']).map_or(0, |end| end + 1);
        let statement = &before[start..];
        braces_open(before) == 1
            && !re!(r"\belse\b").is_match(statement)
            && !re!(r"\bcontinue\b").is_match(before)
            && (!re!(r"\|\||&&").is_match(statement) || skipped_only_on_exit(block, start, at))
    };
    if wait.find_iter(header).any(|found| tested(found.start()))
        || wait.find_iter(block).any(|found| direct(found.start()))
    {
        return Ok(true);
    }
    // A notification made first, so that no signal is lost, and awaited later.
    for made in re!(r"\blet\s+(?:mut\s+)?(\w+)\s*=[^;{}]*\.\s*(?:notified|changed)\s*\(\s*\)\s*;")
        .captures_iter(block)
    {
        let awaited = Regex::new(&format!(r"\b{}\s*\.\s*await\b", &made[1]))?;
        if awaited.find_iter(block).any(|found| direct(found.start())) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the loop, its keyword and header given, re-checks a state until it holds.
fn rechecks(code: &str, keyword: &str, header: &str, body: Span) -> Result<bool> {
    let block = &code[body.0..=body.1];
    if keyword == "while"
        && re!(r"\b(?:Instant|SystemTime)\s*::\s*now\b|\.\s*elapsed\s*\(").is_match(header)
    {
        return Ok(true);
    }
    // Such a loop re-checks only when the event arrives.
    if event_gated(header, block)? {
        return Ok(false);
    }
    if keyword == "while" {
        // `while let` drains a queue or a lock guard; only some probes make it a poll.
        let polls = if header.trim_start().starts_with("let ") {
            re!(r"\.\s*(?:try_wait|try_lock)\s*\(|\bTcpStream\s*::\s*connect\b").is_match(header)
        } else {
            probes_state(header) || re!(r"\.\s*lock\s*\(").is_match(header)
        };
        if polls {
            return Ok(true);
        }
    }
    Ok(re!(r"\b(?:if|match)\b").find_iter(block).any(|exit| {
        let condition = body.0 + exit.end();
        block_body(code, condition).is_some_and(|(open, end)| {
            probes_state(&code[condition..open])
                && re!(r"\b(?:break|return)\b").is_match(&code[open..end])
        })
    }))
}

/// Whether a `for` retries: it discards its item or walks a range. One that walks
/// a written list to the end is a set of cases.
fn retries(header: &str, separator: regex::Match<'_>, block: &str) -> bool {
    let iterated = header[separator.end()..].trim_start();
    // `[x; n]` repeats; `[a, b]` lists.
    if re!(r"^(?:&\s*|vec\s*!\s*)?\[[^;]*\]").is_match(iterated)
        && !re!(r"\b(?:break|return)\b").is_match(block)
    {
        return false;
    }
    header.trim_start().starts_with('_') || iterated.contains("..")
}

/// Loops that retry: by waiting (sleep, yield or tick) or by re-checking a state.
/// A `for` over listed cases is not one. A wait counts for its innermost retry loop.
fn polling_loops(code: &str) -> Result<Vec<usize>> {
    let mut loops = Vec::new();
    let mut polling = BTreeSet::new();
    for keyword in re!(r"\b(?:loop|while|for)\b").find_iter(code) {
        let Some(body) = block_body(code, keyword.end()) else {
            continue;
        };
        let header = &code[keyword.end()..body.0];
        if keyword.as_str() == "for" {
            // `impl Trait for Type` and `for<'a>` have no `in`.
            let Some(separator) = re!(r"\bin\b").find(header) else {
                continue;
            };
            if !retries(header, separator, &code[body.0..=body.1]) {
                continue;
            }
        }
        if rechecks(code, keyword.as_str(), header, body)? {
            polling.insert(keyword.start());
        }
        loops.push((keyword.start(), body.1));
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
    Ok(polling.into_iter().collect())
}

fn defines(code: &str, name_at: usize) -> bool {
    re!(r"\bfn$").is_match(code[..name_at].trim_end())
}

/// Offsets of child processes that only sleep: a `sleep` command in a script
/// literal, or the program itself.
fn child_sleeps(text: &str, code: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for (at, literal) in string_literals(text) {
        if re!(r"\bCommand\s*::\s*new\s*\($").is_match(code[..at].trim_end())
            && re!(r"^(?:(?:/usr)?/bin/)?sleep$").is_match(&literal)
        {
            found.push(at);
        }
        for word in re!(r"\bsleep[ \t]+").find_iter(&literal) {
            // A command starts the script or a line, or follows an operator or a
            // keyword, possibly after assignments and a wrapper such as `env`; or it
            // is named by its path. Prose does none of these.
            let command = re!(
                r#"(?:(?:(?m:^)|[;&|({)`]|(?:=|-c|\btrap)\s*["']|\b(?:do|then|else|while|until|if)\b)[ \t]*(?:\w+=(?:"[^"\n]*"|'[^'\n]*'|[^\s;&|"']*)[ \t]+)*(?:(?:(?:/usr)?/bin/)?\b(?:env|command|builtin|exec|nohup|setsid|nice|sudo|time|timeout|stdbuf)(?:[ \t]+(?:-\S+|\w+=\S*|\d[\d.]*[smhd]?))*[ \t]+)*(?:(?:/usr)?/bin/)?|(?:/usr)?/bin/)\z"#
            )
            .is_match(&literal[..word.start()]);
            let duration = re!(
                r#"^["']?(?:\.?\d[\d.]*[smhd]?|\$\{?\w+\}?|\{[^}]*\}|infinity)["']?[ \t]*(?:[;&|)}<>'"`\n#]|[0-9]>|$)"#
            )
            .is_match(&literal[word.end()..]);
            if command && duration {
                found.push(at);
            }
        }
    }
    found
}

/// Offsets of comparisons against a clock: a deadline or an elapsed-time check.
fn clock_checks(code: &str) -> BTreeSet<usize> {
    let after =
        re!(r"(?:\.\s*elapsed|\bInstant\s*::\s*now)\s*\(\s*\)(?:\s*\.\s*\w+\s*\(\s*\))*\s*([<>])");
    // `->` and `=>` are not comparisons.
    let before = re!(
        r"(?:^|[^-=<>])([<>])=?\s*(?:[A-Za-z_]\w*\s*(?:::|\.)\s*)*?(?:elapsed|Instant\s*::\s*now)\s*\(\s*\)"
    );
    after
        .captures_iter(code)
        .chain(before.captures_iter(code))
        .filter_map(|m| Some(m.get(1)?.start()))
        .collect()
}

fn line_of(text: &str, offset: usize) -> usize {
    1 + text.as_bytes()[..offset]
        .iter()
        .filter(|&&c| c == b'\n')
        .count()
}

/// The lines that an exception comment leaves out: its own, where code stands beside it,
/// else the next line that holds code.
fn excepted(raw: &str) -> BTreeSet<usize> {
    let (text, code) = strip_comments(raw);
    let code: Vec<&str> = code.lines().collect();
    re!(r"//[ \t]*test-sleeps:[ \t]*exception:[ \t]*\S")
        .find_iter(raw)
        // In a comment, not in a literal.
        .filter(|mark| text.as_bytes()[mark.start()] == b' ')
        .filter_map(|mark| {
            (line_of(raw, mark.start()) - 1..code.len()).find(|&at| !code[at].trim().is_empty())
        })
        .map(|at| at + 1)
        .collect()
}

/// The lines of each file's sites, by kind, in the order of `KINDS`.
type Sites = BTreeMap<String, [Vec<usize>; KINDS.len()]>;

fn sites(files: &BTreeMap<String, String>) -> Result<Sites> {
    let mut found = Sites::new();
    for (path, test) in test_code(files) {
        let raw = &files[&path];
        let (text, code) = strip_comments(&test);
        let child_lines = child_sleeps(&text, &code)
            .into_iter()
            .map(|at| line_of(raw, at));
        let (full_text, full_code) = strip_comments(raw);
        let mut offsets: [BTreeSet<usize>; KINDS.len()] = Default::default();
        if re!(r"\b(?:as|type)\b").is_match(&full_code)
            && WAIT_NAMES.iter().any(|name| full_code.contains(name))
        {
            for (selected, full) in sleep_cfg_views(&path, &code, &full_text, &full_code) {
                let (normalized, edits) = unaliased(selected, &full);
                for (all, view) in offsets.iter_mut().zip(wait_sites(&normalized)?) {
                    all.extend(view.into_iter().map(|at| original_offset(&edits, at)));
                }
            }
        } else {
            offsets = wait_sites(&code)?.map(|sites| sites.into_iter().collect());
        }
        let mut at = offsets.map(|sites| {
            sites
                .into_iter()
                .map(|at| line_of(raw, at))
                .collect::<Vec<_>>()
        });
        at[0].extend(child_lines);
        let excepted = excepted(raw);
        for lines in &mut at {
            lines.retain(|line| !excepted.contains(line));
            lines.sort_unstable();
        }
        if at.iter().any(|lines| !lines.is_empty()) {
            found.insert(path, at);
        }
    }
    Ok(found)
}

fn wait_sites(code: &str) -> Result<[Vec<usize>; KINDS.len()]> {
    // A `.sleep(...)` method belongs to an injected clock or system.
    let sleep = re!(r"\bsleep(?:_until)?\s*\(")
        .find_iter(code)
        .map(|m| m.start())
        .filter(|&at| !defines(code, at) && !code[..at].trim_end().ends_with('.'))
        .collect();
    let mut timeout: Vec<_> =
        re!(r"\b(?:timeout|timeout_at|recv_timeout|wait_timeout|wait_timeout_while)\s*\(")
            .find_iter(code)
            .map(|m| m.start())
            .filter(|&at| !defines(code, at))
            .collect();
    timeout.extend(clock_checks(code));
    // A method or a type's own `interval` is a setting.
    let timer = re!(r"\binterval(?:_at)?\s*\(")
        .find_iter(code)
        .map(|m| m.start())
        .filter(|&at| {
            !defines(code, at) && !re!(r"(?:\.|\b[A-Z]\w*\s*::)$").is_match(code[..at].trim_end())
        })
        .collect();
    Ok([sleep, polling_loops(code)?, timeout, timer])
}

/// The unit or the kit that holds a Rust file.
fn target(path: &str) -> Option<&str> {
    let rest = path.strip_suffix(".rs")?;
    if rest.starts_with("kit/") {
        return Some("kit");
    }
    let unit = rest.strip_prefix("units/")?.split_once('/')?.0;
    Some(&path[.."units/".len() + unit.len()])
}

/// Judge the targets whose Rust the change touches: no kind's count of a target rises
/// above the base's. The finding names each file whose own count rose.
pub fn check(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Vec<Finding>> {
    let touched = diff.touched();
    let targets: BTreeSet<&str> = touched.iter().filter_map(|path| target(path)).collect();
    let mut findings = Vec::new();
    if targets.is_empty() {
        return Ok(findings);
    }
    let paths = |source: &dyn Source| -> Result<Vec<String>> {
        let mut paths = source.paths()?;
        paths.retain(|path| target(path).is_some_and(|t| targets.contains(t)));
        Ok(paths)
    };
    let mut now = BTreeMap::new();
    for path in paths(head)? {
        if let Some(text) = head.read(&path)? {
            now.insert(path, text);
        }
    }
    let mut before = BTreeMap::new();
    for path in paths(base)? {
        // A file that the change leaves alone is the same at the base: not read again.
        let same = (!touched.contains(path.as_str()))
            .then(|| now.get(&path).cloned())
            .flatten();
        let text = match same {
            Some(text) => Some(text),
            None => base.read(&path)?,
        };
        if let Some(text) = text {
            before.insert(path, text);
        }
    }
    let (now, before) = (sites(&now)?, sites(&before)?);
    let total = |sites: &Sites, of: &str, kind: usize| -> usize {
        sites
            .iter()
            .filter(|(path, _)| target(path) == Some(of))
            .map(|(_, lines)| lines[kind].len())
            .sum()
    };
    for &of in &targets {
        for (kind, name) in KINDS.iter().enumerate() {
            let (have, had) = (total(&now, of, kind), total(&before, of, kind));
            if have <= had {
                continue;
            }
            for (path, lines) in now.iter().filter(|(path, _)| target(path) == Some(of)) {
                let old = diff.moved.get(path).unwrap_or(path);
                let was = before.get(old).map_or(0, |lines| lines[kind].len());
                if lines[kind].len() <= was {
                    continue;
                }
                findings.push(
                    Finding::new(
                        RULE,
                        path,
                        format!(
                            "{name}: {} in this file, {was} at the base; {have} in {of}, {had} \
                             at the base. Test code gains none: wait on an event. A hang guard \
                             is marked `// {RULE}: exception: <why>`",
                            lines[kind].len()
                        ),
                    )
                    .at(lines[kind][0]),
                );
            }
        }
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{change, source::Input, source::Mem};

    /// The fixtures are spelt apart, so that this file does not count its own.
    fn spelt(text: &str) -> String {
        text.replace("SLEEP", "sleep")
    }

    fn tree(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), spelt(text)))
            .collect()
    }

    /// Each row as kind, file and count.
    fn counted(files: &[(&str, &str)]) -> Vec<String> {
        sites(&tree(files))
            .unwrap()
            .iter()
            .flat_map(|(path, lines)| {
                KINDS
                    .iter()
                    .zip(lines)
                    .filter(|(_, lines)| !lines.is_empty())
                    .map(move |(kind, lines)| format!("{kind} {path} {}", lines.len()))
            })
            .collect()
    }

    #[test]
    fn integration_wrappers_count_test_helpers_but_not_the_program_under_test() {
        let lib = r#"
pub mod service;
fn run() { SLEEP(tick); }
#[cfg(test)] mod cases;
"#;
        let service = r#"
fn serve() { SLEEP(tick); }
#[test] fn check() { SLEEP(tick); }
"#;
        for wrapper in [
            r#"include!("../src/lib.rs");"#,
            r#"#[path = "../src/service.rs"] mod service;"#,
        ] {
            assert_eq!(
                counted(&[
                    ("units/demo/src/lib.rs", lib),
                    ("units/demo/src/service.rs", service),
                    ("units/demo/src/cases.rs", "fn helper() { SLEEP(tick); }"),
                    ("units/demo/integration/engine.rs", wrapper),
                    (
                        "units/demo/integration/case.rs",
                        "fn case() { SLEEP(tick); }"
                    ),
                ]),
                [
                    "sleep units/demo/integration/case.rs 1",
                    "sleep units/demo/src/cases.rs 1",
                    "sleep units/demo/src/service.rs 1",
                ],
                "{wrapper}"
            );
        }
    }

    #[test]
    fn sleeps_polls_and_timeouts_are_counted_in_test_code_only() {
        let lib = r#"
fn production() { loop { std::thread::SLEEP(tick); } }
#[cfg(test)]
mod cases;
#[cfg(any(test, feature = "test-util"))]
fn helper() { tokio::time::SLEEP(tick); }
#[cfg(feature = "integration")]
fn live() { let _ = timeout(limit, event); }
#[test]
fn bare() { thread::SLEEP(tick); }
"#;
        let all = r#"
mod common;
// SLEEP(tick)
const TEXT: &str = "SLEEP(tick), SLEEP grace";
impl Sys for Fake { fn sleep(&self, d: Duration) {} fn timeout(&self) {} }
fn fake(sys: &Fake) { sys.SLEEP(tick); }
fn polls() {
    for _ in items { loop { tokio::task::yield_now().await; } }
    while !path.exists() {}
    while Instant::now() < end { check(); }
    while let Some(Event { id }) = events.recv().await { handle(id); }
    for Pair { a } in pairs { handle(a); }
    rx.recv_timeout(limit);
    request.timeout(limit);
}
"#;
        let common = r#"
pub fn until() { while !done() { thread::SLEEP(tick); } }
const SCRIPT: &str = "while [ ! -e go ]; do SLEEP 0.1; done; exec SLEEP {}";
fn child() { Command::new("SLEEP"); }
"#;
        // Reached only from test code, so the whole file counts.
        let cases = "fn case() { SLEEP_until(soon); }\n";
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", lib),
                ("units/demo/src/cases.rs", &spelt(cases)),
                ("units/demo/tests/all.rs", all),
                ("units/demo/tests/common/mod.rs", common),
            ]),
            [
                "sleep units/demo/src/cases.rs 1",
                "sleep units/demo/src/lib.rs 2",
                "timeout units/demo/src/lib.rs 1",
                "poll units/demo/tests/all.rs 3",
                "timeout units/demo/tests/all.rs 3",
                "sleep units/demo/tests/common/mod.rs 4",
                "poll units/demo/tests/common/mod.rs 1",
            ]
        );
    }

    #[test]
    fn only_test_code_of_a_target_counts() {
        let waits = "fn main() { thread::SLEEP(tick); }\n";
        let tested =
            "fn main() { SLEEP(tick); }\n#[cfg(test)]\nmod t { fn f() { SLEEP(tick); } }\n";
        assert_eq!(
            counted(&[
                ("units/demo/build.rs", waits),
                ("units/demo/src/bin/tool/main.rs", tested),
                ("kit/src/lib.rs", waits),
                ("kit/src/testing/hub.rs", waits),
                ("kit/tests/a.rs", waits),
            ]),
            [
                "sleep kit/src/testing/hub.rs 1",
                "sleep kit/tests/a.rs 1",
                "sleep units/demo/src/bin/tool/main.rs 1",
            ]
        );
    }

    #[test]
    fn gates_that_need_a_test_build_count_and_others_do_not() {
        let lib = r#"
use tokio::time::{SLEEP as delay, timeout as bounded};
#[cfg(any(all(test, feature = "integration"), feature = "test-util"))]
fn mixed() { delay(tick); }
#[tokio::test(start_paused = true)]
async fn standalone() { bounded(limit, event); delay(tick); sys.delay(tick); }
#[cfg(all(feature = "integration", target_arch = "x86_64"))]
fn live() { delay(tick); }
#[cfg(all(test, not(feature = "integration")))]
fn unit_only() { delay(tick); }
#[cfg(any(feature = "integration", unix))]
fn shipped() { delay(tick); }
#[cfg(not(feature = "test-util"))]
fn production() { delay(tick); }
"#;
        assert_eq!(
            counted(&[("units/demo/src/lib.rs", lib)]),
            [
                "sleep units/demo/src/lib.rs 4",
                "timeout units/demo/src/lib.rs 1",
            ]
        );
    }

    #[test]
    fn state_probe_loops_and_clock_checks_count() {
        let probes = r#"
fn exit() { loop { if path.exists() { break; } } }
fn spin() { while !ready.load(Ordering::Acquire) {} }
fn matched() { loop { match child.try_wait() { Ok(Some(s)) => return s, _ => {} } } }
fn child() { while let Ok(None) = child.try_wait() {} }
fn condition() { while unsafe { libc::kill(pid, 0) } == 0 && !zombie(pid) { thread::SLEEP(tick); } }
fn bounded() { for _ in 0..100 { if flag.load(SeqCst) { break; } } }
fn deadline() {
    assert!(started.elapsed() < Duration::from_secs(25));
    assert!(tokio::time::Instant::now() < end, "late");
    assert!(limit > t.elapsed().as_millis());
    assert!(t.elapsed().as_secs() <= 5);
}
"#;
        // Waits on an event, drains, or walks listed cases: none retries.
        let events = r#"
async fn event() { while !ready.load(SeqCst) { notify.notified().await; } }
fn drain() { while let Some(x) = queue.lock().unwrap().pop() {} while let Ok(x) = rx.try_recv() {} }
async fn cases() { for count in [1, 2] { check(count); tokio::task::yield_now().await; } }
fn each() { for file in files { if !file.exists() { return; } } }
fn arm() { match kind { A => Instant::now(), B => later() }; fn at() -> Instant { Instant::now() } }
"#;
        assert_eq!(
            counted(&[
                ("units/demo/tests/events.rs", events),
                ("units/demo/tests/probes.rs", probes),
            ]),
            [
                "sleep units/demo/tests/probes.rs 1",
                "poll units/demo/tests/probes.rs 6",
                "timeout units/demo/tests/probes.rs 4",
            ]
        );
    }

    #[test]
    fn shell_sleeps_are_commands_after_escapes_are_decoded() {
        let scripts = r##"
const ESCAPED: &str = "#!/bin/sh\nSLEEP 30\n";
const BACKGROUND: &str = "#!/bin/sh\nSLEEP 30 &\necho $!\n";
const CONTINUED: &str = "start; \
    SLEEP 0.1";
const KEYWORDS: &str = r#"while :; do SLEEP .5; done; exec /bin/SLEEP 600 >/dev/null"#;
const PATH: &str = "env -i /usr/bin/SLEEP 1";
const PROSE: &str = "expected SLEEP 2";
const ECHO: &str = "echo SLEEP 2";
const COUNTED: &str = "SLEEP 2, counted 1";
const CMDLINE: &[u8] = b"SLEEP\x0010\0";
"##;
        assert_eq!(
            counted(&[("units/demo/tests/scripts.rs", scripts)]),
            ["sleep units/demo/tests/scripts.rs 6"]
        );
        let wrapped = r##"
const ENV: &str = "env SLEEP 2";
const COMMAND: &str = "command SLEEP 2";
const OPTIONS: &str = "do /usr/bin/env -i A=1 nice -n 5 SLEEP 2; done";
const ASSIGNED: &str = "LC_ALL=C exec SLEEP 2";
const QUOTED: &str = "true; NAME='a b' X= env SLEEP 2";
const ECHO: &str = "echo env SLEEP 2";
const ECHOED: &str = "echo LC_ALL=C exec SLEEP 2";
const PROSE: &str = "the command SLEEP 2";
"##;
        assert_eq!(
            counted(&[("units/demo/tests/scripts.rs", wrapped)]),
            ["sleep units/demo/tests/scripts.rs 5"]
        );
    }

    #[test]
    fn only_an_event_wait_that_gates_the_retry_exempts_a_state_loop() {
        let spins = r#"
async fn ready() { while !path.exists() { std::future::ready(()).await; } }
async fn branch() { while !path.exists() { if first { events.recv().await; } } }
async fn other() { loop { if path.exists() { break; } flush().await; } }
async fn lock() { while !path.exists() { state.read().await; } }
async fn either() { while !path.exists() || rx.recv().await.is_some() {} }
async fn when() { loop { if path.exists() && rx.recv().await.is_none() { break; } } }
async fn negated() { loop { if !(path.exists() || rx.recv().await.is_none()) { break; } } }
async fn grouped() { loop { if first && (path.exists() || rx.recv().await.is_none()) { break; } } }
async fn mixed() { loop { if path.exists() || first && rx.recv().await.is_none() { break; } } }
async fn flagged() { loop { if path.exists() || rx.recv().is_err() { let _ = done.load(SeqCst) && break; } } }
async fn stays() { loop { if done.load(SeqCst) { break; } if path.exists() || rx.recv().await.is_none() { log(); } } }
async fn both() { loop { if path.exists() { break; } let _ = first && rx.recv().await.is_some(); } }
async fn otherwise() { while !path.exists() { if a {} else if rx.recv().await.is_some() {} } }
async fn skipped() { while !path.exists() { if early { continue; } rx.recv().await; } }
"#;
        let gated = r#"
async fn changed() { while !path.exists() { watcher.changed().await; } }
fn blocked() { loop { if path.exists() { break; } events.recv(); } }
async fn first() { while rx.recv().await.is_some() || done() { if path.exists() { break; } } }
async fn and() { while !path.exists() && rx.recv().await.is_some() {} }
async fn unless() { loop { if path.exists() || rx.recv().await.is_none() { break; } } }
async fn logged() { loop { if path.exists() || rx.recv().is_err() { log(); return; } } }
async fn either_done() { loop { if first && path.exists() || rx.recv().await.is_none() { return; } } }
fn condvar() { while !flag.load(SeqCst) { guard = ready.wait(guard).unwrap(); } }
async fn proxy() { loop { let n = socket.read(&mut buffer).await; if stop.load(SeqCst) { break; } } }
async fn armed() { loop { let saw = seen.notified(); tokio::pin!(saw); if flag.load(SeqCst) { break; } saw.await; } }
"#;
        assert_eq!(
            counted(&[
                ("units/demo/tests/gated.rs", gated),
                ("units/demo/tests/spins.rs", spins),
            ]),
            ["poll units/demo/tests/spins.rs 14"]
        );
    }

    #[test]
    fn listed_cases_are_not_retries_however_they_are_bound() {
        let cases = r#"
async fn listed() { for _ in [false, true] { tokio::task::yield_now().await; } }
async fn borrowed() { for _case in &[1, 2] { tokio::task::yield_now().await; } }
"#;
        let retries = r#"
async fn repeated() { for _ in [(); 100] { tokio::task::yield_now().await; } }
async fn until() { for _ in [1, 2] { if done() { break; } tokio::task::yield_now().await; } }
"#;
        assert_eq!(
            counted(&[
                ("units/demo/tests/cases.rs", cases),
                ("units/demo/tests/retries.rs", retries),
            ]),
            ["poll units/demo/tests/retries.rs 2"]
        );
    }

    #[test]
    fn an_exception_comment_leaves_out_the_line_it_marks() {
        let text = r#"
async fn f() {
    // test-sleeps: exception: hang guard
    timeout(limit, event).await;
    timeout(limit, event).await; // test-sleeps: exception: hang guard
    timeout(limit, event).await;
    // test-sleeps: exception: hang guard
    // of the second event

    timeout(limit, event).await;
    // test-sleeps: exception:
    timeout(limit, event).await;
    let a = "// test-sleeps: exception: in a literal";
    timeout(limit, event).await;
}
"#;
        let found = sites(&tree(&[("units/demo/tests/all.rs", text)])).unwrap();
        assert_eq!(found["units/demo/tests/all.rs"][2], [6, 12, 14]);
    }

    #[test]
    fn interval_timers_count_direct_or_renamed() {
        let direct = r#"
use tokio::time::{interval, interval_at};
async fn path() { let mut t = tokio::time::interval(period); t.tick().await; }
async fn bare() { interval(period).tick().await; interval_at(start, period).tick().await; }
async fn looped() { let mut t = time::interval_at(start, period); loop { t.tick().await; } }
// interval(period)
const TEXT: &str = "interval(period)";
"#;
        let renamed = r#"
use tokio::time::{interval as every, interval_at as every_from};
async fn f() { every(period).tick().await; every_from(start, period).tick().await; }
fn other(sys: &Fake) { sys.every(period); }
"#;
        let settings = r#"
impl Config { fn interval(&self) -> Duration { self.interval } }
fn f(config: &Config) { config.interval(); Config::interval(config); builder.interval(period); }
"#;
        let production = "async fn run() { loop { interval(period).tick().await; } }\n";
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", production),
                ("units/demo/tests/direct.rs", direct),
                ("units/demo/tests/renamed.rs", renamed),
                ("units/demo/tests/settings.rs", settings),
            ]),
            [
                "poll units/demo/tests/direct.rs 1",
                "timer units/demo/tests/direct.rs 4",
                "timer units/demo/tests/renamed.rs 2",
            ]
        );
    }

    #[test]
    fn system_time_loops_are_polls() {
        let loops = r#"
use std::time::SystemTime as Wall;
fn header() { while SystemTime::now() < end { check(); } }
fn exit() { loop { if std::time::SystemTime::now() >= end { break; } } }
fn since() { while SystemTime::now().duration_since(start).unwrap() < limit {} }
fn renamed() { while Wall::now() < end { check(); } }
"#;
        // A time stamp waits for nothing.
        let stamps = r#"
fn stamp() { let at = SystemTime::now(); record(at); }
fn each() { for file in files { touch(file, SystemTime::now()); } }
"#;
        assert_eq!(
            counted(&[
                ("units/demo/tests/loops.rs", loops),
                ("units/demo/tests/stamps.rs", stamps),
            ]),
            ["poll units/demo/tests/loops.rs 4"]
        );
    }

    #[test]
    fn timers_and_system_time_loops_keep_the_exception_and_the_base() {
        let at = "units/demo/tests/all.rs";
        let timer = "async fn t() { interval(period).tick().await; }\n";
        let wall = "fn w() { while SystemTime::now() < end {} }\n";
        for (kind, one) in [("timer", timer), ("poll", wall)] {
            let two = one.repeat(2);
            assert_eq!(judged(&[(at, one)], &[(at, one)]), []);
            assert_eq!(judged(&[(at, &two)], &[(at, one)]), []);
            let found = judged(&[(at, one)], &[(at, &two)]);
            assert_eq!(found.len(), 1, "{found:?}");
            let rise = format!("{kind}: 2 in this file, 1 at the base");
            assert!(found[0].2.starts_with(&rise), "{}", found[0].2);
            let marked = format!("{one}// test-sleeps: exception: a fixture\n{one}");
            assert_eq!(judged(&[(at, one)], &[(at, &marked)]), []);
        }
    }

    /// The `test-sleeps` findings of `change` from `base` to `head`, as file, line, message.
    fn judged(base: &[(&str, &str)], head: &[(&str, &str)]) -> Vec<(String, usize, String)> {
        let input = Input {
            head: Box::new(Mem(tree(head))),
            base: Some(Box::new(Mem(tree(base)))),
            git: None,
        };
        change::check(&input)
            .unwrap()
            .findings()
            .iter()
            .filter(|f| f.rule == RULE)
            .map(|f| (f.file.clone(), f.line.unwrap(), f.message.clone()))
            .collect()
    }

    #[test]
    fn sibling_test_modules_can_rename_different_waits_the_same_way() {
        let at = "units/demo/src/lib.rs";
        let with_sleep = r#"#[cfg(test)]
mod sleeping {
    use std::thread::SLEEP as wait;
    #[test]
    fn check() { wait(Duration::ZERO); }
}
"#;
        let with_timeout = r#"#[cfg(test)]
mod timing {
    use tokio::time::timeout as wait;
    #[tokio::test]
    async fn check() { wait(Duration::ZERO, std::future::ready(())).await.unwrap(); }
}
"#;
        for (head, line) in [
            (format!("{with_sleep}{with_timeout}"), 11),
            (format!("{with_timeout}{with_sleep}"), 5),
        ] {
            let found = judged(&[(at, with_sleep)], &[(at, &head)]);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!((found[0].0.as_str(), found[0].1), (at, line));
            assert!(
                found[0]
                    .2
                    .starts_with("timeout: 1 in this file, 0 at the base")
            );
        }
    }

    #[test]
    fn renamed_waits_use_the_nearest_scope_and_allow_explicit_parent_paths() {
        let cases = r#"
use std::thread::SLEEP as wait;
fn outer() {
    use tokio::time::timeout as wait;
    wait(limit, event);
    self::wait(tick);
}
mod child {
    fn run() { super::wait(tick); }
    fn glob() { use super::*; wait(tick); }
}
"#;
        assert_eq!(
            counted(&[("units/demo/tests/all.rs", cases)]),
            [
                "sleep units/demo/tests/all.rs 3",
                "timeout units/demo/tests/all.rs 1",
            ]
        );
    }

    #[test]
    fn qualified_waits_resolve_in_the_named_module() {
        let path = "units/demo/src/lib.rs";
        let imports = r#"
use std::thread::SLEEP as wait;
mod helpers { pub(super) use std::thread::SLEEP as wait; }
mod unrelated { pub(super) use std::mem::drop as wait; }
"#;
        for (call, count) in [
            ("crate::wait", 1),
            ("helpers::wait", 1),
            ("unrelated::wait", 0),
        ] {
            let before = format!("{imports}#[test]\nfn check() {{}}\n");
            let after = format!("{imports}#[test]\nfn check() {{\n    {call}(tick);\n}}\n");
            assert_eq!(
                judged(&[(path, &before)], &[(path, &after)]).len(),
                count,
                "{call}"
            );
        }
    }

    #[test]
    fn a_chained_alias_does_not_depend_on_a_sibling_import() {
        let path = "units/demo/src/lib.rs";
        let base = r#"
use std::thread::SLEEP as delay;
#[cfg(test)]
mod child {
    use super::delay as wait;
    #[test]
    fn check() { wait(tick); }
}
"#;
        let head =
            format!("{base}#[cfg(test)] mod sibling {{ use tokio::time::timeout as wait; }}");
        for text in [base, &head] {
            assert_eq!(counted(&[(path, text)]), ["sleep units/demo/src/lib.rs 1"]);
        }
        assert_eq!(judged(&[(path, base)], &[(path, &head)]), []);
    }

    #[test]
    fn wait_imports_are_resolved_with_the_active_cfg() {
        let path = "units/demo/src/lib.rs";
        let unit = "#[cfg(test)] use std::thread::SLEEP as wait;\n";
        let production = "#[cfg(not(test))] use std::mem::drop as wait;\n";
        for imports in [format!("{unit}{production}"), format!("{production}{unit}")] {
            let before = format!("{imports}#[test]\nfn check() {{}}\n");
            let after = format!("{imports}#[test]\nfn check() {{\n    wait(tick);\n}}\n");
            let found = judged(&[(path, &before)], &[(path, &after)]);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!((found[0].0.as_str(), found[0].1), (path, 5));
            assert!(
                found[0]
                    .2
                    .starts_with("sleep: 1 in this file, 0 at the base")
            );
        }
    }

    #[test]
    fn compact_and_spaced_grouped_imports_resolve_the_same_way() {
        let path = "units/demo/src/lib.rs";
        for space in ["", " "] {
            let text = format!(
                "use{space}{{std::thread::SLEEP as wait}};\n#[test]\nfn check() {{ wait(tick); }}"
            );
            assert_eq!(counted(&[(path, &text)]), ["sleep units/demo/src/lib.rs 1"]);
        }
    }

    #[test]
    fn kit_support_counts_wait_aliases_in_the_library_build() {
        let at = "kit/src/testing.rs";
        let direct = "#[cfg(not(test))]\npub fn helper() { std::thread::SLEEP(tick); }";
        let renamed = r#"
#[cfg(not(test))] use std::thread::SLEEP as wait;
#[cfg(not(test))] pub fn helper() { wait(tick); }
"#;
        for source in [direct, renamed] {
            assert_eq!(counted(&[(at, source)]), ["sleep kit/src/testing.rs 1"]);
        }
    }

    #[test]
    fn non_test_feature_views_scan_helpers_but_exclude_test_functions() {
        let at = "units/demo/src/lib.rs";
        let imports = r#"
#[cfg(not(test))] use std::thread::SLEEP as wait;
#[cfg(test)] use std::mem::drop as wait;
"#;
        let test = format!(
            "{imports}#[cfg(feature = \"integration\")]\n#[test]\nfn check() {{ wait(tick); }}"
        );
        let helper = format!(
            "{imports}#[cfg(feature = \"integration\")]\npub fn helper() {{ wait(tick); }}"
        );
        assert_eq!(counted(&[(at, &test)]), [] as [&str; 0]);
        assert_eq!(counted(&[(at, &helper)]), ["sleep units/demo/src/lib.rs 1"]);
    }

    #[test]
    fn kit_library_excludes_renamed_tokio_test_functions() {
        let at = "kit/src/testing.rs";
        let imports = r#"
#[cfg(not(test))] use std::thread::SLEEP as wait;
#[cfg(test)] use std::mem::drop as wait;
use tokio::test as check;
"#;
        for attr in ["#[tokio::test]", "#[check]"] {
            let source = format!("{imports}{attr}\nasync fn sample() {{ wait(tick); }}");
            assert!(counted(&[(at, &source)]).is_empty(), "{attr}");
        }
        let helper = format!("{imports}pub fn sample() {{ wait(tick); }}");
        assert_eq!(counted(&[(at, &helper)]), ["sleep kit/src/testing.rs 1"]);
    }

    #[test]
    fn a_module_import_does_not_shadow_a_wait_function() {
        let at = "units/demo/src/lib.rs";
        for module in ["clock", "wait"] {
            let source = format!(
                "use std::thread::SLEEP as wait;\n#[test]\nfn example() {{ use std::time as {module}; wait({module}::Duration::ZERO); }}"
            );
            assert_eq!(
                counted(&[(at, &source)]),
                ["sleep units/demo/src/lib.rs 1"],
                "{module}"
            );
        }
    }

    #[test]
    fn type_only_imports_leave_the_outer_wait_visible() {
        let at = "units/demo/src/lib.rs";
        let actual = [
            ("", "std::time::Duration as wait"),
            ("", "std::fs as wait"),
            ("mod inner { pub type wait = std::time::Duration; }", "inner::wait"),
        ].map(|(module, import)| {
            let source = format!(
                "use std::thread::SLEEP as wait; {module}\n#[test]\nfn example() {{ use {import}; wait(std::time::Duration::ZERO); }}"
            );
            counted(&[(at, &source)])
        });
        assert_eq!(actual, [["sleep units/demo/src/lib.rs 1"]; 3]);
    }

    #[test]
    fn kit_library_recognizes_a_test_macro_sharing_a_value_import() {
        let source = r#"
#[cfg(not(test))] use std::thread::SLEEP as wait;
#[cfg(test)] use std::mem::drop as wait;
use tokio::test as check;
use tokio::time::pause as check;
#[check] async fn sample() { wait(tick); }
"#;
        assert!(counted(&[("kit/src/testing.rs", source)]).is_empty());
    }

    #[test]
    fn local_is_a_valid_wait_alias() {
        let at = "units/demo/src/lib.rs";
        let source = "use std::thread::SLEEP as local;\n#[test]\nfn check() { local(tick); }";
        assert_eq!(counted(&[(at, source)]), ["sleep units/demo/src/lib.rs 1"]);
    }

    #[test]
    fn now_as_a_wait_alias_counts_with_or_without_a_crate_qualifier() {
        let at = "units/demo/src/lib.rs";
        for callee in ["now", "crate::now"] {
            let source = format!(
                "use std::thread::SLEEP as now;\n#[test]\nfn check() {{ {callee}(tick); }}"
            );
            assert_eq!(
                counted(&[(at, &source)]),
                ["sleep units/demo/src/lib.rs 1"],
                "{callee}"
            );
        }
        let clock = "use std::time::SystemTime as Wall;\n#[test]\nfn check() { Wall::now(); SystemTime::now(); }";
        assert!(counted(&[(at, clock)]).is_empty());
    }

    fn calls(n: usize) -> String {
        format!("fn f() {{\n{}}}\n", "    SLEEP(tick);\n".repeat(n))
    }

    #[test]
    fn a_targets_count_never_rises_above_the_bases() {
        let at = "units/demo/tests/all.rs";
        let (one, two) = (calls(1), calls(2));
        assert_eq!(judged(&[(at, &two)], &[(at, &two)]), []);
        assert_eq!(judged(&[(at, &two)], &[(at, &one)]), []);
        let found = judged(&[(at, &one)], &[(at, &two)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[0].1), (at, 2));
        assert!(
            found[0]
                .2
                .starts_with("sleep: 2 in this file, 1 at the base; 2 in units/demo, 1"),
            "{}",
            found[0].2
        );
        // A new file and a new target have no sleep to start with.
        assert_eq!(judged(&[], &[(at, &one)]).len(), 1);
        assert_eq!(judged(&[], &[("kit/tests/a.rs", &one)]).len(), 1);
        // A test that moves between a target's files, renamed or not, adds none.
        let other = "units/demo/tests/other.rs";
        assert_eq!(judged(&[(at, &two)], &[(other, &two)]), []);
        assert_eq!(judged(&[(at, &two)], &[(at, &one), (other, &one)]), []);
        // Another target's fall pays for no rise.
        let far = "units/cap/tests/all.rs";
        let found = judged(&[(at, &two), (far, &one)], &[(at, &one), (far, &two)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, far);
    }

    #[test]
    fn a_file_is_judged_as_test_code_by_what_declares_it() {
        // The module's file is as it was; its parent makes it test code.
        let lib = "units/demo/src/lib.rs";
        let cases = ("units/demo/src/cases.rs", "fn case() { SLEEP(tick); }\n");
        let found = judged(
            &[(lib, "mod cases;\n"), cases],
            &[(lib, "#[cfg(test)]\nmod cases;\n"), cases],
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, cases.0);
    }
}
