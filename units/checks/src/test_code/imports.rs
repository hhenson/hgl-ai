//! Lexical import scopes for the test checks.

use std::{collections::BTreeMap, rc::Rc};

use crate::rust_source::re;

fn split_top_level(text: &str, sep: u8) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    for (i, byte) in text.bytes().enumerate() {
        match byte {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => depth = depth.saturating_sub(1),
            b if b == sep && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if !text[start..].trim().is_empty() {
        parts.push(&text[start..]);
    }
    parts
}

fn clean_path(raw: &str) -> String {
    raw.split("::")
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("::")
}

fn join_path(prefix: &str, tail: &str) -> String {
    let tail = clean_path(tail);
    if prefix.is_empty() {
        tail
    } else if tail.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}::{tail}")
    }
}

/// Expands a Rust `use` tree (after `use` and before `;`) into `(canonical_path, local_name)`.
fn expand_use_tree(prefix: &str, tree: &str, out: &mut Vec<(String, String)>) {
    let tree = tree.trim();
    if tree.is_empty() {
        return;
    }
    if let Some(inner) = tree.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        for part in split_top_level(inner, b',') {
            expand_use_tree(prefix, part, out);
        }
        return;
    }
    if let Some(brace) = tree.find('{')
        && let Some(close) = tree.rfind('}')
        && close > brace
    {
        let head = tree[..brace].trim().trim_end_matches("::").trim();
        let next_prefix = join_path(prefix, head);
        for part in split_top_level(&tree[brace + 1..close], b',') {
            expand_use_tree(&next_prefix, part, out);
        }
        return;
    }
    let (raw_path, alias) = if let Some(m) = re!(r"\s+as\s+").find(tree) {
        (tree[..m.start()].trim(), Some(tree[m.end()..].trim()))
    } else {
        (tree, None)
    };
    if alias == Some("_") {
        return;
    }
    let cleaned = clean_path(raw_path);
    if cleaned == "self" {
        if !prefix.is_empty() {
            let local = alias.unwrap_or_else(|| prefix.rsplit("::").next().unwrap_or(prefix));
            out.push((prefix.to_owned(), local.to_owned()));
        }
        return;
    }
    if cleaned == "*" {
        if !prefix.is_empty() {
            out.push((format!("{prefix}::*"), "*".to_owned()));
        }
        return;
    }
    let full = join_path(prefix, &cleaned);
    if let Some(local) = alias {
        out.push((full, local.to_owned()));
    } else if let Some(last) = full.rsplit("::").next() {
        out.push((full.clone(), last.to_owned()));
    }
}

pub(crate) struct Block {
    pub(crate) open: usize,
    close: usize,
    pub(crate) is_mod: bool,
}

/// Lexical brace blocks and scoped `use` bindings extracted from comment/literal-blanked code.
pub(crate) struct Imports {
    pub(crate) blocks: Vec<Block>,
    by_scope: BTreeMap<Option<usize>, Vec<(String, String)>>,
    pub(crate) parent: Option<(Rc<Self>, usize)>,
}

#[derive(Clone, Copy)]
struct Scope<'a> {
    imports: &'a Imports,
    block: Option<usize>,
}

impl Scope<'_> {
    fn is_module(self) -> bool {
        self.block
            .is_none_or(|index| self.imports.blocks[index].is_mod)
    }
}

impl Imports {
    pub(crate) fn parse(full_code: &str) -> Self {
        let mut blocks = Vec::new();
        let mut stack = Vec::new();
        let mut module_braces = re!(r"\bmod\s+[A-Za-z_]\w*\s*\{")
            .find_iter(full_code)
            .map(|m| m.end() - 1)
            .peekable();
        for (i, byte) in full_code.bytes().enumerate() {
            match byte {
                b'{' => {
                    let is_mod = module_braces.next_if_eq(&i).is_some();
                    stack.push((i, is_mod));
                }
                b'}' => {
                    if let Some((open, is_mod)) = stack.pop() {
                        blocks.push(Block {
                            open,
                            close: i,
                            is_mod,
                        });
                    }
                }
                _ => {}
            }
        }
        let mut imports = Self {
            blocks,
            by_scope: BTreeMap::new(),
            parent: None,
        };
        for cap in re!(r"\buse\s+([^;]+);").captures_iter(full_code) {
            let Some(whole) = cap.get(0) else {
                continue;
            };
            let before = full_code[..whole.start()].trim_end();
            if before.ends_with(['.', ':', '#']) {
                continue;
            }
            let tree = cap[1].trim();
            if tree.starts_with('<') {
                continue;
            }
            let scope = imports.immediate_scope(whole.start());
            let entry = imports.by_scope.entry(scope).or_default();
            expand_use_tree("", tree, entry);
        }
        imports
    }

    pub(crate) fn enclosing_scopes(&self, offset: usize) -> Vec<Option<usize>> {
        let mut inner: Vec<(usize, usize)> = self
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.open < offset && offset < b.close)
            .map(|(idx, b)| (b.close - b.open, idx))
            .collect();
        inner.sort_unstable();
        let mut scopes = Vec::with_capacity(inner.len() + 1);
        scopes.extend(inner.into_iter().map(|(_, idx)| Some(idx)));
        scopes.push(None);
        scopes
    }

    pub(crate) fn immediate_scope(&self, offset: usize) -> Option<usize> {
        self.blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.open < offset && offset < b.close)
            .min_by_key(|(_, b)| b.close - b.open)
            .map(|(idx, _)| idx)
    }

    fn scope_has_super_glob(&self, scope: Option<usize>) -> bool {
        let Some(items) = self.by_scope.get(&scope) else {
            return false;
        };
        items.iter().any(|(p, l)| p == "super::*" && l == "*")
    }

    pub(crate) fn aliases(&self) -> impl Iterator<Item = (&str, &str)> {
        self.by_scope
            .values()
            .flatten()
            .filter_map(|(path, local)| {
                let original = path.rsplit("::").next()?;
                (original != local).then_some((original, local.as_str()))
            })
    }

    /// Resolves a Rust path (e.g. `Instant`, `wall::Instant`, `Cmd`) in the lexical scope
    /// enclosing `offset`.
    pub(crate) fn resolve(&self, offset: usize, raw_path: &str) -> String {
        let trimmed = raw_path.trim();
        let cleaned = clean_path(trimmed);
        if trimmed.starts_with("::") || cleaned.is_empty() {
            return cleaned;
        }
        let mut scopes = Vec::new();
        let mut imports = self;
        let mut at = offset;
        loop {
            scopes.extend(
                imports
                    .enclosing_scopes(at)
                    .into_iter()
                    .map(|block| Scope { imports, block }),
            );
            let Some((parent, declaration)) = &imports.parent else {
                break;
            };
            imports = parent;
            at = *declaration;
        }
        Self::resolve_in(&scopes, 0, &cleaned, 0)
    }

    fn resolve_in(scopes: &[Scope<'_>], start: usize, path: &str, depth: usize) -> String {
        if depth >= 8 {
            return path.to_owned();
        }
        let (first, rest) = match path.split_once("::") {
            Some((first, rest)) => (first, Some(rest)),
            None => (path, None),
        };
        if matches!(first, "std" | "tokio" | "core" | "crate") {
            return path.to_owned();
        }
        if first == "super" {
            let Some(rest) = rest else {
                return path.to_owned();
            };
            let parent = Self::parent_mod_scope(scopes, start);
            return Self::resolve_in(scopes, parent, rest, depth + 1);
        }
        if first == "self" {
            let Some(rest) = rest else {
                return path.to_owned();
            };
            let module = Self::parent_mod_scope(scopes, start).saturating_sub(1);
            return Self::resolve_in(scopes, module, rest, depth + 1);
        }
        let mut tokio_time_glob = false;
        let mut std_time_glob = false;
        for (i, &scope) in scopes.iter().enumerate().skip(start) {
            if let Some(items) = scope.imports.by_scope.get(&scope.block) {
                let bound = items.iter().rev().find(|(_, local)| local == first);
                if let Some((canonical, _)) = bound {
                    let resolved = if let Some(after_super) = canonical.strip_prefix("super::") {
                        let parent = Self::parent_mod_scope(scopes, i);
                        Self::resolve_in(scopes, parent, after_super, depth + 1)
                    } else if canonical.split("::").next() != Some(first) {
                        Self::resolve_in(scopes, i, canonical, depth + 1)
                    } else {
                        canonical.clone()
                    };
                    return match rest {
                        Some(tail) => join_path(&resolved, tail),
                        None => resolved,
                    };
                }
                for (canonical, local) in items {
                    if local == "*" {
                        if canonical == "tokio::time::*" {
                            tokio_time_glob = true;
                        } else if canonical == "std::time::*" {
                            std_time_glob = true;
                        }
                    }
                }
            }
            if scope.is_module() && !scope.imports.scope_has_super_glob(scope.block) {
                break;
            }
        }
        if first == "Instant" && rest.is_none() {
            if tokio_time_glob && !std_time_glob {
                return "tokio::time::Instant".to_owned();
            }
            if std_time_glob {
                return "std::time::Instant".to_owned();
            }
        }
        path.to_owned()
    }

    fn parent_mod_scope(scopes: &[Scope<'_>], from: usize) -> usize {
        scopes[from..]
            .iter()
            .position(|scope| scope.is_module())
            .map_or(scopes.len(), |index| from + index + 1)
    }
}
