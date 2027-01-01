//! Resolve service records from explicit entry points. Index declarations first
//! so that a new child in a separate file needs no inventory row to be found.
use super::{
    Readers, literal,
    metadata::{Discovered, Setting},
};
use crate::test_code::ALL_PRODUCTION_TARGETS;
use std::collections::{BTreeMap, BTreeSet};
use syn::{
    Attribute, Fields, GenericArgument, Item, Meta, PathArguments, Token, Type,
    punctuated::Punctuated,
};

#[derive(Default)]
struct Serde {
    default: Option<String>,
    rename: Option<String>,
    rename_all: Option<String>,
    rename_all_fields: Option<String>,
    aliases: Vec<String>,
    tag: Option<String>,
    content: Option<String>,
    from: Option<Type>,
    skip: bool,
    flatten: bool,
}

fn serde(attrs: &[Attribute]) -> syn::Result<Serde> {
    let mut info = Serde::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        for meta in attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
            let key = meta.path();
            info.skip |= key.is_ident("skip") || key.is_ident("skip_deserializing");
            info.flatten |= key.is_ident("flatten");
            let value = match &meta {
                Meta::NameValue(p) => literal(&p.value),
                Meta::List(list) => list
                    .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?
                    .iter()
                    .find_map(|m| match m {
                        Meta::NameValue(p) if p.path.is_ident("deserialize") => literal(&p.value),
                        _ => None,
                    }),
                _ => None,
            };
            if key.is_ident("default") {
                info.default = Some(value.unwrap_or_default());
                continue;
            }
            let Some(value) = value else { continue };
            match key.get_ident().map(ToString::to_string).as_deref() {
                Some("alias") => info.aliases.push(value),
                Some("rename") => info.rename = Some(value),
                Some("rename_all") => info.rename_all = Some(value),
                Some("rename_all_fields") => info.rename_all_fields = Some(value),
                Some("content") => info.content = Some(value),
                Some("from" | "try_from") => info.from = Some(syn::parse_str(&value)?),
                Some("tag") => info.tag = Some(value),
                _ => {}
            }
        }
    }
    Ok(info)
}

fn spelling(id: &syn::Ident, rule: Option<&str>, variant: bool) -> String {
    let raw = id.to_string();
    let name = raw.trim_start_matches("r#");
    let snake = if variant {
        let mut s = String::new();
        for (i, c) in name.char_indices() {
            if i != 0 && c.is_uppercase() {
                s.push('_');
            }
            s.push(c.to_ascii_lowercase());
        }
        s
    } else {
        name.to_string()
    };
    match rule.unwrap_or_default() {
        "lowercase" => name.to_ascii_lowercase(),
        "UPPERCASE" => name.to_ascii_uppercase(),
        "snake_case" => snake,
        "SCREAMING_SNAKE_CASE" => snake.to_ascii_uppercase(),
        "kebab-case" => snake.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => snake.to_ascii_uppercase().replace('_', "-"),
        "camelCase" | "PascalCase" => {
            let mut result = String::new();
            let mut upper = true;
            for c in name.chars() {
                if c != '_' {
                    result.push(if upper { c.to_ascii_uppercase() } else { c });
                }
                upper = c == '_';
            }
            if rule == Some("camelCase")
                && let Some(first) = result.get_mut(..1)
            {
                first.make_ascii_lowercase();
            }
            result
        }
        _ => name.into(),
    }
}

pub(super) fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.into()
    } else {
        format!("{prefix}.{key}")
    }
}

#[derive(Default)]
pub(super) struct Records {
    items: BTreeMap<String, Vec<(u64, Item)>>,
    paths: Readers,
    constants: BTreeMap<String, Matches>,
    associated: BTreeMap<String, Matches>,
    // A conditional binding only hides outer names where it exists.
    coverage: BTreeMap<(String, String), Targets>,
    imports: BTreeMap<(String, String), Vec<(String, Targets)>>,
    pub collisions: BTreeSet<String>,
    index: BTreeMap<(String, String), BTreeSet<String>>,
    stack: BTreeSet<String>,
    visited: BTreeSet<(String, String, u64)>,
}

// Keep file spellings in the inventory, but look up Rust paths by module.
fn logical(module: &str) -> String {
    let mut parts = module.split('/');
    let mut path = parts.next().unwrap().to_string();
    for (i, part) in parts.enumerate() {
        if part != "mod" && !(i == 0 && matches!(part, "lib" | "main")) {
            path.push('/');
            path.push_str(part);
        }
    }
    path
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Record,
    Constant,
}

impl Kind {
    fn id(self, scope: &str, name: &str) -> String {
        match self {
            Self::Record => format!("{scope}:{name}"),
            Self::Constant => format!("{scope}:@{name}"),
        }
    }
}

type Matches = BTreeMap<String, u64>;

// Unknown features allow a binding but cannot rule out a fallback.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Targets {
    pub possible: u64,
    certain: u64,
}

impl Targets {
    // A file may have multiple parents, including both library and binary
    // roots. Propagate their union before indexing any reader. Also scan
    // standalone files, as the source set need not contain a crate root.
    pub fn files(
        files: &BTreeMap<String, String>,
        roots: &BTreeSet<String>,
    ) -> BTreeMap<String, Self> {
        let mut edges = BTreeMap::new();
        let mut reach = BTreeMap::new();
        for (path, text) in files {
            let mut children = Vec::new();
            for (child, possible, certain) in
                crate::test_code::module_targets(path, text, roots.contains(path))
            {
                if files.contains_key(&child) {
                    reach.insert(child.clone(), Self::default());
                    children.push((child, Self { possible, certain }));
                }
            }
            edges.insert(path, children);
        }
        let mut pending = Vec::new();
        for path in files.keys() {
            if crate::test_code::test_directory(path) {
                reach.insert(path.clone(), Self::default());
                continue;
            }
            if !reach.contains_key(path) || roots.contains(path) {
                reach.insert(path.clone(), Self::ALL);
                pending.push(path);
            }
        }
        while let Some(path) = pending.pop() {
            let parent = reach[path];
            for (child, targets) in &edges[path] {
                if crate::test_code::test_directory(child) {
                    continue;
                }
                let current = reach.get_mut(child).unwrap();
                let before = *current;
                current.include(parent.intersect(*targets));
                if *current != before {
                    pending.push(child);
                }
            }
        }
        reach
    }

    pub const ALL: Self = Self {
        possible: ALL_PRODUCTION_TARGETS,
        certain: ALL_PRODUCTION_TARGETS,
    };

    pub fn with(mut self, attrs: &[Attribute]) -> Self {
        for attr in attrs {
            if let Meta::List(list) = &attr.meta
                && list.path.is_ident("cfg")
            {
                let expr = list.tokens.to_string();
                self.possible &= crate::test_code::production_targets(&expr, true);
                self.certain &= crate::test_code::production_targets(&expr, false);
            }
        }
        self
    }

    fn include(&mut self, other: Self) {
        self.possible |= other.possible;
        self.certain |= other.certain;
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            possible: self.possible & other.possible,
            certain: self.certain & other.certain,
        }
    }

    fn collect(self, active: u64, id: String, found: &mut Matches) -> u64 {
        if active & self.possible != 0 {
            *found.entry(id).or_default() |= active & self.possible;
        }
        active & self.certain
    }
}

impl Records {
    pub fn binding(&mut self, scope: &str, name: &syn::Ident, targets: Targets) {
        self.coverage
            .entry((scope.into(), name.to_string()))
            .or_default()
            .include(targets);
    }

    fn available(&self, scope: &str, name: &str) -> Targets {
        self.coverage
            .get(&(scope.into(), name.into()))
            .copied()
            .unwrap_or(Targets::ALL)
    }

    fn declaration_targets(&self, id: &str) -> Targets {
        let (scope, name) = id.rsplit_once(':').unwrap();
        self.available(scope, name.trim_start_matches('@'))
    }

    pub fn associated_constant(&mut self, scope: &str, id: &syn::Ident, key: String, active: u64) {
        *self
            .associated
            .entry(Kind::Constant.id(scope, &id.to_string()))
            .or_default()
            .entry(key)
            .or_default() |= active;
    }

    pub fn constant(&mut self, scope: &str, id: &syn::Ident, key: String, active: u64) {
        let name = id.to_string();
        let binding = Kind::Constant.id(scope, &name);
        if !scope.contains('#') {
            self.paths
                .entry(Kind::Constant.id(&logical(scope), &name))
                .or_default()
                .insert(binding.clone());
        }
        *self
            .constants
            .entry(binding)
            .or_default()
            .entry(key)
            .or_default() |= active;
    }

    pub fn keys(&mut self, scope: &str, path: &syn::Path, active: u64) -> BTreeSet<String> {
        // Associated constants are not visible as bare names in methods.
        if path.segments.len() == 2 {
            let owner = &path.segments[0].ident;
            let name = path.segments[1].ident.to_string();
            let mut current = scope;
            loop {
                let target = if owner == "Self" {
                    current.to_string()
                } else {
                    format!("{current}#{owner}")
                };
                if let Some(values) = self.associated.get(&Kind::Constant.id(&target, &name)) {
                    return values
                        .iter()
                        .filter(|(_, mask)| **mask & active != 0)
                        .map(|(key, _)| key.clone())
                        .collect();
                }
                let Some((outer, _)) = current.rsplit_once('#') else {
                    break;
                };
                current = outer;
            }
        }
        self.lookup(scope, path, Kind::Constant, active)
            .into_iter()
            .flat_map(|(id, mask)| {
                self.constants
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(move |(_, m)| **m & mask != 0)
                    .map(|(k, _)| k.clone())
            })
            .collect()
    }

    pub fn add(&mut self, module: &str, id: &syn::Ident, item: &Item, targets: Targets) {
        self.binding(module, id, targets);
        let reader = format!("{module}:{id}");
        if !module.contains('#') {
            let unit = module.split('/').next().unwrap();
            self.index
                .entry((unit.into(), id.to_string()))
                .or_default()
                .insert(reader.clone());
            self.paths
                .entry(format!("{}:{id}", logical(module)))
                .or_default()
                .insert(reader.clone());
        }
        self.items
            .entry(reader)
            .or_default()
            .push((targets.possible, item.clone()));
    }

    // Store import targets in Rust module coordinates. Keep the lexical
    // scope separately so a function's imports do not affect its siblings.
    pub fn import(&mut self, scope: &str, item: &syn::ItemUse, targets: Targets) {
        self.use_tree(scope, None, &item.tree, targets);
    }

    fn use_tree(
        &mut self,
        scope: &str,
        prefix: Option<&str>,
        tree: &syn::UseTree,
        targets: Targets,
    ) {
        use syn::UseTree;
        let root = scope.split('/').next().unwrap();
        let base = prefix.unwrap_or(root);
        let (alias, target) = match tree {
            UseTree::Path(p) => {
                let current = logical(scope.split('#').next().unwrap());
                let next = match p.ident.to_string().as_str() {
                    "crate" => root.into(),
                    "self" => current,
                    "super" => prefix
                        .unwrap_or(&current)
                        .rsplit_once('/')
                        .map_or(root, |(parent, _)| parent)
                        .into(),
                    part => format!("{base}/{part}"),
                };
                return self.use_tree(scope, Some(&next), &p.tree, targets);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.use_tree(scope, prefix, item, targets);
                }
                return;
            }
            UseTree::Name(n) if n.ident == "self" => {
                (base.rsplit('/').next().unwrap().into(), base.into())
            }
            UseTree::Name(n) => (n.ident.to_string(), format!("{base}/{}", n.ident)),
            UseTree::Rename(r) => (
                r.rename.to_string(),
                if r.ident == "self" {
                    base.into()
                } else {
                    format!("{base}/{}", r.ident)
                },
            ),
            UseTree::Glob(_) => ("*".into(), base.into()),
        };

        self.imports
            .entry((scope.into(), alias))
            .or_default()
            .push((target, targets));
    }

    fn select(&mut self, scope: &str, path: &str, kind: Kind) -> Option<String> {
        let (parent, name) = path.rsplit_once('/')?;
        let choices = self.paths.get(&kind.id(parent, name))?;
        if choices.len() == 1 {
            return choices.first().cloned();
        }
        // lib.rs and main.rs are separate roots even in the same unit.
        let root = scope
            .split('#')
            .next()?
            .split('/')
            .take(2)
            .collect::<Vec<_>>()
            .join("/");
        let mut here = choices.iter().filter(|id| {
            id.starts_with(&format!("{root}:")) || id.starts_with(&format!("{root}/"))
        });
        if let Some(one) = here.next()
            && here.next().is_none()
        {
            return Some(one.clone());
        }
        self.collisions
            .insert(format!("ambiguous service path {path} in {scope}"));
        None
    }

    fn imported(
        &mut self,
        scope: &str,
        alias: &str,
        suffix: &[String],
        kind: Kind,
        active: u64,
        found: &mut Matches,
    ) -> u64 {
        let Some(bases) = self.imports.get(&(scope.into(), alias.into())).cloned() else {
            return 0;
        };
        let mut covered = 0;
        for (mut base, targets) in bases {
            if targets.possible & active == 0 {
                continue;
            }
            for part in suffix {
                base.push('/');
                base.push_str(part);
            }
            if let Some(id) = self.select(scope, &base, kind) {
                covered |= targets
                    .intersect(self.declaration_targets(&id))
                    .collect(active, id, found);
            }
        }
        covered
    }

    pub fn registered(&self, reader: &str) -> Option<String> {
        if self.items.contains_key(reader) {
            return Some(reader.to_string());
        }
        let (module, name) = reader.split_once(':')?;
        let mut local = self.items.keys().filter(|key| {
            key.starts_with(&format!("{module}#")) && key.ends_with(&format!(":{name}"))
        });
        let first = local.next()?;
        local.next().is_none().then(|| first.clone())
    }

    // Search one lexical scope at a time. An inner import can shadow an
    // enclosing declaration, and a local module wins over a glob import.
    fn lookup(&mut self, module: &str, path: &syn::Path, kind: Kind, mut active: u64) -> Matches {
        let parts: Vec<_> = path.segments.iter().map(|p| p.ident.to_string()).collect();
        let Some((first, rest)) = parts.split_first() else {
            return Matches::new();
        };
        let unit = module.split('/').next().unwrap();
        let mut scope = module;
        if matches!(first.as_str(), "crate" | "self" | "super") {
            let mut base = logical(module.split('#').next().unwrap());
            for part in &parts {
                match part.as_str() {
                    "crate" => base = unit.into(),
                    "self" => (),
                    "super" => {
                        let Some((parent, _)) = base.rsplit_once('/') else {
                            return Matches::new();
                        };
                        base = parent.into()
                    }
                    other => base = format!("{base}/{other}"),
                }
            }
            return self
                .select(module, &base, kind)
                .map(|id| (id, active))
                .into_iter()
                .collect();
        }
        let mut found = Matches::new();
        loop {
            let mut covered = self.imported(scope, first, rest, kind, active, &mut found);
            let local = if rest.is_empty() {
                let id = kind.id(scope, first);
                let exists = match kind {
                    Kind::Record => self.items.contains_key(&id),
                    Kind::Constant => self.constants.contains_key(&id),
                };
                exists.then_some(id)
            } else if !scope.contains('#') {
                self.select(
                    scope,
                    &format!("{}/{}", logical(scope), parts.join("/")),
                    kind,
                )
            } else {
                None
            };
            if let Some(id) = local {
                covered |= self
                    .available(scope, first)
                    .intersect(self.declaration_targets(&id))
                    .collect(active, id, &mut found);
            }
            active &= !covered;
            if active != 0 {
                active &= !self.imported(scope, "*", &parts, kind, active, &mut found);
            }
            if active == 0 {
                return found;
            }
            let Some((outer, _)) = scope.rsplit_once('#') else {
                break;
            };
            scope = outer;
        }
        if found.is_empty()
            && kind == Kind::Record
            && rest.is_empty()
            && let Some(targets) = self.index.get(&(unit.into(), first.clone()))
            && targets.len() == 1
        {
            return targets.iter().map(|id| (id.clone(), active)).collect();
        }
        found
    }

    pub fn resolve(
        &mut self,
        module: &str,
        ty: &Type,
        prefix: &mut String,
        active: u64,
    ) -> Matches {
        let Type::Path(t) = ty else {
            return Matches::new();
        };
        let Some(last) = t.path.segments.last() else {
            return Matches::new();
        };
        if let PathArguments::AngleBracketed(args) = &last.arguments {
            match last.ident.to_string().as_str() {
                "Vec" | "Map" | "BTreeMap" | "HashMap" => *prefix = join(prefix, "*"),
                "Box" | "Option" | "Arc" => (),
                _ => return Matches::new(),
            }
            let Some(GenericArgument::Type(inner)) = args.args.last() else {
                return Matches::new();
            };
            return self.resolve(module, inner, prefix, active);
        }
        self.lookup(module, &t.path, Kind::Record, active)
    }

    fn fields(
        &mut self,
        reader: &str,
        prefix: &str,
        fields: &Fields,
        active: u64,
        container: &Serde,
        actual: &mut Discovered,
    ) -> syn::Result<()> {
        let module = reader.split_once(':').unwrap().0;
        for field in fields {
            let active = active & Targets::ALL.with(&field.attrs).possible;
            if active == 0 {
                continue;
            }
            let info = serde(&field.attrs)?;
            if info.skip || super::test_only(&field.attrs) {
                continue;
            }
            let mut paths = vec![prefix.to_string()];
            if !info.flatten
                && let Some(id) = &field.ident
            {
                paths.clear();
                let name = info
                    .rename
                    .unwrap_or_else(|| spelling(id, container.rename_all.as_deref(), false));
                for key in std::iter::once(name).chain(info.aliases) {
                    let path = join(prefix, &key);
                    let default = info.default.as_deref().or_else(|| {
                        container.default.as_deref().map(|factory| {
                            if factory.is_empty() {
                                "type default"
                            } else {
                                factory
                            }
                        })
                    });
                    actual.add(reader, path.clone(), Setting::field(field, default));
                    paths.push(path);
                }
            }
            for mut path in paths {
                for (child, mask) in self.resolve(module, &field.ty, &mut path, active) {
                    let suffix = reader.find('[').map_or("", |at| &reader[at..]);
                    self.walk(&format!("{child}{suffix}"), &path, actual, mask)?;
                }
            }
        }
        Ok(())
    }

    pub fn walk(
        &mut self,
        reader: &str,
        prefix: &str,
        actual: &mut Discovered,
        active: u64,
    ) -> syn::Result<()> {
        let id = reader.split('[').next().unwrap();
        if self.stack.contains(id) || !self.visited.insert((reader.into(), prefix.into(), active)) {
            return Ok(());
        }
        self.stack.insert(id.into());
        let records = self.items.get(id).cloned().unwrap_or_default();
        if id.contains('#') && records.len() > 1 {
            self.collisions
                .insert(format!("ambiguous local service reader {id}"));
        }
        for (mask, record) in records {
            if active & mask != 0 {
                self.declaration(reader, prefix, actual, record, active & mask)?;
            }
        }
        self.stack.remove(id);
        Ok(())
    }

    fn declaration(
        &mut self,
        reader: &str,
        prefix: &str,
        actual: &mut Discovered,
        record: Item,
        active: u64,
    ) -> syn::Result<()> {
        let info = match &record {
            Item::Struct(s) => serde(&s.attrs)?,
            Item::Enum(e) => serde(&e.attrs)?,
            _ => return Ok(()),
        };
        if let Some(ty) = info.from {
            let id = reader.split('[').next().unwrap();
            let mut path = prefix.to_string();
            for (child, mask) in self.resolve(id.split_once(':').unwrap().0, &ty, &mut path, active)
            {
                self.walk(
                    &format!("{child}{}", &reader[id.len()..]),
                    &path,
                    actual,
                    mask,
                )?;
            }
            return Ok(());
        }
        match record {
            Item::Struct(s) => self.fields(reader, prefix, &s.fields, active, &info, actual)?,
            Item::Enum(e) => {
                if let Some(tag) = &info.tag {
                    actual.add(
                        reader,
                        join(prefix, tag),
                        Setting::new(&e.attrs, "required", "no"),
                    );
                }
                for v in e.variants {
                    let active = active & Targets::ALL.with(&v.attrs).possible;
                    if active == 0 {
                        continue;
                    }
                    let mut attr = serde(&v.attrs)?;
                    if attr.skip || super::test_only(&v.attrs) {
                        continue;
                    }
                    let kind = attr
                        .rename
                        .take()
                        .unwrap_or_else(|| spelling(&v.ident, info.rename_all.as_deref(), true));
                    let branch = match &info.tag {
                        Some(tag) => format!("{reader}[{tag}={kind}]"),
                        None => reader.into(),
                    };
                    let mut path = prefix.to_string();
                    if let Some(content) = &info.content
                        && !matches!(v.fields, Fields::Unit)
                    {
                        path = join(prefix, content);
                        actual.add(
                            &branch,
                            path.clone(),
                            Setting::new(&v.attrs, "required", "no"),
                        );
                    }
                    if attr.rename_all.is_none() {
                        attr.rename_all.clone_from(&info.rename_all_fields);
                    }
                    self.fields(&branch, &path, &v.fields, active, &attr, actual)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}
