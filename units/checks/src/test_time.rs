//! The `test-time` rule of `change` (hgl-ai#5409, hgl-ai#2389, hgl-ai#1941): the unit-tier
//! test code of a unit and of the kit gains no wall-clock read, child process spawn or real
//! hub start (`AGENTS.md`, hgl-ai#305). Adapted from v2's `crates/ci/src/test_time.rs` to
//! v3's `--base` comparison per target (`units/<unit>` or `kit`) with no baseline file.
//!
//! Integration-tier test code (items or files gated by inactive `#[cfg(...)]` / `#![cfg(...)]`
//! predicates under default features, and `Cargo.toml` `[[test]]` entries whose
//! `required-features` are not enabled by default) is excluded. An approved exception is
//! marked `// test-time: exception: <why>` on its line or above it.

pub mod paused;

pub use crate::test_code::imports::Imports;

use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use anyhow::Result;

use crate::{
    diff::Diff,
    finding::Finding,
    rust_source::{line_comments, re, strip_comments},
    source::Source,
    test_code::{
        UnitTestView,
        imports::{extract_path_before, is_ident_continue},
        rust_target, unit_test_code,
    },
};

const RULE: &str = "test-time";
const KINDS: [&str; 3] = ["clock", "process", "hub"];

fn line_of(text: &str, offset: usize) -> usize {
    1 + text.as_bytes()[..offset]
        .iter()
        .filter(|&&c| c == b'\n')
        .count()
}

fn backward_matching(bytes: &[u8], close: usize, open_ch: u8, close_ch: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = close + 1;
    while i > 0 {
        i -= 1;
        if bytes[i] == close_ch {
            depth += 1;
        } else if bytes[i] == open_ch {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn strip_trailing_turbofish(text: &str) -> &str {
    let trimmed = text.trim_end();
    if !trimmed.ends_with('>') {
        return trimmed;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0usize;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'>' => depth += 1,
            b'<' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let before = trimmed[..i].trim_end();
                    return before.strip_suffix("::").map_or(trimmed, str::trim_end);
                }
            }
            _ => {}
        }
    }
    trimmed
}

/// Judges a resolved type path, as `is_hub_options_type` does.
type TypeTest = fn(&str) -> bool;

enum Receiver<'a> {
    Type(usize, &'a str),
    Var(usize, &'a str),
}

/// Walks backward from the end of a receiver expression (just before `.start(` or `;`) to find
/// the root constructor type path or local variable.
fn extract_receiver(code: &str, expr_end: usize) -> Option<Receiver<'_>> {
    let bytes = code.as_bytes();
    let mut end = code[..expr_end].trim_end().len();
    loop {
        if end == 0 {
            return None;
        }
        if bytes[end - 1] == b'?' {
            end = code[..end - 1].trim_end().len();
            continue;
        }
        if bytes[end - 1] == b'}' {
            let open = backward_matching(bytes, end - 1, b'{', b'}')?;
            let (start, path) = extract_path_before(code, open)?;
            return Some(Receiver::Type(start, path));
        }
        if bytes[end - 1] == b')' {
            let open = backward_matching(bytes, end - 1, b'(', b')')?;
            let before = strip_trailing_turbofish(code[..open].trim_end());
            if before.is_empty() || !is_ident_continue(before.as_bytes()[before.len() - 1]) {
                // Grouped expression like `(HubOptions::flags()).start()`.
                end = code[..end - 1].trim_end().len();
                continue;
            }
            let mut name_start = before.len();
            while name_start > 0 && is_ident_continue(bytes[name_start - 1]) {
                name_start -= 1;
            }
            let before_name = code[..name_start].trim_end();
            if let Some(before_dot) = before_name.strip_suffix('.') {
                end = before_dot.trim_end().len();
                continue;
            }
            if let Some(before_sep) = before_name.strip_suffix("::") {
                let (start, path) = extract_path_before(code, before_sep.len())?;
                return Some(Receiver::Type(start, path));
            }
            return None;
        }
        // Use the same Unicode word boundaries as the local binding scanner.
        if let Some(ident) = re!(r"\w+$").find(&code[..end]) {
            let name_start = ident.start();
            let name = ident.as_str();
            let before_name = code[..name_start].trim_end();
            if name == "await"
                && let Some(before_dot) = before_name.strip_suffix('.')
            {
                end = before_dot.trim_end().len();
                continue;
            }
            if before_name.ends_with('.') || before_name.ends_with("::") {
                return None;
            }
            return Some(Receiver::Var(name_start, name));
        }
        return None;
    }
}

fn statement_semi(code: &str, start: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        match byte {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b';' if paren == 0 && bracket == 0 && brace == 0 => return Some(start + offset),
            _ => {}
        }
    }
    None
}

/// Whether `rhs` ends with the call that uses options up: it is then no longer options.
fn ends_with_start_call(rhs: &str) -> bool {
    let mut trimmed = rhs.trim_end();
    loop {
        if let Some(rest) = trimmed.strip_suffix('?') {
            trimmed = rest.trim_end();
            continue;
        }
        if let Some(rest) = trimmed.strip_suffix("await")
            && let Some(before_dot) = rest.trim_end().strip_suffix('.')
        {
            trimmed = before_dot.trim_end();
            continue;
        }
        break;
    }
    if !trimmed.ends_with(')') {
        return false;
    }
    let Some(open) = backward_matching(trimmed.as_bytes(), trimmed.len() - 1, b'(', b')') else {
        return false;
    };
    let before = strip_trailing_turbofish(trimmed[..open].trim_end());
    re!(r"(?:\.|::)\s*(?:start|try_start|connect)$").is_match(before)
}

fn is_fn_body_header(between: &str) -> bool {
    let bytes = between.as_bytes();
    let (mut paren, mut bracket, mut angle) = (0usize, 0usize, 0usize);
    for (i, &byte) in bytes.iter().enumerate() {
        let outer = paren == 0 && bracket == 0 && angle == 0;
        match byte {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' if paren == 0 && bracket == 0 => angle += 1,
            b'>' if paren == 0
                && bracket == 0
                && angle > 0
                && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'-' | b'=')) =>
            {
                angle -= 1;
            }
            b';' | b'{' | b'}' | b'=' | b'|' if outer => return false,
            _ => {}
        }
    }
    paren == 0 && bracket == 0 && angle == 0
}

fn fn_header_paren_open(code: &str, block_open: usize) -> Option<usize> {
    let header = code[..block_open].trim_end();
    let fn_match = re!(r"\bfn\s+[A-Za-z_]\w*").find_iter(header).last()?;
    let after_fn = &code[fn_match.end()..block_open];
    if !is_fn_body_header(after_fn) {
        return None;
    }
    Some(fn_match.end() + after_fn.find('(')?)
}

fn is_fn_body_block(code: &str, block_open: usize) -> bool {
    fn_header_paren_open(code, block_open).is_some()
}

fn closure_param_span(code: &str, block_open: usize) -> Option<(usize, &str)> {
    let header = code[..block_open].trim_end();
    let bytes = header.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let close_bar = if bytes[bytes.len() - 1] == b'|' {
        bytes.len() - 1
    } else {
        let (mut paren, mut bracket, mut angle) = (0usize, 0usize, 0usize);
        let mut found = None;
        let mut i = bytes.len();
        while i > 0 {
            i -= 1;
            let outer = paren == 0 && bracket == 0 && angle == 0;
            match bytes[i] {
                b')' => paren += 1,
                b'(' => paren = paren.saturating_sub(1),
                b']' => bracket += 1,
                b'[' => bracket = bracket.saturating_sub(1),
                b'>' if paren == 0
                    && bracket == 0
                    && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'-' | b'=')) =>
                {
                    angle += 1;
                }
                b'<' if paren == 0 && bracket == 0 => angle = angle.saturating_sub(1),
                b'|' if outer => {
                    found = Some(i);
                    break;
                }
                b';' | b'{' | b'}' | b'=' if outer => return None,
                _ => {}
            }
        }
        let bar = found?;
        if !header[bar + 1..].trim_start().starts_with("->") {
            return None;
        }
        bar
    };
    let (mut paren, mut bracket, mut angle) = (0usize, 0usize, 0usize);
    let mut i = close_bar;
    while i > 0 {
        i -= 1;
        let outer = paren == 0 && bracket == 0 && angle == 0;
        match bytes[i] {
            b')' => paren += 1,
            b'(' => paren = paren.saturating_sub(1),
            b']' => bracket += 1,
            b'[' => bracket = bracket.saturating_sub(1),
            b'>' if paren == 0
                && bracket == 0
                && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'-' | b'=')) =>
            {
                angle += 1;
            }
            b'<' if paren == 0 && bracket == 0 => angle = angle.saturating_sub(1),
            b'|' if outer => return Some((i + 1, &header[i + 1..close_bar])),
            b';' | b'{' | b'}' | b'=' if outer => return None,
            _ => {}
        }
    }
    None
}

fn split_param_type(param: &str) -> (&str, Option<(usize, &str)>) {
    let bytes = param.as_bytes();
    let (mut paren, mut bracket, mut angle) = (0usize, 0usize, 0usize);
    for (i, &byte) in bytes.iter().enumerate() {
        let outer = paren == 0 && bracket == 0 && angle == 0;
        match byte {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' if paren == 0 && bracket == 0 => angle += 1,
            b'>' if paren == 0
                && bracket == 0
                && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'-' | b'=')) =>
            {
                angle = angle.saturating_sub(1);
            }
            b':' if outer
                && bytes.get(i + 1) != Some(&b':')
                && bytes.get(i.wrapping_sub(1)) != Some(&b':') =>
            {
                return (&param[..i], Some((i + 1, &param[i + 1..])));
            }
            _ => {}
        }
    }
    (param, None)
}

fn split_top_level_offsets(text: &str, sep: u8) -> Vec<(usize, &str)> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            b'{' | b'(' | b'[' | b'<' => depth += 1,
            b'}' | b')' | b']' => depth = depth.saturating_sub(1),
            b'>' if !matches!(bytes.get(i.wrapping_sub(1)), Some(b'-' | b'=')) => {
                depth = depth.saturating_sub(1);
            }
            b if b == sep && depth == 0 => {
                parts.push((start, &text[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    if !text[start..].trim().is_empty() {
        parts.push((start, &text[start..]));
    }
    parts
}

/// The type that `ty` borrows, or `ty` itself.
fn referent(ty: &str) -> &str {
    let borrow = re!(r"^\s*(?:&\s*(?:'\w+\s+)?(?:mut\s+)?)*");
    ty[borrow.find(ty).map_or(0, |m| m.end())..].trim_end()
}

/// If `block_open` is a closure body that binds `var` as a parameter, returns `Some(true)`
/// when that parameter has an explicit type that `is_type` accepts, else `Some(false)`.
fn closure_param_is(
    code: &str,
    block_open: usize,
    var: &str,
    imports: &Imports,
    is_type: TypeTest,
) -> Option<bool> {
    let (params_start, params) = closure_param_span(code, block_open)?;
    for (rel, part) in split_top_level_offsets(params, b',') {
        let (pat, ty) = split_param_type(part);
        let binds = re!(r"\b([A-Za-z_]\w*)\b")
            .captures_iter(pat)
            .any(|cap| &cap[1] == var);
        if !binds {
            continue;
        }
        let is_wanted = ty.is_some_and(|(ty_rel, ty_str)| {
            let trimmed = referent(ty_str);
            let ty_pos = params_start + rel + ty_rel;
            !trimmed.is_empty() && is_type(&imports.resolve_type_name(ty_pos, trimmed))
        });
        return Some(is_wanted);
    }
    None
}

fn fn_param_is(
    code: &str,
    block_open: usize,
    var: &str,
    imports: &Imports,
    is_type: TypeTest,
) -> bool {
    let Some(open) = fn_header_paren_open(code, block_open) else {
        return false;
    };
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    let mut close = None;
    for (i, &byte) in bytes[open..block_open].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return false;
    };
    let params = &code[open + 1..close];
    let pat = re!(
        r"\b(?:mut\s+)?([A-Za-z_]\w*)\s*:\s*(?:&\s*(?:'\w+\s+)?(?:mut\s+)?)*([A-Za-z_:][\w:\s]*)"
    );
    for cap in pat.captures_iter(params) {
        if &cap[1] == var
            && let Some(m) = cap.get(2)
            && is_type(&imports.resolve_type_name(open + 1 + m.start(), m.as_str()))
        {
            return true;
        }
    }
    false
}

fn last_let_in_block(
    code: &str,
    block_idx: usize,
    pos: usize,
    var: &str,
    imports: &Imports,
) -> Option<(usize, usize, usize)> {
    let block = &imports.blocks[block_idx];
    let body = &code[block.open + 1..pos];
    let mut found = None;
    for cap in re!(r"\blet\s+(?:mut\s+)?([A-Za-z_]\w*)\b").captures_iter(body) {
        if &cap[1] != var {
            continue;
        }
        let whole = cap.get(0).unwrap();
        let abs = block.open + 1 + whole.start();
        let after = block.open + 1 + whole.end();
        if imports.immediate_scope(abs) == Some(block_idx)
            && let Some(semi) = statement_semi(code, after)
            && semi < pos
        {
            found = Some((abs, after, semi));
        }
    }
    found
}

fn binding_let_pos(code: &str, pos: usize, var: &str, imports: &Imports) -> Option<usize> {
    for scope in imports.enclosing_scopes(pos) {
        let block_idx = scope?;
        let block = &imports.blocks[block_idx];
        if block.is_mod {
            return None;
        }
        if let Some((let_abs, _, _)) = last_let_in_block(code, block_idx, pos, var, imports) {
            return Some(let_abs);
        }
        if closure_param_is(code, block.open, var, imports, |_| false).is_some() {
            return None;
        }
        if is_fn_body_block(code, block.open) {
            return None;
        }
    }
    None
}

fn rhs_is(
    code: &str,
    rhs: (usize, usize),
    var: &str,
    before_pos: usize,
    imports: &Imports,
    is_type: TypeTest,
    depth: usize,
) -> bool {
    let (rhs_start, semi) = rhs;
    if ends_with_start_call(&code[rhs_start..semi]) {
        return false;
    }
    match extract_receiver(code, semi) {
        Some(Receiver::Type(pos, ty)) => is_type(&imports.resolve_type_name(pos, ty)),
        Some(Receiver::Var(pos, other)) => {
            let next_pos = if other == var { before_pos } else { pos };
            var_is(code, next_pos, other, imports, is_type, depth + 1)
        }
        None => false,
    }
}

fn var_is(
    code: &str,
    var_pos: usize,
    var: &str,
    imports: &Imports,
    is_type: TypeTest,
    depth: usize,
) -> bool {
    if depth >= 4 {
        return false;
    }
    for scope in imports.enclosing_scopes(var_pos) {
        let Some(block_idx) = scope else {
            break;
        };
        let block = &imports.blocks[block_idx];
        if block.is_mod {
            break;
        }
        if let Some((let_abs, after_name, semi)) =
            last_let_in_block(code, block_idx, var_pos, var, imports)
        {
            let rest = &code[after_name..semi];
            let (ann, rhs_rel) = match rest.find('=') {
                Some(eq) => (&rest[..eq], Some(after_name + eq + 1)),
                None => (rest, None),
            };
            if let Some(colon) = ann.find(':') {
                let ty = referent(&ann[colon + 1..]);
                let ty_pos = after_name + colon + 1;
                if !ty.is_empty() && is_type(&imports.resolve_type_name(ty_pos, ty)) {
                    return true;
                }
            }
            if let Some(rhs_start) = rhs_rel
                && rhs_is(
                    code,
                    (rhs_start, semi),
                    var,
                    let_abs,
                    imports,
                    is_type,
                    depth,
                )
            {
                return true;
            }
            let assign_slice = &code[semi + 1..var_pos];
            for cap in re!(r"\b([A-Za-z_]\w*)\s*=").captures_iter(assign_slice) {
                if &cap[1] != var {
                    continue;
                }
                let whole = cap.get(0).unwrap();
                let abs_var = semi + 1 + whole.start();
                let eq_end = semi + 1 + whole.end();
                if matches!(code.as_bytes().get(eq_end), Some(b'=' | b'>')) {
                    continue;
                }
                let before = code[..abs_var].trim_end();
                if before.ends_with(['.', ':', '=', '!', '<', '>'])
                    || re!(r"\b(?:let|mut)$").is_match(before)
                {
                    continue;
                }
                if binding_let_pos(code, abs_var, var, imports) != Some(let_abs) {
                    continue;
                }
                let Some(assign_semi) = statement_semi(code, eq_end) else {
                    continue;
                };
                if assign_semi >= var_pos {
                    continue;
                }
                let rhs = (eq_end, assign_semi);
                if rhs_is(code, rhs, var, abs_var, imports, is_type, depth) {
                    return true;
                }
            }
            return false;
        }
        if let Some(is_wanted) = closure_param_is(code, block.open, var, imports, is_type) {
            return is_wanted;
        }
        if fn_param_is(code, block.open, var, imports, is_type) {
            return true;
        }
        if is_fn_body_block(code, block.open) {
            return false;
        }
    }
    false
}

fn is_wall_clock(resolved: &str) -> bool {
    resolved == "SystemTime"
        || resolved.ends_with("::SystemTime")
        || resolved == "Instant"
        || resolved == "std::time::Instant"
}

fn is_process_spawn(resolved: &str) -> bool {
    matches!(
        resolved,
        "Command" | "process::Command" | "std::process::Command" | "tokio::process::Command"
    )
}

fn is_real_hub_type(resolved: &str) -> bool {
    let last = resolved.rsplit("::").next().unwrap_or(resolved);
    matches!(last, "TestHub" | "HubOptions" | "LaidOut")
}

fn is_hub_options_type(resolved: &str) -> bool {
    resolved.rsplit("::").next() == Some("HubOptions")
}

fn is_connect_options_type(resolved: &str) -> bool {
    resolved == "async_nats::ConnectOptions"
}

/// Keep receiver and import offsets relative to the file even for a single test body.
fn hub_starts<'a>(
    code: &'a str,
    imports: &'a Imports,
    range: std::ops::Range<usize>,
) -> impl Iterator<Item = usize> + 'a {
    let base = range.start;
    re!(r"(?:::|\.)\s*(?:start|try_start)\s*\(")
        .find_iter(&code[range])
        .filter_map(move |call| {
            let at = base + call.start();
            if call.as_str().starts_with("::") {
                let (start, ty) = extract_path_before(code, at)?;
                return is_real_hub_type(&imports.resolve_type_name(start, ty)).then_some(start);
            }
            let is_hub = match extract_receiver(code, at)? {
                Receiver::Type(pos, ty) => is_hub_options_type(&imports.resolve_type_name(pos, ty)),
                Receiver::Var(pos, var) => var_is(code, pos, var, imports, is_hub_options_type, 0),
            };
            is_hub.then_some(at)
        })
}

/// The lines that a line-comment exception leaves out: its own, where code stands beside it,
/// else the next line that holds code. Block comments and string literals never match.
fn excepted(raw: &str) -> BTreeSet<usize> {
    let (_, code) = strip_comments(raw);
    let code: Vec<&str> = code.lines().collect();
    let pat = re!(r"^//[ \t]*test-time:[ \t]*exception:[ \t]*\S");
    line_comments(raw)
        .into_iter()
        .filter(|(_, comment)| pat.is_match(comment))
        .filter_map(|(start, _)| {
            (line_of(raw, start) - 1..code.len()).find(|&at| !code[at].trim().is_empty())
        })
        .map(|at| at + 1)
        .collect()
}

/// The lines of each file's sites, by kind, in the order of `KINDS`.
type Sites = BTreeMap<String, [Vec<usize>; KINDS.len()]>;
type Tree = BTreeMap<String, String>;

fn view_imports<'a>(
    views: &[UnitTestView],
    cache: &'a [OnceCell<Rc<Imports>>],
    index: usize,
) -> &'a Rc<Imports> {
    cache[index].get_or_init(|| {
        let view = &views[index];
        let (_, full_code) = strip_comments(&view.active_full);
        let mut imports = Imports::parse(&full_code);
        imports.parent = view
            .parent
            .map(|(parent, offset)| (Rc::clone(view_imports(views, cache, parent)), offset));
        Rc::new(imports)
    })
}
fn sites(files: &Tree, manifests: &Tree) -> Sites {
    scan(files, manifests, false)
}

// Trace a request builder back through method calls and local bindings.
// A channel's send or a map's get alone says nothing about the network.
fn http_request(code: &str, mut end: usize, imports: &Imports) -> bool {
    loop {
        match extract_receiver(code, end) {
            Some(Receiver::Type(pos, ty)) => {
                return matches!(
                    imports.resolve(pos, ty).as_str(),
                    "reqwest::Client" | "reqwest::blocking::Client" | "ureq::Agent"
                );
            }
            Some(Receiver::Var(pos, name)) => {
                let Some(semi) = binding_let_pos(code, pos, name, imports)
                    .and_then(|start| statement_semi(code, start))
                    .filter(|&semi| semi < pos)
                else {
                    return false;
                };
                end = semi;
            }
            None => return false,
        }
    }
}

/// The calls of the free functions `paths`, also by an imported or renamed name.
fn function_calls(code: &str, imports: &Imports, paths: &[&str], offsets: &mut BTreeSet<usize>) {
    let mut names: BTreeSet<&str> = paths
        .iter()
        .filter_map(|path| path.rsplit("::").next())
        .collect();
    // `use super::*` also brings in the names that a parent in another file imports.
    let files = std::iter::successors(Some(imports), |file| {
        file.parent.as_ref().map(|(parent, _)| parent.as_ref())
    });
    for file in files {
        names.extend(file.bindings.values().flatten().map(|(_, name)| &**name));
    }
    for call in re!(r"\b([a-zA-Z_]\w*)\s*\(").captures_iter(code) {
        if names.contains(&call[1])
            && let Some((start, path)) = extract_path_before(code, call.get(0).unwrap().end() - 1)
            && !code[..start].trim_end().ends_with('.')
            && paths.contains(&imports.resolve_value(start, path).as_str())
        {
            offsets.insert(start);
        }
    }
}

fn nats_sites(code: &str, imports: &Imports, offsets: &mut BTreeSet<usize>) {
    let functions = ["async_nats::connect", "async_nats::connect_with_options"];
    function_calls(code, imports, &functions, offsets);
    for call in re!(r"(?:::|\.)\s*connect\s*\(").find_iter(code) {
        let at = call.start();
        let receiver = if call.as_str().starts_with("::") {
            extract_path_before(code, at).map(|(pos, ty)| Receiver::Type(pos, ty))
        } else {
            extract_receiver(code, at)
        };
        let connects = match receiver {
            Some(Receiver::Type(pos, ty)) => {
                is_connect_options_type(&imports.resolve_type_name(pos, ty))
            }
            Some(Receiver::Var(pos, var)) => {
                var_is(code, pos, var, imports, is_connect_options_type, 0)
            }
            None => false,
        };
        if connects {
            offsets.insert(at);
        }
    }
}

fn http_sites(code: &str, imports: &Imports, offsets: &mut BTreeSet<usize>) {
    let functions = ["reqwest::get", "reqwest::blocking::get", "ureq::get"];
    function_calls(code, imports, &functions, offsets);
    for m in re!(r"\.\s*(?:send|execute|call)\s*\(").find_iter(code) {
        if http_request(code, m.start(), imports) {
            offsets.insert(m.start());
        }
    }
}

/// Absolute boundary of the change tier. The test-time ratchet's local
/// exceptions apply only to the ratchet, never to this check.
pub(crate) fn integration_sites(files: &Tree, manifests: &Tree) -> BTreeMap<String, Vec<usize>> {
    scan(files, manifests, true)
        .into_iter()
        .filter_map(|(path, [_, mut process, servers])| {
            process.extend(servers);
            process.sort_unstable();
            process.dedup();
            (!process.is_empty()).then_some((path, process))
        })
        .collect()
}

fn scan(files: &Tree, manifests: &Tree, boundary: bool) -> Sites {
    let mut offsets = BTreeMap::<String, [BTreeSet<usize>; KINDS.len()]>::new();
    for views in unit_test_code(files, manifests) {
        let cache = vec![OnceCell::new(); views.len()];
        for (index, view) in views.iter().enumerate() {
            if view.test.trim().is_empty() {
                continue;
            }
            let [clock_offsets, process_offsets, hub_offsets] =
                offsets.entry(view.path.clone()).or_default();
            let (_, code) = strip_comments(&view.test);
            let imports = view_imports(&views, &cache, index);

            if boundary {
                for m in
                    re!(r"::\s*(bind|connect|serve|connect_with_options)\s*\(").find_iter(&code)
                {
                    if let Some((start, path)) = extract_path_before(&code, m.start()) {
                        let resolved = imports.resolve(start, path);
                        let ty = resolved.rsplit("::").next().unwrap_or_default();
                        if matches!(
                            ty,
                            "TcpListener"
                                | "TcpStream"
                                | "UnixListener"
                                | "UnixStream"
                                | "PlayedRelay"
                                | "NatsHub"
                                | "async_nats"
                                | "axum"
                                | "Endpoint"
                        ) || (resolved.is_empty()
                            && matches!(
                                imports.resolve_type_name(start, path).rsplit("::").next(),
                                Some("NatsHub" | "PlayedRelay" | "Endpoint")
                            ))
                        {
                            hub_offsets.insert(start);
                        }
                    }
                }
                nats_sites(&code, imports, hub_offsets);
                http_sites(&code, imports, hub_offsets);
                for m in re!(r"\b(?:nats_server|axum\s*::\s*serve)\s*\(").find_iter(&code) {
                    hub_offsets.insert(m.start());
                }
            }
            for m in re!(r"::\s*now\s*\(").find_iter(&code) {
                if let Some((start, raw_path)) = extract_path_before(&code, m.start())
                    && is_wall_clock(&imports.resolve(start, raw_path))
                {
                    clock_offsets.insert(start);
                }
            }

            for m in re!(r"::\s*new\s*\(").find_iter(&code) {
                if let Some((start, raw_path)) = extract_path_before(&code, m.start())
                    && is_process_spawn(&imports.resolve(start, raw_path))
                {
                    process_offsets.insert(start);
                }
            }

            hub_offsets.extend(hub_starts(&code, imports, 0..code.len()));
        }
    }

    let mut found = Sites::new();
    for (path, offsets) in offsets {
        let raw = &files[&path];
        let lines = |offsets: BTreeSet<usize>| -> Vec<usize> {
            offsets.into_iter().map(|at| line_of(raw, at)).collect()
        };
        let mut at = offsets.map(lines);
        let excepted = if boundary {
            BTreeSet::new()
        } else {
            excepted(raw)
        };
        for lines in &mut at {
            lines.retain(|line| !excepted.contains(line));
            lines.sort_unstable();
        }
        if at.iter().any(|lines| !lines.is_empty()) {
            found.insert(path, at);
        }
    }
    found
}

/// The unit or the kit whose Cargo manifest `path` is.
fn manifest_target(path: &str) -> Option<&str> {
    let rest = path.strip_suffix("/Cargo.toml")?;
    if rest == "kit" {
        return Some("kit");
    }
    let unit = rest.strip_prefix("units/")?;
    (!unit.is_empty() && !unit.contains('/')).then_some(rest)
}

fn target(path: &str) -> Option<&str> {
    rust_target(path).or_else(|| manifest_target(path))
}

/// Judge the targets whose Rust or manifest the change touches: no kind's count of a target
/// rises above the base's. The finding names each file whose own count rose.
pub fn check(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Vec<Finding>> {
    let touched = diff.touched();
    let targets: BTreeSet<&str> = touched.iter().filter_map(|path| target(path)).collect();
    let mut findings = Vec::new();
    if targets.is_empty() {
        return Ok(findings);
    }
    let relevant = |source: &dyn Source| -> Result<Vec<String>> {
        let mut paths = source.paths()?;
        paths.retain(|path| target(path).is_some_and(|t| targets.contains(t)));
        Ok(paths)
    };
    let mut now_files = BTreeMap::new();
    let mut now_manifests = BTreeMap::new();
    for path in relevant(head)? {
        if let Some(text) = head.read(&path)? {
            if let Some(t) = manifest_target(&path) {
                now_manifests.insert(t.to_owned(), text);
            } else {
                now_files.insert(path, text);
            }
        }
    }
    let mut before_files = BTreeMap::new();
    let mut before_manifests = BTreeMap::new();
    for path in relevant(base)? {
        // A file that the change leaves alone is the same at the base: not read again.
        let same = !touched.contains(path.as_str());
        if let Some(t) = manifest_target(&path) {
            let text = if same {
                now_manifests.get(t).cloned()
            } else {
                base.read(&path)?
            };
            if let Some(text) = text {
                before_manifests.insert(t.to_owned(), text);
            }
        } else {
            let text = if same {
                now_files.get(&path).cloned()
            } else {
                base.read(&path)?
            };
            if let Some(text) = text {
                before_files.insert(path, text);
            }
        }
    }
    let (now, before) = (
        sites(&now_files, &now_manifests),
        sites(&before_files, &before_manifests),
    );
    let total = |sites: &Sites, of: &str, kind: usize| -> usize {
        sites
            .iter()
            .filter(|(path, _)| rust_target(path) == Some(of))
            .map(|(_, lines)| lines[kind].len())
            .sum()
    };
    for &of in &targets {
        for (kind, name) in KINDS.iter().enumerate() {
            let (have, had) = (total(&now, of, kind), total(&before, of, kind));
            if have <= had {
                continue;
            }
            for (path, lines) in now.iter().filter(|(p, _)| rust_target(p) == Some(of)) {
                let old = diff
                    .moved
                    .get(path)
                    .filter(|old| rust_target(old) == Some(of))
                    .unwrap_or(path);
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
                             at the base. Unit tests gain no wall clock, child process or real \
                             hub: use paused Tokio time, an injected clock, or the integration \
                             tier. An approved exception is marked `// {RULE}: exception: <why>`",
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

    fn tree(files: &[(&str, &str)]) -> (Tree, Tree) {
        let mut rs = BTreeMap::new();
        let mut manifests = BTreeMap::new();
        for (path, text) in files {
            if let Some(t) = manifest_target(path) {
                manifests.insert(t.to_owned(), (*text).to_owned());
            } else {
                rs.insert((*path).to_owned(), (*text).to_owned());
            }
        }
        (rs, manifests)
    }

    /// Each row as kind, file and count.
    fn counted(files: &[(&str, &str)]) -> Vec<String> {
        let (rs, manifests) = tree(files);
        sites(&rs, &manifests)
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

    /// The `test-time` findings of `change` from `base` to `head`, as file, line, message.
    fn judged(base: &[(&str, &str)], head: &[(&str, &str)]) -> Vec<(String, usize, String)> {
        let input = Input {
            head: Box::new(Mem::new(head.iter().copied())),
            base: Some(Box::new(Mem::new(base.iter().copied()))),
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
    fn test_files_require_active_ancestor_modules() {
        let lib = "units/demo/src/lib.rs";
        let child = "units/demo/src/outer/timing.rs";
        let before = "#[test]\nfn check() {}\n";
        let after = "#[test]\nfn check() {\n    std::time::Instant::now();\n}\n";
        let shared = "mod outer { mod timing; }\n";

        for production in [
            "#[cfg(not(test))]\nmod outer { mod timing; }\n",
            "mod outer { #![cfg(not(test))] mod timing; }\n",
        ] {
            assert_eq!(
                judged(
                    &[(lib, production), (child, before)],
                    &[(lib, production), (child, after)]
                ),
                []
            );
        }
        let found = judged(
            &[(lib, shared), (child, before)],
            &[(lib, shared), (child, after)],
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[0].1), (child, 3));
        assert!(
            found[0]
                .2
                .starts_with("clock: 1 in this file, 0 at the base")
        );
    }

    fn assert_out_of_line_clock_alias(before: &str, after: &str) {
        let lib = "units/demo/src/lib.rs";
        let child = "units/demo/src/tests/timing.rs";
        for (clock, count) in [("std", 1), ("tokio", 0)] {
            let parent = format!(
                "#[cfg(test)] mod tests {{ use {clock}::time::Instant as Wall; mod timing; }}"
            );
            let found = judged(
                &[(lib, &parent), (child, before)],
                &[(lib, &parent), (child, after)],
            );
            assert_eq!(found.len(), count, "{clock}: {found:?}");
            if let [finding] = found.as_slice() {
                assert_eq!((finding.0.as_str(), finding.1), (child, 4));
                assert!(
                    finding
                        .2
                        .starts_with("clock: 1 in this file, 0 at the base")
                );
            }
        }
    }

    #[test]
    fn out_of_line_tests_resolve_imports_through_their_declaring_modules() {
        assert_out_of_line_clock_alias(
            "use super::Wall;\n#[tokio::test(start_paused = true)]\nasync fn check() {}\n",
            "use super::Wall;\n#[tokio::test(start_paused = true)]\nasync fn check() {\n    Wall::now();\n}\n",
        );
    }

    #[test]
    fn a_shared_module_uses_each_parent_scope_and_counts_a_site_once() {
        let lib = r#"
#[cfg(test)]
mod cases {
    use std::time::Instant as Wall;
    mod wall {
        #[path = "../../shared.rs"]
        mod timing;
    }
}
#[cfg(test)]
mod other {
    use tokio::time::Instant as Wall;
    mod paused {
        #[path = "../../shared.rs"]
        mod timing;
    }
}
"#;
        let shared = "use super::super::Wall;\nfn helper() { Wall::now(); }\n";
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", lib),
                ("units/demo/src/shared.rs", shared),
            ]),
            ["clock units/demo/src/shared.rs 1"]
        );
    }

    #[test]
    fn function_local_parent_globs_resolve_imports_in_another_file() {
        assert_out_of_line_clock_alias(
            "#[test]\nfn check() { use super::*; }\n",
            "#[test]\nfn check() {\n    use super::*;\n    Wall::now();\n}\n",
        );
    }

    #[test]
    fn local_type_alias_shadows_a_parent_glob() {
        let parent = (
            "units/demo/src/lib.rs",
            "#[cfg(test)] mod tests { use tokio::time::Instant; mod timing; }",
        );
        let child = "units/demo/src/tests/timing.rs";
        for (local, count) in [("", 0), ("type Instant = std::time::Instant;\n", 1)] {
            let before = format!("use super::*;\n{local}#[test]\nfn check() {{}}\n");
            let after =
                format!("use super::*;\n{local}#[test]\nfn check() {{\n    Instant::now();\n}}\n");
            let found = judged(&[parent, (child, &before)], &[parent, (child, &after)]);
            assert_eq!(found.len(), count, "{found:?}");
            if let [finding] = found.as_slice() {
                assert_eq!((finding.0.as_str(), finding.1), (child, 5));
                assert!(
                    finding
                        .2
                        .starts_with("clock: 1 in this file, 0 at the base")
                );
            }
        }
    }

    #[test]
    fn local_is_a_valid_clock_module_alias() {
        let at = "units/demo/src/lib.rs";
        for (module, wanted) in [
            ("tokio", None),
            ("std", Some("clock units/demo/src/lib.rs 1")),
        ] {
            let source = format!(
                "use {module}::time as local;\n#[test]\nfn check() {{ local::Instant::now(); }}"
            );
            assert_eq!(
                counted(&[(at, &source)]),
                wanted.into_iter().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn clock_module_alias_survives_a_same_named_function() {
        let at = "units/demo/src/lib.rs";
        for name in ["different", "clock"] {
            let source = format!(
                "use std::time as clock;\n#[test]\nfn {name}() {{ clock::Instant::now(); }}"
            );
            assert_eq!(
                counted(&[(at, &source)]),
                ["clock units/demo/src/lib.rs 1"],
                "{name}"
            );
        }
    }

    #[test]
    fn clock_qualifiers_skip_value_only_imports() {
        let at = "units/demo/src/lib.rs";
        let actual = [
            "use std::mem::drop as clock;",
            "mod inner { pub fn clock(_: std::time::Instant) {} } use inner::clock;",
        ].map(|import| {
            let source = format!(
                "use std::time as clock; {import}\n#[test]\nfn check() {{ clock(clock::Instant::now()); }}"
            );
            counted(&[(at, &source)])
        });
        assert_eq!(actual, [["clock units/demo/src/lib.rs 1"]; 2]);
    }

    #[test]
    fn a_clock_without_a_compatible_explicit_import_keeps_its_name() {
        let at = "units/demo/src/lib.rs";
        let source = "use std::time::*; use std::thread::sleep as SystemTime;\n#[test]\nfn check() { SystemTime::now(); }";
        assert_eq!(counted(&[(at, source)]), ["clock units/demo/src/lib.rs 1"]);
    }

    #[test]
    fn local_repo_types_still_trigger_the_integration_boundary() {
        let hub = "kit/src/hub/nats.rs";
        let relay = "kit/src/testing/relay.rs";
        let endpoint = "units/bridge/src/note_send.rs";
        let (files, manifests) = tree(&[
            ("kit/src/lib.rs", "mod hub; mod testing;"),
            ("kit/src/hub.rs", "mod nats;"),
            ("kit/src/testing.rs", "mod relay;"),
            ("units/bridge/src/lib.rs", "mod note_send;"),
            (
                hub,
                "pub struct NatsHub;\n#[cfg(test)] mod tests { use super::*; #[test] fn check() { NatsHub::connect(settings); } }",
            ),
            (
                relay,
                "pub struct PlayedRelay;\nstruct TcpListener;\n#[test] fn check() {\n    PlayedRelay::serve(settings);\n    TcpListener::bind(settings);\n}",
            ),
            (
                endpoint,
                "pub struct Endpoint;\n#[cfg(test)] mod tests { use super::*; #[test] fn check() { Endpoint::bind(); } }",
            ),
        ]);
        let expected = BTreeMap::from([
            (hub.to_owned(), vec![2]),
            (relay.to_owned(), vec![4]),
            (endpoint.to_owned(), vec![2]),
        ]);
        assert_eq!(integration_sites(&files, &manifests), expected);
    }

    #[test]
    fn nats_connections_are_seen_through_options_and_imported_functions() {
        let at = "units/demo/src/lib.rs";
        let options = "use async_nats::ConnectOptions;";
        let fake = "struct Fake; impl Fake { fn new() -> Self { Fake } fn connect(&self) {} }";
        for (parent, body, connects) in [
            (
                "",
                "async_nats::ConnectOptions::new().name(n).connect(url).await;",
                true,
            ),
            (
                "use async_nats as nats;",
                "nats::ConnectOptions::new().connect(url).await;",
                true,
            ),
            (
                options,
                "let o = ConnectOptions::new(); let o = o.name(n); o.connect(url).await;",
                true,
            ),
            (
                "use async_nats::ConnectOptions as Options;",
                "let o: Options = Default::default(); o.connect(url).await;",
                true,
            ),
            (
                options,
                "let o; o = ConnectOptions::new(); o.connect(url).await;",
                true,
            ),
            (
                "use async_nats::*;",
                "ConnectOptions::new().connect(url).await;",
                true,
            ),
            (options, "ConnectOptions::connect(o, url).await;", true),
            (
                options,
                "let o: &ConnectOptions = shared(); o.connect(url).await;",
                true,
            ),
            (
                options,
                "async fn dial(o: &ConnectOptions) { o.connect(url).await; }",
                true,
            ),
            (
                options,
                "async fn dial<'a>(o: &'a mut ConnectOptions) { o.connect(url).await; }",
                true,
            ),
            (
                options,
                "let dial = |o: &ConnectOptions| { o.connect(url); };",
                true,
            ),
            (fake, "fn dial(o: &Fake) { o.connect(); }", false),
            ("use async_nats::connect;", "connect(url).await;", true),
            (
                "use async_nats::{connect as dial};",
                "dial(url).await;",
                true,
            ),
            (
                "use async_nats::connect_with_options as dial;",
                "dial(url, o).await;",
                true,
            ),
            ("use async_nats::*;", "connect(url).await;", true),
            // Building the options alone connects to nothing.
            (options, "let o = ConnectOptions::new();", false),
            (fake, "Fake::new().connect();", false),
            (fake, "let client = Fake::new(); client.connect();", false),
            (
                "use async_nats::connect; struct Fake;",
                "let client = Fake; client.connect(url);",
                false,
            ),
            (
                "struct ConnectOptions;",
                "ConnectOptions::new().connect(url);",
                false,
            ),
            ("fn connect(_: &str) {}", "connect(url);", false),
        ] {
            let source = format!(
                "{parent}\n#[cfg(test)] mod tests {{ use super::*;\n#[tokio::test] async fn check() {{ {body} }} }}"
            );
            let (files, manifests) = tree(&[(at, &source)]);
            let expected = connects.then(|| (at.to_owned(), vec![3]));
            assert_eq!(
                integration_sites(&files, &manifests),
                expected.into_iter().collect::<BTreeMap<_, _>>(),
                "{parent} {body}"
            );
        }
    }

    #[test]
    fn a_test_file_sees_the_network_function_that_its_parent_renames() {
        let child = "units/demo/src/tests.rs";
        for (import, connects) in [
            ("async_nats::connect", true),
            ("reqwest::get", true),
            ("ureq::get", true),
            ("fake::connect", false),
        ] {
            let parent = format!("use {import} as dial;\n#[cfg(test)] mod tests;");
            let (files, manifests) = tree(&[
                ("units/demo/src/lib.rs", &parent),
                (child, "use super::*;\n#[test]\nfn check() { dial(url); }"),
            ]);
            let expected = connects.then(|| (child.to_owned(), vec![3]));
            assert_eq!(
                integration_sites(&files, &manifests),
                expected.into_iter().collect::<BTreeMap<_, _>>(),
                "{import}"
            );
        }
    }

    #[test]
    fn parent_process_globs_keep_the_process_type_in_unit_checks() {
        let at = "units/demo/src/lib.rs";
        for (parent, expected) in [
            (
                "use std::process::Command;",
                Some("process units/demo/src/lib.rs 1"),
            ),
            (
                "use std::process::*;",
                Some("process units/demo/src/lib.rs 1"),
            ),
            (
                "use std::process as proc; use proc::*;",
                Some("process units/demo/src/lib.rs 1"),
            ),
            ("struct Command;", None),
        ] {
            let source = format!(
                "{parent}\n#[cfg(test)] mod cases {{\nuse super::Command;\n#[test]\nfn check() {{ Command::new(tool).status(); }}\n}}"
            );
            let input = [(at, source.as_str())];
            assert_eq!(
                counted(&input),
                expected.into_iter().collect::<Vec<_>>(),
                "{parent}"
            );
            let (files, manifests) = tree(&input);
            assert_eq!(
                integration_sites(&files, &manifests).contains_key(at),
                expected.is_some()
            );
        }
    }

    #[test]
    fn a_test_beside_its_local_test_hub_definition_counts_the_start() {
        let at = "kit/src/testing/hub_process.rs";
        let source = "struct TestHub;\n#[test]\nfn check() { TestHub::start(); }";
        assert_eq!(
            counted(&[(at, source)]),
            ["hub kit/src/testing/hub_process.rs 1"]
        );
    }

    #[test]
    fn wall_clock_reads_respect_grouped_aliased_and_scoped_imports() {
        let wall = r#"
use std::time::{Instant as Wall, SystemTime as Sys};
fn prod() { std::time::Instant::now(); SystemTime::now(); }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit() {
        let _ = std::time::Instant::now();
        let _ = SystemTime::now();
        let _ = Wall::now();
        let _ = Sys::now();
        let _ = tokio::time::Instant::now();
        // Function references without a call do not read the clock.
        let _clock = std::time::Instant::now;
        let _sys = SystemTime::now;
    }
    #[tokio::test(start_paused = true)]
    async fn paused() {
        let _ = tokio::time::Instant::now();
        let _ = std::time::Instant::now();
    }
}
"#;
        let grouped_tokio = r#"
use tokio::{sync::mpsc, time::Instant};
#[tokio::test(start_paused = true)]
async fn paused() {
    let _ = Instant::now();
}
"#;
        let sibling_scopes = r#"
#[cfg(test)]
mod tokio_side {
    use tokio::time::Instant;
    #[tokio::test(start_paused = true)]
    async fn paused() {
        let _ = Instant::now();
    }
}
#[cfg(test)]
mod std_side {
    use std::{time::Instant};
    #[test]
    fn wall() {
        let _ = Instant::now();
    }
}
"#;
        let module_aliases = r#"
use tokio::time::Instant;
use std::time as wall;
use tokio::time as clock;
#[test]
fn aliased() {
    let _ = Instant::now();
    let _ = wall::Instant::now();
    let _ = clock::Instant::now();
}
"#;
        let std_mod = r#"
use std::time;
#[test]
fn unit() {
    let _ = time::Instant::now();
}
"#;
        let bare_tokio_alias = r#"
use tokio::time as clock;
#[tokio::test(start_paused = true)]
async fn unit() {
    let _ = clock::Instant::now();
}
"#;
        let chained_and_abs = r#"
use std::time as wall;
use wall::Instant;
use std::process as proc;
use proc::Command;
#[test]
fn chained() -> std::time::Instant {
    let _ = Instant::now();
    let _ = Command::new("echo");
    return ::std::time::Instant::now();
}
"#;
        let cfg_gated_wall = r#"
#[cfg(not(feature = "integration"))]
use std::time::Instant;
#[cfg(feature = "integration")]
use tokio::time::Instant;
#[test]
fn wall() {
    let _ = Instant::now();
}
"#;
        let cfg_gated_tokio = r#"
#[cfg(feature = "integration")]
use std::time::Instant;
#[cfg(not(feature = "integration"))]
use tokio::time::Instant;
#[tokio::test(start_paused = true)]
async fn paused() {
    let _ = Instant::now();
}
"#;
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", wall),
                ("units/grouped/src/lib.rs", grouped_tokio),
                ("units/sibling/src/lib.rs", sibling_scopes),
                ("units/alias/src/lib.rs", module_aliases),
                ("units/stdmod/src/lib.rs", std_mod),
                ("units/tok/src/lib.rs", bare_tokio_alias),
                ("units/chain/src/lib.rs", chained_and_abs),
                ("units/cfgwall/src/lib.rs", cfg_gated_wall),
                ("units/cfgtok/src/lib.rs", cfg_gated_tokio),
            ]),
            [
                "clock units/alias/src/lib.rs 1",
                "clock units/cfgwall/src/lib.rs 1",
                "clock units/chain/src/lib.rs 2",
                "process units/chain/src/lib.rs 1",
                "clock units/demo/src/lib.rs 5",
                "clock units/sibling/src/lib.rs 1",
                "clock units/stdmod/src/lib.rs 1",
            ]
        );
    }

    #[test]
    fn child_processes_and_real_hubs_track_chains_and_receivers() {
        let filler = "let _ = 0usize;\n".repeat(60);
        let long_setup = format!(
            "#[test]\nfn delayed_start() {{\n    let mut options = HubOptions::flags();\n{filler}    options.dir(d).start();\n    service.start();\n}}\n"
        );
        let lib = r#"
use hgl_ai_kit::testing::hub_process::HubOptions;
fn prod() {
    std::process::Command::new("echo");
    TestHub::start();
    HubOptions::flags().start();
    LaidOut::start(&layout, &["a"]);
}
#[cfg(test)]
mod tests {
    use std::process::Command as Cmd;
    use hgl_ai_kit::testing::layout::LaidOut as Live;
    #[test]
    fn processes() {
        Command::new("echo");
        std::process::Command::new("true");
        tokio::process::Command::new("sh");
        Cmd::new("git");
        // Command::new("comment")
        let _ = "Command::new(\"literal\")";
    }
    #[tokio::test]
    async fn hubs() {
        let _ = TestHub::start();
        let _ = TestHub::try_start(false);
        let hub = HubOptions::default().start();
        service.start();
        let _ = hub;
        let _ = HubOptions::conf(conf)
            .dir(dir.path())
            .try_start();
        let _ = LaidOut::start(&layout, &["state"]).await;
        let _ = Live::start(&layout, &["state"]).await;
    }
}
"#;
        let unrelated = r#"
use hgl_ai_kit::testing::hub_process::HubOptions;
#[test]
fn service_start() {
    let svc = Service::new();
    svc.start();
}
"#;
        let post_assign_and_sibling = r#"
#[cfg(test)]
mod tests {
    fn helper(s: HubOptions) {}
    const RUN: fn(Service) = |s| { s.start(); };
    #[test]
    fn assigned_later() {
        let options;
        options = HubOptions::flags();
        options.start();
    }
    #[test]
    fn reassigned_via_helper_keeps_initializer() {
        let mut options = HubOptions::flags();
        options = configure(options);
        options.start();
    }
    #[test]
    fn shadowed_nested_assignment_does_not_leak_to_outer_service() {
        let s = Service::new();
        {
            let s;
            s = HubOptions::flags();
            drop(s);
        }
        let _f = |mut s: HubOptions| -> () {
            s = HubOptions::flags();
            drop(s);
        };
        s.start();
    }
    #[test]
    fn typed_closure_parameter_counts_hub_start() {
        let options = HubOptions::flags();
        let launch = |options: HubOptions| { options.start() };
        launch(options);
    }
}
"#;
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", lib),
                ("units/delayed/tests/all.rs", &long_setup),
                ("units/clean/tests/all.rs", unrelated),
                ("units/assign/src/lib.rs", post_assign_and_sibling),
            ]),
            [
                "hub units/assign/src/lib.rs 3",
                "hub units/delayed/tests/all.rs 1",
                "process units/demo/src/lib.rs 4",
                "hub units/demo/src/lib.rs 6",
            ]
        );
    }

    #[test]
    fn integration_tier_cfg_gates_inline_decls_and_arch_cfgs_work() {
        let lib = r#"
#[cfg(test)] mod cases { mod helpers; }
mod inline_tests { #[test] fn t() { Command::new("inline"); } }
#[cfg(test)] #[cfg(feature = "integration")] mod same_line_live { fn f() { Command::new("x"); } }
#[cfg(all(test, target_arch = "x86_64"))]
mod x86_cases {
    fn f() { SystemTime::now(); }
}
#[cfg(all(test, target_arch = "x86_64"))]
mod x86_ext;
#[cfg(all(test, feature = "integration"))]
#[path = "tests/integration.rs"]
mod integration;
#[cfg(feature = "integration")]
#[cfg(test)]
mod stacked_above {
    fn live() { Command::new("live"); }
}
#[cfg(test)]
#[cfg(feature = "integration")]
mod stacked_below {
    fn live() { TestHub::start(); }
}
#[cfg(test)]
mod mixed {
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn live() { LaidOut::start(&layout, &["a"]).await; }
    #[cfg(all(unix, feature = "integration-tests"))]
    #[test]
    fn v2_live() { Command::new("v2"); }
    #[test]
    fn unit() { Command::new("unit"); }
}
"#;
        let helpers = "pub fn helper() { SystemTime::now(); }\n";
        let x86_ext = "pub fn helper() { SystemTime::now(); }\n";
        let integration_sub = r#"
#[test]
fn live_in_submodule() {
    Command::new("git");
    TestHub::start();
}
"#;
        let whole_integration = r#"
#![cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn live() {
    Command::new("sh");
    Instant::now();
}
"#;
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", lib),
                ("units/demo/src/cases/helpers.rs", helpers),
                ("units/demo/src/x86_ext.rs", x86_ext),
                ("units/demo/src/tests/integration.rs", integration_sub),
                ("units/demo/tests/live.rs", whole_integration),
            ]),
            [
                "clock units/demo/src/cases/helpers.rs 1",
                "clock units/demo/src/lib.rs 1",
                "process units/demo/src/lib.rs 2",
                "clock units/demo/src/x86_ext.rs 1",
            ]
        );
    }

    #[test]
    fn cargo_required_features_and_per_feature_defaults_are_evaluated_separately() {
        let manifest = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration = []
[[test]]
name = "live"
required-features = ["integration"]
[[test]]
name = "unit"
path = "tests/custom/root.rs"
"#;
        let live = "mod private;\nmod shared;\n#[test]\nfn live() { Command::new(\"live\"); }\n";
        let unit = "#[path = \"../shared/mod.rs\"]\nmod shared;\n";
        let helper = "pub fn run() { Command::new(\"helper\"); }\n";
        assert_eq!(
            counted(&[
                ("units/demo/Cargo.toml", manifest),
                ("units/demo/src/lib.rs", ""),
                ("units/demo/tests/live.rs", live),
                ("units/demo/tests/custom/root.rs", unit),
                ("units/demo/tests/private/mod.rs", helper),
                ("units/demo/tests/shared/mod.rs", helper),
            ]),
            ["process units/demo/tests/shared/mod.rs 1"]
        );

        // Enabling `integration` by default does NOT enable `integration-tests`.
        let split_manifest = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
default = ["integration"]
integration = []
integration-tests = []
[[test]]
name = "live"
required-features = ["integration"]
"#;
        let gated_live = r#"
#![cfg(feature = "integration")]
#[cfg(feature = "integration-tests")]
#[test]
fn other_tier() { Command::new("excluded"); }
#[test]
fn live() { TestHub::start(); }
"#;
        let other_file =
            "#![cfg(feature = \"integration-tests\")]\n#[test]\nfn f() { Command::new(\"x\"); }\n";
        assert_eq!(
            counted(&[
                ("units/demo/Cargo.toml", split_manifest),
                ("units/demo/src/lib.rs", ""),
                ("units/demo/tests/live.rs", gated_live),
                ("units/demo/tests/other.rs", other_file),
            ]),
            ["hub units/demo/tests/live.rs 1"]
        );
    }

    #[test]
    fn kit_testing_library_body_is_production_and_its_unit_tests_are_checked() {
        let lib = "pub mod testing;\n";
        let testing = "pub mod hub_process;\n";
        let hub_process = r#"
pub fn start() {
    let _ = Command::new("nats-server");
    let _ = HubOptions::flags().start();
}
#[cfg(test)]
mod tests {
    #[cfg(feature = "integration")]
    #[test]
    fn live() {
        let _ = TestHub::start();
        let _ = Command::new("true");
    }
    #[test]
    fn unit() {
        let _ = SystemTime::now();
    }
}
"#;
        let build = "fn main() { Command::new(\"x\"); }\n";
        assert_eq!(
            counted(&[
                ("kit/src/lib.rs", lib),
                ("kit/src/testing.rs", testing),
                ("kit/src/testing/hub_process.rs", hub_process),
                ("units/demo/build.rs", build),
            ]),
            ["clock kit/src/testing/hub_process.rs 1"]
        );
    }

    #[test]
    fn only_line_comment_exceptions_leave_out_the_line_they_mark() {
        let text = r#"
#[test]
fn f() {
    // test-time: exception: verifies child exit
    Command::new("a");
    Command::new("b"); // test-time: exception: verifies child exit
    Command::new("c");
    // test-time: exception: multi-line
    // explanation

    Command::new("d");
    // test-time: exception:
    Command::new("e");
    let _ = "// test-time: exception: in a literal";
    Command::new("f");
    // test-sleeps: exception: wrong rule
    Command::new("g");
    /* // test-time: exception: inside block comment */
    Command::new("h");
}
"#;
        let (rs, manifests) = tree(&[("units/demo/tests/all.rs", text)]);
        let found = sites(&rs, &manifests);
        assert_eq!(found["units/demo/tests/all.rs"][1], [7, 13, 15, 17, 19]);
    }

    #[test]
    fn a_targets_count_never_rises_above_the_bases() {
        let at = "units/demo/tests/all.rs";
        let one = "#[test]\nfn f() {\n    Command::new(\"a\");\n}\n";
        let two = "#[test]\nfn f() {\n    Command::new(\"a\");\n    Command::new(\"b\");\n}\n";
        assert_eq!(judged(&[(at, two)], &[(at, two)]), []);
        assert_eq!(judged(&[(at, two)], &[(at, one)]), []);
        let found = judged(&[(at, one)], &[(at, two)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[0].1), (at, 3));
        assert!(
            found[0]
                .2
                .starts_with("process: 2 in this file, 1 at the base; 2 in units/demo, 1"),
            "{}",
            found[0].2
        );
        // A new file and a new target start at none.
        assert_eq!(judged(&[], &[(at, one)]).len(), 1);
        assert_eq!(judged(&[], &[("kit/tests/a.rs", one)]).len(), 1);
        // Moving between files of the same target adds none.
        let other = "units/demo/tests/other.rs";
        assert_eq!(judged(&[(at, two)], &[(other, two)]), []);
        assert_eq!(judged(&[(at, two)], &[(at, one), (other, one)]), []);
        // Another target's fall pays for no rise.
        let far = "units/cap/tests/all.rs";
        let found = judged(&[(at, two), (far, one)], &[(at, one), (far, two)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, far);
        // An exception comment prevents the rise.
        let marked = r#"#[test]
fn f() {
    Command::new("a");
    // test-time: exception: fixture
    Command::new("b");
}
"#;
        assert_eq!(judged(&[(at, one)], &[(at, marked)]), []);
    }

    #[test]
    fn cross_target_rename_does_not_credit_old_targets_count() {
        let body = "#[test]\nfn f() {\n    Command::new(\"a\");\n}\n";
        let base = Mem::new([("units/a/tests/t.rs", body)]);
        let head = Mem::new([("units/b/tests/t.rs", body)]);
        let diff = Diff {
            moved: BTreeMap::from([("units/b/tests/t.rs".into(), "units/a/tests/t.rs".into())]),
            removed: BTreeSet::from(["units/a/tests/t.rs".into()]),
            ..Diff::default()
        };
        let found = check(&head, &base, &diff).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].file, "units/b/tests/t.rs");
        assert!(
            found[0]
                .message
                .starts_with("process: 1 in this file, 0 at the base; 1 in units/b, 0"),
            "{}",
            found[0].message
        );
    }

    #[test]
    fn ungating_a_test_target_in_cargo_toml_is_caught() {
        let gated = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration = []
[[test]]
name = "live"
required-features = ["integration"]
"#;
        let ungated = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration = []
[[test]]
name = "live"
"#;
        let live = (
            "units/demo/tests/live.rs",
            "#[test]\nfn t() { TestHub::start(); }\n",
        );
        let found = judged(
            &[("units/demo/Cargo.toml", gated), live],
            &[("units/demo/Cargo.toml", ungated), live],
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, live.0);
        assert!(found[0].2.starts_with("hub: 1 in this file, 0 at the base"));
    }

    #[test]
    fn mutually_exclusive_target_arch_and_os_imports_do_not_mask_each_other() {
        let arch_std_first = r#"
#[cfg(target_arch = "x86_64")]
use std::time::Instant;
#[cfg(target_arch = "aarch64")]
use tokio::time::Instant;
#[test]
fn f() {
    let _ = Instant::now();
}
"#;
        let arch_tokio_first = r#"
#[cfg(target_arch = "aarch64")]
use tokio::time::Instant;
#[cfg(target_arch = "x86_64")]
use std::time::Instant;
#[test]
fn f() {
    let _ = Instant::now();
}
"#;
        let os_linux_std_super = r#"
#[cfg(target_os = "linux")]
use std::time::Instant;
#[cfg(target_os = "macos")]
use tokio::time::Instant;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn f() {
        let _ = Instant::now();
    }
}
"#;
        let os_macos_std = r#"
#[cfg(target_os = "linux")]
use tokio::time::Instant;
#[cfg(target_os = "macos")]
use std::time::Instant;
#[test]
fn f() {
    let _ = Instant::now();
}
"#;
        let os_all_tokio = r#"
#[cfg(target_os = "windows")]
use std::time::Instant;
#[cfg(target_os = "linux")]
use tokio::time::Instant;
#[cfg(target_os = "macos")]
use tokio::time::Instant;
#[tokio::test(start_paused = true)]
async fn paused() {
    let _ = Instant::now();
}
"#;
        let matching_platform_test = r#"
#[cfg(target_os = "linux")]
use tokio::time::Instant;
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn linux_paused() {
    let _ = Instant::now();
}
"#;
        let same_line_and_dedup = r#"
#[cfg(target_arch = "x86_64")]
use std::time::Instant;
#[cfg(target_arch = "aarch64")]
use tokio::time::Instant;
#[test]
fn both() {
    let _ = (Instant::now(), Instant::now());
    let _ = std::time::Instant::now();
}
"#;
        let glob_vs_explicit = r#"
#[cfg(target_arch = "x86_64")]
use std::time::*;
#[cfg(target_arch = "aarch64")]
use tokio::time::Instant;
#[test]
fn f() {
    let _ = Instant::now();
}
"#;
        let unsupported_target_pair = r#"
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
use std::time::Instant;
#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
use tokio::time::Instant;
#[tokio::test(start_paused = true)]
async fn paused() {
    let _ = Instant::now();
}
"#;
        let gated_mod_lib = "#[cfg(target_os = \"linux\")]\nmod imp;\n";
        let gated_mod_imp = r#"
#[cfg(target_os = "macos")]
use std::time::Instant;
#[cfg(target_os = "linux")]
use tokio::time::Instant;
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn paused() {
        let _ = Instant::now();
    }
}
"#;
        assert_eq!(
            counted(&[
                ("units/arch1/src/lib.rs", arch_std_first),
                ("units/arch2/src/lib.rs", arch_tokio_first),
                ("units/os1/src/lib.rs", os_linux_std_super),
                ("units/os2/src/lib.rs", os_macos_std),
                ("units/ostok/src/lib.rs", os_all_tokio),
                ("units/matched/src/lib.rs", matching_platform_test),
                ("units/dedup/src/lib.rs", same_line_and_dedup),
                ("units/glob/src/lib.rs", glob_vs_explicit),
                ("units/unsup/src/lib.rs", unsupported_target_pair),
                ("units/modgate/src/lib.rs", gated_mod_lib),
                ("units/modgate/src/imp.rs", gated_mod_imp),
            ]),
            [
                "clock units/arch1/src/lib.rs 1",
                "clock units/arch2/src/lib.rs 1",
                "clock units/dedup/src/lib.rs 3",
                "clock units/glob/src/lib.rs 1",
                "clock units/os1/src/lib.rs 1",
                "clock units/os2/src/lib.rs 1",
            ]
        );
    }
}
