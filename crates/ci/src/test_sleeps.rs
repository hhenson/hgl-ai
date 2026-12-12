//! The ratchet on sleeps, polling loops and time-outs in test code, in every tier (hgl-ai#1941).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;
use regex::{Captures, Regex};

use crate::{
    common::{CountCheck, Counts, at, line_of, optional, read, rust_files},
    rust_source::{
        Span, cfg_spans_in, matching_delimiter, retain_spans, rust_construct_end, skip_space,
        string_literals, strip_comments,
    },
    structure::{merge_base, renames},
    test_time::{file_cfg, test_gated, test_modules},
};

const CHECK: CountCheck = CountCheck {
    label: "test-sleeps",
    baseline: "ci/test-sleeps-baseline.tsv",
    kinds: &["sleep", "poll", "timeout"],
};

/// The reason that lets a row stand above the merge base, once, under review.
const EXCEPTION: &str = "exception:";

/// Items of a production file that only tests compile.
fn test_spans(code: &str, text: &str) -> Vec<Span> {
    let mut spans = cfg_spans_in(code, text, test_gated);
    spans.extend(
        re!(r"(?m)^[ \t]*#\s*\[\s*(?:tokio\s*::\s*)?test\b")
            .find_iter(code)
            .filter_map(|attr| {
                let bracket = attr.start() + attr.as_str().find('[')?;
                let end = matching_delimiter(code, bracket, b'[', b']')? + 1;
                Some((attr.start(), rust_construct_end(code, end)?))
            }),
    );
    spans
}

/// Each file with test code, cut to that code. Integration tests, the shared test
/// hub and modules declared by test code count whole.
fn test_code(root: &Path, files: &BTreeSet<String>) -> Result<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    let mut whole = Vec::new();
    for path in files {
        let raw = read(root, path)?;
        let (text, code) = strip_comments(&raw);
        if re!(r"^crates/(?:[^/]+/tests|test-hub/src)/").is_match(path)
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

/// `code` with calls through a renamed import of the file spelt by the original name.
fn unaliased(full: &str, code: String) -> Result<String> {
    let (_, full) = strip_comments(full);
    let mut code = code;
    for import in re!(r"\buse\b[^;]*;").find_iter(&full) {
        for renamed in re!(
            r"\b(sleep|sleep_until|timeout|timeout_at|yield_now|spin_loop|park_timeout)\s+as\s+([A-Za-z_]\w*)"
        )
        .captures_iter(import.as_str())
        {
            if &renamed[2] == "_" {
                continue;
            }
            let call = Regex::new(&format!(r"(^|[^.\w]){}(\s*\()", &renamed[2]))?;
            code = call
                .replace_all(&code, |m: &Captures<'_>| {
                    format!("{}{}{}", &m[1], &renamed[1], &m[2])
                })
                .into_owned();
        }
    }
    Ok(code)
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
        r"\bInstant\s*::\s*now\b|\.\s*(?:elapsed|exists|try_exists|is_file|is_dir|try_wait|is_finished|load|try_lock)\s*\(|\bTcpStream\s*::\s*connect\b|\bfs\s*::\s*(?:read|read_to_string|read_dir|metadata)\s*\("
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
    if keyword == "while" && re!(r"\bInstant\s*::\s*now\b|\.\s*elapsed\s*\(").is_match(header) {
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

fn scan(root: &Path) -> Result<Counts> {
    let mut found = Counts::new();
    for (path, text) in test_code(root, &rust_files(root)?)? {
        let (_, code) = strip_comments(&text);
        // Lines, not offsets: spelling a renamed call out moves offsets only.
        let children: Vec<_> = child_sleeps(&text, &code)
            .into_iter()
            .map(|at| line_of(&text, at))
            .collect();
        let code = unaliased(&read(root, &path)?, code)?;
        let lines = |offsets: Vec<usize>| -> Vec<usize> {
            offsets.into_iter().map(|at| line_of(&code, at)).collect()
        };
        // A `.sleep(...)` method is an injected clock or system, not a sleep.
        let mut sleep = lines(
            re!(r"\bsleep(?:_until)?\s*\(")
                .find_iter(&code)
                .map(|m| m.start())
                .filter(|&at| !defines(&code, at) && !code[..at].trim_end().ends_with('.'))
                .collect(),
        );
        sleep.extend(children);
        let mut timeout = lines(
            re!(r"\b(?:timeout|timeout_at|recv_timeout|wait_timeout|wait_timeout_while)\s*\(")
                .find_iter(&code)
                .map(|m| m.start())
                .filter(|&at| !defines(&code, at))
                .collect(),
        );
        timeout.extend(lines(clock_checks(&code).into_iter().collect()));
        for (kind, at) in [
            ("sleep", sleep),
            ("poll", lines(polling_loops(&code)?)),
            ("timeout", timeout),
        ] {
            if let Some(&first) = at.iter().min() {
                found
                    .entry(path.clone())
                    .or_default()
                    .insert(kind, (at.len(), first));
            }
        }
    }
    Ok(found)
}

type Rows = BTreeMap<(String, String), (usize, String)>;

/// The rows of a baseline; `CountCheck` reports a malformed one.
fn rows(text: &str) -> Rows {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let key = (fields.next()?.to_owned(), fields.next()?.to_owned());
            let count = fields.next()?.parse().ok()?;
            Some((key, (count, fields.next()?.to_owned())))
        })
        .collect()
}

/// The explanation of an `exception:` reason, with spacing and case ignored.
fn exception(reason: &str) -> Option<String> {
    let explained: String = reason
        .trim()
        .strip_prefix(EXCEPTION)?
        .split_whitespace()
        .collect::<String>()
        .to_lowercase();
    (!explained.is_empty()).then_some(explained)
}

/// A baseline row edited upwards passes the count check, so rows are also held to
/// the merge base.
fn against_merge_base(root: &Path, reference: Option<&str>) -> Result<Vec<String>> {
    let (commit, reference) = merge_base(root, reference.filter(|r| !r.is_empty()))?;
    let Some(before) = at(root, &commit, CHECK.baseline)? else {
        if at(root, &reference, CHECK.baseline)?.is_some() {
            return Ok(vec![format!(
                "{}: the merge base predates the ratchet but {reference} has it; update the branch onto {reference}",
                CHECK.baseline
            )]);
        }
        println!(
            "{}: none at the merge base: judged against the one carried",
            CHECK.baseline
        );
        return Ok(Vec::new());
    };
    let before = rows(&before);
    let moved = renames(root, &commit)?.moved;
    let mut errors = Vec::new();
    for ((kind, path), (count, reason)) in rows(&optional(root, CHECK.baseline)?) {
        let was = before.get(&(kind.clone(), path.clone())).or_else(|| {
            moved
                .get(&path)
                .and_then(|old| before.get(&(kind.clone(), old.clone())))
        });
        let limit = was.map_or(0, |row| row.0);
        let excepted = exception(&reason)
            .is_some_and(|new| was.is_none_or(|row| exception(&row.1) != Some(new)));
        if count > limit && !excepted {
            errors.push(format!(
                "{path}: {kind} {count} rises above {limit} at the merge base; a count never rises unless its row has a new `{EXCEPTION} <why>` reason"
            ));
        }
    }
    Ok(errors)
}

pub(crate) fn run(root: &Path, reference: Option<&str>, print: bool) -> Result<u8> {
    CHECK.run_judged(
        root,
        print,
        || scan(root),
        || against_merge_base(root, reference),
    )
}
