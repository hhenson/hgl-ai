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

pub(crate) mod imports {
    use crate::rust_source::re;
    use std::{
        collections::{BTreeMap, BTreeSet},
        rc::Rc,
    };
    pub(crate) fn is_ident_continue(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }

    /// Rust keywords that cannot start a path segment before `::` (unlike `crate`, `super`,
    /// `self`, and `Self`), so a `::` after them begins an absolute path.
    const NON_PATH_KEYWORDS: &[&str] = &[
        "as", "async", "await", "box", "break", "const", "continue", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod",
        "move", "mut", "pub", "ref", "return", "static", "struct", "trait", "true", "type",
        "unsafe", "use", "where", "while", "yield",
    ];

    /// Extracts the Rust path immediately preceding `sep_start` (the `::` before a call).
    pub(crate) fn extract_path_before(code: &str, sep_start: usize) -> Option<(usize, &str)> {
        let bytes = code.as_bytes();
        let end = code[..sep_start].trim_end().len();
        if end == 0 || !is_ident_continue(bytes[end - 1]) {
            return None;
        }
        let mut start = end;
        while start > 0 && is_ident_continue(bytes[start - 1]) {
            start -= 1;
        }
        loop {
            let before = code[..start].trim_end();
            let Some(before_sep) = before.strip_suffix("::") else {
                break;
            };
            let prev = before_sep.trim_end();
            if prev.is_empty() || !is_ident_continue(prev.as_bytes()[prev.len() - 1]) {
                start = before_sep.len();
                break;
            }
            let mut seg_start = prev.len();
            while seg_start > 0 && is_ident_continue(bytes[seg_start - 1]) {
                seg_start -= 1;
            }
            if NON_PATH_KEYWORDS.contains(&&code[seg_start..prev.len()]) {
                start = before_sep.len();
                break;
            }
            start = seg_start;
        }
        Some((start, &code[start..end]))
    }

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
        lexical_parent: Option<usize>,
        pub(crate) is_mod: bool,
    }

    /// Scoped imports and local items in comment- and literal-blanked source.
    pub struct Imports {
        pub(crate) blocks: Vec<Block>,
        pub(crate) bindings: BTreeMap<Option<usize>, Vec<(String, String)>>,
        items: BTreeMap<Option<usize>, LocalItems>,
        modules: BTreeMap<Option<usize>, BTreeMap<String, usize>>,
        pub(crate) parent: Option<(Rc<Self>, usize)>,
    }

    #[derive(Default)]
    struct LocalItems {
        /// A type alias has a target. A nominal type shadows imports on its own.
        types: BTreeMap<String, Option<String>>,
        values: BTreeSet<String>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Namespace {
        Type,
        Value,
        Macro,
    }

    enum Resolution<T> {
        Path(String),
        Local,
        LocalType(String),
        Tracked(String, T),
        OtherNamespace,
    }

    impl<T> Resolution<T> {
        fn imported_path(self) -> String {
            match self {
                Self::Path(path) => path,
                _ => String::new(),
            }
        }
    }

    /// Namespace information for standard modules and the APIs inspected by the checks.
    fn external_namespace(path: &str) -> Option<Namespace> {
        let (root, item) = path.split_once("::").unwrap_or((path, ""));
        match (root, item) {
            ("std" | "core" | "tokio" | "reqwest" | "ureq" | "axum" | "async_nats", "")
            | (
                "std" | "core",
                "alloc" | "any" | "arch" | "array" | "ascii" | "borrow" | "cell" | "char" | "clone"
                | "cmp" | "convert" | "default" | "error" | "f32" | "f64" | "ffi" | "fmt"
                | "future" | "hash" | "hint" | "iter" | "marker" | "mem" | "net" | "num" | "ops"
                | "option" | "panic" | "pin" | "prelude" | "primitive" | "ptr" | "result" | "slice"
                | "str" | "sync" | "task" | "time" | "time::Duration",
            )
            | (
                "std",
                "backtrace"
                | "boxed"
                | "collections"
                | "env"
                | "fs"
                | "fs::File"
                | "io"
                | "os"
                | "path"
                | "process"
                | "process::Command"
                | "rc"
                | "string"
                | "thread"
                | "vec"
                | "time::Instant"
                | "time::SystemTime"
                | "net::TcpListener"
                | "net::TcpStream"
                | "os::unix::net"
                | "os::unix::net::UnixListener"
                | "os::unix::net::UnixStream",
            )
            | (
                "tokio",
                "fs" | "io" | "net" | "net::TcpListener" | "net::TcpStream" | "net::UnixListener"
                | "net::UnixStream" | "process" | "process::Command" | "runtime"
                | "runtime::Builder" | "sync" | "task" | "time" | "time::Duration"
                | "time::Instant" | "time::Sleep" | "time::Interval",
            )
            | ("reqwest", "blocking" | "Client" | "blocking::Client")
            | ("ureq", "Agent")
            | ("async_nats", "ConnectOptions") => Some(Namespace::Type),
            ("tokio", "test") => Some(Namespace::Macro),
            (
                "std",
                "thread::sleep"
                | "thread::park_timeout"
                | "thread::yield_now"
                | "hint::spin_loop"
                | "mem::drop",
            )
            | ("core", "hint::spin_loop" | "mem::drop")
            | (
                "tokio",
                "task::yield_now" | "time::pause" | "time::sleep" | "time::sleep_until"
                | "time::timeout" | "time::timeout_at" | "time::interval" | "time::interval_at",
            )
            | ("reqwest", "get" | "blocking::get")
            | ("ureq", "get")
            | ("axum", "serve")
            | ("async_nats", "connect" | "connect_with_options") => Some(Namespace::Value),
            _ => None,
        }
    }

    #[derive(Clone, Copy)]
    struct Scope<'a> {
        imports: &'a Imports,
        block: Option<usize>,
    }

    impl<'a> Scope<'a> {
        fn is_module(self) -> bool {
            self.block
                .is_none_or(|index| self.imports.blocks[index].is_mod)
        }

        fn enclosing(self) -> Option<Self> {
            if let Some(index) = self.block {
                return Some(Self {
                    block: self.imports.blocks[index].lexical_parent,
                    ..self
                });
            }
            let (imports, declaration) = self.imports.parent.as_ref()?;
            Some(Self {
                imports,
                block: imports.immediate_scope(*declaration),
            })
        }

        fn module(self) -> Self {
            std::iter::successors(Some(self), |scope| scope.enclosing())
                .find(|scope| scope.is_module())
                .unwrap()
        }

        fn parent_module(self) -> Option<Self> {
            self.module().enclosing().map(Self::module)
        }

        /// `None` means no binding was found. An explicit binding to an unknown
        /// external or local item still wins over a glob.
        fn resolve<T>(
            mut self,
            mut path: &str,
            depth: usize,
            namespace: Namespace,
            local: &impl Fn(Self, &str) -> Option<T>,
        ) -> Option<Resolution<T>> {
            if depth >= 16 {
                return None;
            }
            // Moving through parent modules does not consume an alias hop.
            while let Some(rest) = path.strip_prefix("super::") {
                self = self.parent_module()?;
                path = rest;
            }
            let (first, rest) = path
                .split_once("::")
                .map_or((path, None), |(first, rest)| (first, Some(rest)));
            let depth = depth + 1;
            if let Some(kind) = external_namespace(path) {
                return Some(if kind == namespace {
                    Resolution::Path(path.to_owned())
                } else {
                    Resolution::OtherNamespace
                });
            }
            match first {
                "std" | "tokio" | "core" => return Some(Resolution::Path(path.to_owned())),
                "self" => return self.module().resolve(rest?, depth, namespace, local),
                "crate" => {
                    let root =
                        std::iter::successors(Some(self.module()), |scope| scope.parent_module())
                            .last()?;
                    return root.resolve(rest?, depth, namespace, local);
                }
                _ => {}
            }

            // The qualifier of a value or macro path is looked up as a type.
            let first_namespace = if rest.is_some() {
                Namespace::Type
            } else {
                namespace
            };
            let mut other_namespace = false;
            for scope in std::iter::successors(Some(self), |scope| scope.enclosing()) {
                if let Some(item) = local(scope, path) {
                    return Some(Resolution::Tracked(path.to_owned(), item));
                }
                let items = scope
                    .imports
                    .bindings
                    .get(&scope.block)
                    .map_or(&[][..], Vec::as_slice);
                let declared = scope.imports.items.get(&scope.block);
                let ty = declared.and_then(|items| items.types.get(first));
                let value = declared.is_some_and(|items| items.values.contains(first));
                let alias = match (first_namespace, ty, value) {
                    (Namespace::Type, Some(Some(target)), _) => Some(target.as_str()),
                    (Namespace::Type, Some(None), _) => {
                        return Some(Resolution::LocalType(path.to_owned()));
                    }
                    (Namespace::Value, _, true) => return Some(Resolution::Local),
                    _ => {
                        other_namespace |= ty.is_some() || value;
                        None
                    }
                };
                let named_imports = items
                    .iter()
                    .rev()
                    .filter(|(_, name)| name == first)
                    .map(|(bound, _)| bound.as_str());
                for bound in alias.into_iter().chain(named_imports) {
                    if external_namespace(bound).is_some_and(|kind| kind != first_namespace) {
                        other_namespace = true;
                        continue;
                    }
                    let path = rest.map_or_else(|| bound.to_owned(), |tail| join_path(bound, tail));
                    match (bound != first)
                        .then(|| scope.resolve(&path, depth, namespace, local))
                        .flatten()
                    {
                        Some(Resolution::OtherNamespace) => other_namespace = true,
                        resolved => return Some(resolved.unwrap_or(Resolution::Path(path))),
                    }
                }
                if let Some(&block) = scope
                    .imports
                    .modules
                    .get(&scope.block)
                    .and_then(|mods| mods.get(first))
                {
                    let module = Self {
                        block: Some(block),
                        ..scope
                    };
                    if let Some(rest) = rest {
                        return module.resolve(rest, depth, namespace, local);
                    }
                    if namespace == Namespace::Type {
                        return Some(Resolution::Path(path.to_owned()));
                    }
                    other_namespace = true;
                }
                if items.iter().any(|(bound, _)| bound == "super::*")
                    && let Some(parent) = scope.parent_module()
                    && let Some(resolved) = parent.resolve(path, depth, namespace, local)
                {
                    match resolved {
                        Resolution::OtherNamespace => other_namespace = true,
                        _ => return Some(resolved),
                    }
                }
                let globs: &[&str] = match (first_namespace, first) {
                    (Namespace::Type, "Instant") => &["std::time", "tokio::time"],
                    (Namespace::Type, "Command") => &["std::process", "tokio::process"],
                    (Namespace::Type, "ConnectOptions")
                    | (Namespace::Value, "connect" | "connect_with_options") => &["async_nats"],
                    _ => &[],
                };
                for &glob in globs {
                    let prefixes = items
                        .iter()
                        .filter_map(|(bound, _)| bound.strip_suffix("::*"));
                    if prefixes.filter(|prefix| *prefix != "super").any(|prefix| {
                        matches!(scope.resolve(prefix, depth, Namespace::Type, local),
                            Some(Resolution::Path(path)) if path == glob)
                    }) {
                        return Some(Resolution::Path(join_path(glob, path)));
                    }
                }
                if scope.is_module() {
                    break;
                }
            }
            other_namespace.then_some(Resolution::OtherNamespace)
        }
    }

    impl Imports {
        /// Index imports and local declarations in comment- and literal-blanked source.
        pub fn parse(full_code: &str) -> Self {
            let mut imports = Self {
                blocks: Vec::new(),
                bindings: BTreeMap::new(),
                items: BTreeMap::new(),
                modules: BTreeMap::new(),
                parent: None,
            };
            let mut current = None;
            let mut module_braces = re!(r"\bmod\s+([A-Za-z_]\w*)\s*\{")
                .captures_iter(full_code)
                .map(|m| (m.get(0).unwrap().end() - 1, m.get(1).unwrap().as_str()))
                .peekable();
            for (offset, byte) in full_code.bytes().enumerate() {
                match byte {
                    b'{' => {
                        let module = module_braces.next_if(|(open, _)| *open == offset);
                        let index = imports.blocks.len();
                        imports.blocks.push(Block {
                            open: offset,
                            close: offset,
                            lexical_parent: current,
                            is_mod: module.is_some(),
                        });
                        if let Some((_, name)) = module {
                            imports
                                .modules
                                .entry(current)
                                .or_default()
                                .insert(name.to_owned(), index);
                        }
                        current = Some(index);
                    }
                    b'}' => {
                        if let Some(index) = current {
                            let block = &mut imports.blocks[index];
                            block.close = offset;
                            current = block.lexical_parent;
                        }
                    }
                    _ => {}
                }
            }
            for cap in re!(r"\buse\b\s*([A-Za-z_{:][^;]*);").captures_iter(full_code) {
                let whole = cap.get(0).unwrap();
                let before = full_code[..whole.start()].trim_end();
                if before.ends_with(['.', ':', '#']) {
                    continue;
                }
                let scope = imports.immediate_scope(whole.start());
                expand_use_tree("", &cap[1], imports.bindings.entry(scope).or_default());
            }
            for cap in
                re!(r"\b(type|struct|enum|union|fn)\s+([A-Za-z_]\w*)\b").captures_iter(full_code)
            {
                let item = cap.get(0).unwrap();
                let name = &cap[2];
                let tail = &full_code[item.end()..];
                let scope = imports.immediate_scope(item.start());
                let items = imports.items.entry(scope).or_default();
                if &cap[1] == "fn" {
                    items.values.insert(name.to_owned());
                    continue;
                }
                let path = (&cap[1] == "type")
                    .then(|| {
                        re!(r"^\s*=\s*((?:::)?[A-Za-z_]\w*(?:\s*::\s*[A-Za-z_]\w*)*)\s*;")
                            .captures(tail)
                            .map(|alias| clean_path(&alias[1]))
                    })
                    .flatten();
                items.types.insert(name.to_owned(), path);
                if &cap[1] == "struct" && tail.trim_start().starts_with(['(', ';']) {
                    items.values.insert(name.to_owned());
                }
            }
            imports
        }

        pub(crate) fn enclosing_scopes(
            &self,
            offset: usize,
        ) -> impl Iterator<Item = Option<usize>> + '_ {
            std::iter::successors(Some(self.immediate_scope(offset)), |scope| {
                scope.map(|index| self.blocks[index].lexical_parent)
            })
        }

        pub(crate) fn immediate_scope(&self, offset: usize) -> Option<usize> {
            self.blocks
                .iter()
                .rposition(|block| block.open < offset && offset < block.close)
        }

        /// Resolve a type path in the lexical scope enclosing `offset`.
        pub fn resolve(&self, offset: usize, raw_path: &str) -> String {
            self.resolve_in(offset, raw_path, Namespace::Type, |_, _| None::<()>)
                .imported_path()
        }

        pub(crate) fn resolve_value(&self, offset: usize, raw_path: &str) -> String {
            self.resolve_in(offset, raw_path, Namespace::Value, |_, _| None::<()>)
                .imported_path()
        }

        pub(crate) fn resolve_macro(&self, offset: usize, raw_path: &str) -> String {
            self.resolve_in(offset, raw_path, Namespace::Macro, |_, _| None::<()>)
                .imported_path()
        }

        /// Keep nominal type names for guards that also recognize local fixtures.
        pub(crate) fn resolve_type_name(&self, offset: usize, raw_path: &str) -> String {
            self.resolve_with_locals(offset, raw_path, |_, _| None::<()>)
                .0
        }

        /// Resolve a path and return any declaration tracked by the caller.
        pub(crate) fn resolve_with_locals<T>(
            &self,
            offset: usize,
            raw_path: &str,
            local: impl Fn(Option<usize>, &str) -> Option<T>,
        ) -> (String, Option<T>) {
            match self.resolve_in(offset, raw_path, Namespace::Type, local) {
                Resolution::Path(path) | Resolution::LocalType(path) => (path, None),
                Resolution::Tracked(path, item) => (path, Some(item)),
                Resolution::Local | Resolution::OtherNamespace => (String::new(), None),
            }
        }

        fn resolve_in<T>(
            &self,
            offset: usize,
            raw_path: &str,
            namespace: Namespace,
            local: impl Fn(Option<usize>, &str) -> Option<T>,
        ) -> Resolution<T> {
            let cleaned = clean_path(raw_path);
            if raw_path.trim_start().starts_with("::") || cleaned.is_empty() {
                return Resolution::Path(cleaned);
            }
            let scope = Scope {
                imports: self,
                block: self.immediate_scope(offset),
            };
            // The caller's scope indexes belong only to this file.
            match scope.resolve(&cleaned, 0, namespace, &|scope, path| {
                std::ptr::eq(scope.imports, self)
                    .then(|| local(scope.block, path))
                    .flatten()
            }) {
                None | Some(Resolution::OtherNamespace) => Resolution::Path(cleaned),
                Some(resolved) => resolved,
            }
        }
    }
}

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
fn eval_cfg_with(
    expr: &str,
    test: bool,
    feature_enabled: &impl Fn(&str) -> Option<bool>,
    os: &str,
    arch: &str,
) -> Option<bool> {
    let expr = expr.trim();
    if expr == "test" {
        return Some(test);
    }
    if let Some(feature) = re!(r#"^feature\s*=\s*"([^"]*)"$"#).captures(expr) {
        return feature_enabled(&feature[1]);
    }
    if expr == "unix" {
        return Some(os != "windows");
    }
    if expr == "windows" {
        return Some(os == "windows");
    }
    if let Some(family) = re!(r#"^target_family\s*=\s*"([^"]*)"$"#).captures(expr) {
        return Some(&family[1] == if os == "windows" { "windows" } else { "unix" });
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
            .and_then(|part| eval_cfg_with(part, test, feature_enabled, os, arch))
            .map(|value| !value),
        "all" => {
            let mut unknown = false;
            for part in parts {
                match eval_cfg_with(part, test, feature_enabled, os, arch) {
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
                match eval_cfg_with(part, test, feature_enabled, os, arch) {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            (!unknown).then_some(false)
        }
    }
}

// The settings inventory also covers Windows readers shared with Unix tests.
// Unknown feature flags cannot prove that a binding hides a fallback.
pub(crate) const ALL_PRODUCTION_TARGETS: u64 = (1 << (TARGETS.len() + 1)) - 1;

fn production_platforms() -> impl Iterator<Item = (&'static str, &'static str)> {
    TARGETS.iter().copied().chain([("windows", "x86_64")])
}

pub(crate) fn production_targets(expr: &str, unknown: bool) -> u64 {
    production_platforms()
        .enumerate()
        .filter(|(_, (os, arch))| {
            eval_cfg_with(expr, false, &|_| None, os, arch).unwrap_or(unknown)
        })
        .fold(0, |mask, (i, _)| mask | (1 << i))
}

fn eval_cfg(expr: &str, test: bool, features: &[&str], os: &str, arch: &str) -> Option<bool> {
    eval_cfg_with(
        expr,
        test,
        &|feature| Some(features.contains(&feature)),
        os,
        arch,
    )
}

/// Whether the predicate needs `test` or a test feature, whatever its other
/// conditions (a target, say) turn out to be.
pub(crate) fn requires_test(expression: &str) -> bool {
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
    excluded_cfg_spans(code, text, excluded)
}

fn cfg_item_spans(code: &str, text: &str, keep: impl Fn(&str) -> bool) -> Vec<Span> {
    let mut spans = cfg_spans_in(code, text, &keep);
    if !re!(r"#\s*!\s*\[\s*cfg\b").is_match(code) {
        return spans;
    }
    for decl in inline_declarations(code) {
        let item = decl.get(0).unwrap();
        let body = item.end();
        if let Some(end) = matching_delimiter(code, body - 1, b'{', b'}')
            && file_cfg(&code[body..end], &text[body..end], &keep)
        {
            spans.push((item.start(), end + 1));
        }
    }
    spans
}

fn excluded_cfg_spans(code: &str, text: &str, excluded: impl Fn(&str) -> bool) -> Vec<Span> {
    if file_cfg(code, text, &excluded) {
        return vec![(0, code.len())];
    }
    cfg_item_spans(code, text, excluded)
}

fn test_fn_spans(code: &str) -> Vec<Span> {
    let imports = std::cell::OnceCell::new();
    let can_import_tokio = code.contains("tokio");
    re!(r"#\s*\[\s*((?:::)?\w+(?:\s*::\s*\w+)*)")
        .captures_iter(code)
        .filter_map(|cap| {
            let attr = cap.get(0)?;
            let path = cap.get(1)?;
            let bracket = attr.start() + attr.as_str().find('[')?;
            let end = matching_delimiter(code, bracket, b'[', b']')?;
            let bare_test = path.as_str() == "test" && code[path.end()..end].trim().is_empty();
            let tokio_test = re!(r"^(?:::)?tokio\s*::\s*test$").is_match(path.as_str());
            if !bare_test
                && !tokio_test
                && !(can_import_tokio
                    && imports
                        .get_or_init(|| imports::Imports::parse(code))
                        .resolve_macro(path.start(), path.as_str())
                        == "tokio::test")
            {
                return None;
            }
            Some((attr.start(), rust_construct_end(code, end + 1)?))
        })
        .collect()
}

/// Items of a production file that only tests compile.
fn test_spans(code: &str, text: &str, predicate: fn(&str) -> bool) -> Vec<Span> {
    let mut spans = cfg_item_spans(code, text, predicate);
    spans.extend(test_fn_spans(code));
    spans
}

/// Test programs in both tiers, benches and the kit's shared test support.
pub(crate) fn test_directory(path: &str) -> bool {
    re!(r"^(?:(?:units|libs)/[^/]+|kit)/(?:tests|integration|benches)/").is_match(path)
        || kit_test_support(path)
}

fn kit_test_support(path: &str) -> bool {
    path == "kit/src/testing.rs" || path.starts_with("kit/src/testing/")
}

/// Active source and test code under the configurations relevant to a file's
/// wait imports. Feature-gated support can also compile as a library.
pub(crate) fn sleep_cfg_views(
    path: &str,
    test: &str,
    text: &str,
    code: &str,
) -> Vec<(String, String)> {
    if !re!(r"#\s*!?\s*\[\s*cfg\b").is_match(code) {
        return vec![(test.to_owned(), code.to_owned())];
    }
    let targets = if code.contains("target_os") || code.contains("target_arch") {
        TARGETS
    } else {
        &TARGETS[..1]
    };
    let features: Vec<_> = FEATURES
        .into_iter()
        .filter(|feature| text.contains(feature))
        .collect();
    let library_support = kit_test_support(path);
    let mut views = Vec::new();
    for &(os, arch) in targets {
        for enabled in 0..(1 << features.len()) {
            let feature_enabled = |name: &str| {
                FEATURES.contains(&name).then(|| {
                    features
                        .iter()
                        .position(|feature| *feature == name)
                        .is_some_and(|bit| enabled & (1 << bit) != 0)
                })
            };
            for is_test in [true, false] {
                if !is_test && !library_support && (enabled == 0 || test_directory(path)) {
                    continue;
                }
                let eval = |expr: &str| eval_cfg_with(expr, is_test, &feature_enabled, os, arch);
                let mut excluded = excluded_cfg_spans(code, text, |expr| eval(expr) == Some(false));
                if !is_test {
                    let active = mask(code, &excluded);
                    excluded.extend(test_fn_spans(&active));
                }
                let selected = if is_test || library_support {
                    mask(test, &excluded)
                } else {
                    let support = |expr: &str| {
                        eval(expr) == Some(true)
                            && eval_cfg(expr, false, &[], os, arch) == Some(false)
                    };
                    if file_cfg(code, text, support) {
                        mask(test, &excluded)
                    } else {
                        mask(
                            &retain_spans(test, cfg_item_spans(code, text, support)),
                            &excluded,
                        )
                    }
                };
                if !selected.trim().is_empty() {
                    let view = (selected, mask(code, &excluded));
                    if !views.contains(&view) {
                        views.push(view);
                    }
                }
            }
        }
    }
    views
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

/// The unit, library, or the kit that holds a Rust file.
pub(crate) fn rust_target(path: &str) -> Option<&str> {
    let rest = path.strip_suffix(".rs")?;
    if rest.starts_with("kit/") {
        return Some("kit");
    }
    for prefix in ["units/", "libs/"] {
        if let Some(name) = rest
            .strip_prefix(prefix)
            .and_then(|r| r.split_once('/'))
            .map(|(n, _)| n)
        {
            return Some(&path[..prefix.len() + name.len()]);
        }
    }
    None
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

fn inline_declarations(code: &str) -> impl Iterator<Item = Captures<'_>> {
    re!(r"\b(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*\{")
        .captures_iter(code)
        .filter(|m| !code[..m.get(0).unwrap().start()].ends_with('#'))
}

fn inline_modules(raw_text: &str, raw_code: &str) -> Vec<(usize, usize, String)> {
    inline_declarations(raw_code)
        .filter_map(|m| {
            let attr = m.get(0)?;
            let opening = attr.end() - 1;
            let closing = matching_delimiter(raw_code, opening, b'{', b'}')?;
            let path = preceding_path_attr(raw_text, raw_code, attr.start());
            let segment = path.unwrap_or(&m[1]);
            Some((opening, closing, segment.to_owned()))
        })
        .collect()
}

/// The files that `text` declares as modules, with each declaration's byte offset.
fn modules(path: &str, text: &str, raw: &str, is_root: bool) -> Vec<(String, usize)> {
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
        let offset = m.get(0).unwrap().start();
        if text_code[offset..].starts_with("include!") {
            candidates.push((normalize_join(parent(path), &m[1]), offset));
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
            candidates.push((normalize_join(directory, attr), offset));
        } else {
            let name = &m[1];
            candidates.extend([
                (normalize_join(&mod_base, &format!("{name}.rs")), offset),
                (normalize_join(&mod_base, &format!("{name}/mod.rs")), offset),
            ]);
        }
    }
    candidates
}

/// Each external module and the possible and certain production targets
/// of its declaration, including enclosing inline modules and file attributes.
pub(crate) fn module_targets(path: &str, raw: &str, is_root: bool) -> Vec<(String, u64, u64)> {
    if !raw.contains("mod") && !raw.contains("include!") {
        return Vec::new();
    }
    let children = modules(path, raw, raw, is_root);
    if children.is_empty() {
        return Vec::new();
    }
    let (text, code) = strip_comments(raw);
    let tests = test_fn_spans(&code);
    let mut masks = vec![(ALL_PRODUCTION_TARGETS, ALL_PRODUCTION_TARGETS); children.len()];
    for (i, (os, arch)) in production_platforms().enumerate() {
        for unknown in [true, false] {
            let excluded = excluded_cfg_spans(&code, &text, |expr| {
                requires_test(expr)
                    || !eval_cfg_with(expr, false, &|_| None, os, arch).unwrap_or(unknown)
            });
            for ((_, offset), (possible, certain)) in children.iter().zip(&mut masks) {
                if tests
                    .iter()
                    .chain(&excluded)
                    .any(|(start, end)| start <= offset && offset < end)
                {
                    let mask = if unknown { possible } else { certain };
                    *mask &= !(1 << i);
                }
            }
        }
    }
    children
        .into_iter()
        .zip(masks)
        .map(|((child, _), (possible, certain))| (child, possible, certain))
        .collect()
}

/// The files that `text`, a file's test code, declares as modules.
fn test_modules(path: &str, text: &str, raw: &str) -> impl Iterator<Item = String> {
    let binary = re!(r"^(?:(?:units|libs)/[^/]+|kit)/tests/[^/]+\.rs$").is_match(path);
    modules(path, text, raw, binary)
        .into_iter()
        .map(|(file, _)| file)
}

/// Each file with test code, cut to that code; its lines stay where they were.
/// Test directories and modules declared only by test code count whole.
pub fn test_code(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let predicate = test_gated;
    // An integration harness can include the library or import a private
    // production module. Keep scanning its test spans without treating every
    // deadline in the program under test as a test deadline.
    let roots = files
        .keys()
        .filter(|p| p.ends_with("/src/lib.rs") || p.ends_with("/src/main.rs"))
        .cloned()
        .collect();
    let production = production_files(files, &roots, predicate);
    let mut found = BTreeMap::new();
    let mut whole = Vec::new();
    for (path, raw) in files {
        let (text, code) = strip_comments(raw);
        if test_directory(path) || file_cfg(&code, &text, predicate) {
            whole.push(path.clone());
            continue;
        }
        let test = retain_spans(raw, test_spans(&code, &text, predicate));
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
            whole.extend(test_modules(&path, raw, raw).filter(|child| !production.contains(child)));
            found.insert(path, raw.clone());
        }
    }
    found
}

/// Production source with test-only files and items blanked, preserving byte offsets.
pub fn production_code(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let tests = test_code(files);
    files
        .iter()
        .map(|(path, raw)| {
            let Some(test) = tests.get(path) else {
                return (path.clone(), raw.clone());
            };
            let mut production = raw.clone().into_bytes();
            for (at, byte) in test.bytes().enumerate() {
                if !byte.is_ascii_whitespace() {
                    production[at] = b' ';
                }
            }
            (
                path.clone(),
                String::from_utf8(production).expect("masking keeps UTF-8"),
            )
        })
        .collect()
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

/// Service readers can live in targets omitted from default unit tests.
pub(crate) fn service_roots(
    target: &str,
    manifest: Option<&str>,
    files: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    target_config(target, manifest, files, false).prod_roots
}

fn target_config(
    target: &str,
    manifest: Option<&str>,
    files: &BTreeMap<String, String>,
    unit_tests: bool,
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
            let enabled = !unit_tests
                || (required_features_met(bin, &defaults)
                    && bin.get("test").and_then(toml::Value::as_bool) != Some(false));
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
    if !unit_tests || lib_test {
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
    if unit_tests && autotests {
        let tests_prefix = format!("{target}/tests/");
        for path in files.keys() {
            if is_auto_entry(path, &tests_prefix) && !disabled_tests.contains(path) {
                enabled_tests.insert(path.clone());
            }
        }
    }
    if unit_tests && manifest.is_none() && prod_roots.is_empty() {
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

/// A module instance in a unit test build, with byte offsets and lines preserved.
#[derive(PartialEq, Eq)]
pub(crate) struct UnitTestView {
    pub(crate) path: String,
    pub(crate) test: String,
    pub(crate) active_full: String,
    /// The declaring module's view index and the declaration's byte offset in it.
    pub(crate) parent: Option<(usize, usize)>,
}

impl UnitTestView {
    fn has_ancestor(views: &[Self], mut parent: Option<(usize, usize)>, path: &str) -> bool {
        while let Some((index, _)) = parent {
            let view = &views[index];
            if view.path == path {
                return true;
            }
            parent = view.parent;
        }
        false
    }
}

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
        let mut non_prod = cfg_item_spans(&code, &text, non_prod_cfg);
        non_prod.extend(test_fn_spans(&code));
        let prod_only = mask(&code, &non_prod);
        for (child, _) in modules(&path, &prod_only, raw, roots.contains(&path)) {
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
) -> Vec<UnitTestView> {
    let mut pending: Vec<_> = cfg
        .prod_roots
        .iter()
        .map(|path| (path.clone(), false, None))
        .collect();
    pending.extend(
        cfg.enabled_tests
            .iter()
            .map(|path| (path.clone(), true, None)),
    );
    let mut views = Vec::new();
    while let Some((path, whole, parent)) = pending.pop() {
        let Some(raw) = files.get(&path) else {
            continue;
        };
        // A source can be mounted by multiple declarations. Keep each scope,
        // and stop following a path only when an invalid declaration cycles.
        if UnitTestView::has_ancestor(&views, parent, &path) {
            continue;
        }
        let (text, code) = strip_comments(raw);
        let excluded = excluded_unit_spans(&code, &text, defaults, os, arch);
        let active_full = mask(raw, &excluded);
        if active_full.trim().is_empty() {
            continue;
        }
        let unit_cfg = |expr: &str| {
            compiled_under_test(expr, &[], os, arch)
                || compiled_under_test(expr, defaults, os, arch)
        };
        let whole = whole || file_cfg(&code, &text, unit_cfg);
        let test = if whole {
            active_full.clone()
        } else {
            let mut spans = cfg_item_spans(&code, &text, unit_cfg);
            spans.extend(test_fn_spans(&code));
            mask(&retain_spans(raw, spans), &excluded)
        };
        let is_root = parent.is_none() || cfg.prod_roots.contains(&path);
        let test_children: BTreeSet<_> = modules(&path, &test, raw, is_root)
            .into_iter()
            .map(|(_, offset)| offset)
            .collect();
        // Walk only declarations active for this unit build. A file declared in
        // test code inherits that designation from its parent.
        for (child, offset) in modules(&path, &active_full, raw, is_root) {
            let whole = test_children.contains(&offset);
            pending.push((child, whole, Some((views.len(), offset))));
        }
        views.push(UnitTestView {
            path,
            test,
            active_full,
            parent,
        });
    }
    views
}

fn unit_test_code_for_target(
    target: &str,
    files: &BTreeMap<String, String>,
    manifest: Option<&str>,
) -> Vec<Vec<UnitTestView>> {
    let cfg = target_config(target, manifest, files, true);
    let defaults: Vec<&str> = cfg.default_features.iter().map(String::as_str).collect();
    let mut found = Vec::new();
    for &(os, arch) in TARGETS {
        let views = unit_test_code_for_target_platform(&cfg, &defaults, files, os, arch);
        if !found.contains(&views) {
            found.push(views);
        }
    }
    found
}

/// The distinct module trees of supported unit builds, including the parent scopes
/// of files with unit-tier test code.
/// Inactive `#[cfg(...)]` / `#![cfg(...)]` gates under default features and `Cargo.toml`
/// `[[test]]` entries gated by `required-features` are excluded.
pub(crate) fn unit_test_code<'a>(
    files: &'a BTreeMap<String, String>,
    manifests: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = Vec<UnitTestView>> + 'a {
    let mut by_target: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for (path, text) in files {
        if let Some(target) = rust_target(path) {
            by_target
                .entry(target)
                .or_default()
                .insert(path.clone(), text.clone());
        }
    }
    by_target
        .into_iter()
        .flat_map(move |(target, target_files)| {
            let manifest = manifests.get(target).map(String::as_str);
            unit_test_code_for_target(target, &target_files, manifest)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_roots_include_targets_outside_default_unit_tests() {
        let manifest = Some(
            r#"
            [package]
            name = "demo"
            autobins = false
            [lib]
            path = "src/root.rs"
            test = false
            [[bin]]
            name = "worker"
            path = "src/worker.rs"
            required-features = ["worker"]
        "#,
        );
        let files = ["root", "worker", "lib", "main"]
            .into_iter()
            .map(|name| (format!("units/demo/src/{name}.rs"), String::new()))
            .collect();
        assert_eq!(
            service_roots("units/demo", manifest, &files),
            BTreeSet::from([
                "units/demo/src/root.rs".into(),
                "units/demo/src/worker.rs".into()
            ])
        );
        assert!(
            target_config("units/demo", manifest, &files, true)
                .prod_roots
                .is_empty()
        );
    }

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
