//! Resolve service records from explicit entry points. Index declarations first
//! so that a new child in a separate file needs no inventory row to be found.
use super::{Readers, literal};
use crate::test_code::ALL_PRODUCTION_TARGETS;
use std::collections::{BTreeMap, BTreeSet};
use syn::{
    Attribute, Fields, GenericArgument, Item, Meta, PathArguments, Token, Type,
    punctuated::Punctuated,
};

#[derive(Default)]
struct Serde {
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
    items: BTreeMap<String, Vec<Item>>,
    paths: Readers,
    constants: Readers,
    associated: Readers,
    // A conditional binding only hides outer names where it exists.
    coverage: BTreeMap<(String, String), u64>,
    imports: BTreeMap<(String, String), BTreeSet<String>>,
    pub collisions: BTreeSet<String>,
    index: BTreeMap<(String, String), BTreeSet<String>>,
    stack: BTreeSet<String>,
    visited: BTreeSet<(String, String)>,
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

fn coverage(attrs: &[Attribute]) -> u64 {
    attrs
        .iter()
        .fold(ALL_PRODUCTION_TARGETS, |mask, attr| match &attr.meta {
            Meta::List(list) if list.path.is_ident("cfg") => {
                mask & crate::test_code::production_targets(&list.tokens.to_string())
            }
            _ => mask,
        })
}

impl Records {
    pub fn binding(&mut self, scope: &str, name: &syn::Ident, attrs: &[Attribute]) {
        self.cover(scope, &name.to_string(), coverage(attrs));
    }

    fn cover(&mut self, scope: &str, name: &str, targets: u64) {
        *self
            .coverage
            .entry((scope.into(), name.into()))
            .or_default() |= targets;
    }

    fn definite(&self, scope: &str, name: &str) -> bool {
        self.coverage
            .get(&(scope.into(), name.into()))
            .is_none_or(|mask| *mask == ALL_PRODUCTION_TARGETS)
    }

    pub fn associated_constant(&mut self, scope: &str, id: &syn::Ident, key: String) {
        self.associated
            .entry(Kind::Constant.id(scope, &id.to_string()))
            .or_default()
            .insert(key);
    }

    pub fn constant(&mut self, scope: &str, id: &syn::Ident, key: String) {
        let name = id.to_string();
        let binding = Kind::Constant.id(scope, &name);
        if !scope.contains('#') {
            self.paths
                .entry(Kind::Constant.id(&logical(scope), &name))
                .or_default()
                .insert(binding.clone());
        }
        self.constants.entry(binding).or_default().insert(key);
    }

    pub fn keys(&mut self, scope: &str, path: &syn::Path) -> BTreeSet<String> {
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
                    return values.clone();
                }
                let Some((outer, _)) = current.rsplit_once('#') else {
                    break;
                };
                current = outer;
            }
        }
        self.lookup(scope, path, Kind::Constant)
            .into_iter()
            .flat_map(|id| self.constants.get(&id).into_iter().flatten().cloned())
            .collect()
    }

    pub fn add(&mut self, module: &str, id: &syn::Ident, item: &Item) {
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
        self.items.entry(reader).or_default().push(item.clone());
    }

    // Store import targets in Rust module coordinates. Keep the lexical
    // scope separately so a function's imports do not affect its siblings.
    pub fn import(&mut self, scope: &str, item: &syn::ItemUse) {
        self.use_tree(scope, None, &item.tree, coverage(&item.attrs));
    }

    fn use_tree(&mut self, scope: &str, prefix: Option<&str>, tree: &syn::UseTree, targets: u64) {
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
        self.cover(scope, &alias, targets);
        self.imports
            .entry((scope.into(), alias))
            .or_default()
            .insert(target);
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
    ) -> BTreeSet<String> {
        let Some(bases) = self.imports.get(&(scope.into(), alias.into())).cloned() else {
            return BTreeSet::new();
        };
        // A single alias can name different readers on different targets.
        bases
            .into_iter()
            .filter_map(|base| {
                let target = if suffix.is_empty() {
                    base
                } else {
                    format!("{base}/{}", suffix.join("/"))
                };
                self.select(scope, &target, kind)
            })
            .collect()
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
    fn lookup(&mut self, module: &str, path: &syn::Path, kind: Kind) -> BTreeSet<String> {
        let parts: Vec<_> = path.segments.iter().map(|p| p.ident.to_string()).collect();
        let Some((first, rest)) = parts.split_first() else {
            return BTreeSet::new();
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
                            return BTreeSet::new();
                        };
                        base = parent.into()
                    }
                    other => base = format!("{base}/{other}"),
                }
            }
            return self.select(module, &base, kind).into_iter().collect();
        }
        let mut found = BTreeSet::new();
        loop {
            let mut direct = self.imported(scope, first, rest, kind);
            if rest.is_empty() {
                let id = kind.id(scope, first);
                if match kind {
                    Kind::Record => self.items.contains_key(&id),
                    Kind::Constant => self.constants.contains_key(&id),
                } {
                    direct.insert(id);
                }
            } else if !scope.contains('#') {
                let target = format!("{}/{}", logical(scope), parts.join("/"));
                if let Some(local) = self.select(scope, &target, kind) {
                    direct.insert(local);
                }
            }
            if !direct.is_empty() {
                found.extend(direct);
                if self.definite(scope, first) {
                    return found;
                }
            }
            let glob = self.imported(scope, "*", &parts, kind);
            if !glob.is_empty() {
                found.extend(glob);
                if self.definite(scope, "*") {
                    return found;
                }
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
            return targets.clone();
        }
        found
    }

    pub fn resolve(&mut self, module: &str, ty: &Type, prefix: &mut String) -> BTreeSet<String> {
        let Type::Path(t) = ty else {
            return BTreeSet::new();
        };
        let Some(last) = t.path.segments.last() else {
            return BTreeSet::new();
        };
        if let PathArguments::AngleBracketed(args) = &last.arguments {
            match last.ident.to_string().as_str() {
                "Vec" | "Map" | "BTreeMap" | "HashMap" => *prefix = join(prefix, "*"),
                "Box" | "Option" | "Arc" => (),
                _ => return BTreeSet::new(),
            }
            let Some(GenericArgument::Type(inner)) = args.args.last() else {
                return BTreeSet::new();
            };
            return self.resolve(module, inner, prefix);
        }
        self.lookup(module, &t.path, Kind::Record)
    }

    fn fields(
        &mut self,
        reader: &str,
        prefix: &str,
        fields: &Fields,
        rule: Option<&str>,
        actual: &mut Readers,
    ) -> syn::Result<()> {
        let module = reader.split_once(':').unwrap().0;
        for field in fields {
            let info = serde(&field.attrs)?;
            if info.skip || super::test_only(&field.attrs) {
                continue;
            }
            let mut paths = vec![prefix.to_string()];
            if !info.flatten
                && let Some(id) = &field.ident
            {
                paths.clear();
                let name = info.rename.unwrap_or_else(|| spelling(id, rule, false));
                for key in std::iter::once(name).chain(info.aliases) {
                    let path = join(prefix, &key);
                    actual
                        .entry(reader.into())
                        .or_default()
                        .insert(path.clone());
                    paths.push(path);
                }
            }
            for mut path in paths {
                for child in self.resolve(module, &field.ty, &mut path) {
                    let suffix = reader.find('[').map_or("", |at| &reader[at..]);
                    self.walk(&format!("{child}{suffix}"), &path, actual)?;
                }
            }
        }
        Ok(())
    }

    pub fn walk(&mut self, reader: &str, prefix: &str, actual: &mut Readers) -> syn::Result<()> {
        let id = reader.split('[').next().unwrap();
        if self.stack.contains(id) || !self.visited.insert((reader.into(), prefix.into())) {
            return Ok(());
        }
        self.stack.insert(id.into());
        let records = self.items.get(id).cloned().unwrap_or_default();
        if id.contains('#') && records.len() > 1 {
            self.collisions
                .insert(format!("ambiguous local service reader {id}"));
        }
        for record in records {
            self.declaration(reader, prefix, actual, record)?;
        }
        self.stack.remove(id);
        Ok(())
    }

    fn declaration(
        &mut self,
        reader: &str,
        prefix: &str,
        actual: &mut Readers,
        record: Item,
    ) -> syn::Result<()> {
        let info = match &record {
            Item::Struct(s) => serde(&s.attrs)?,
            Item::Enum(e) => serde(&e.attrs)?,
            _ => return Ok(()),
        };
        if let Some(ty) = info.from {
            let id = reader.split('[').next().unwrap();
            let mut path = prefix.to_string();
            for child in self.resolve(id.split_once(':').unwrap().0, &ty, &mut path) {
                self.walk(&format!("{child}{}", &reader[id.len()..]), &path, actual)?;
            }
            return Ok(());
        }
        match record {
            Item::Struct(s) => self.fields(
                reader,
                prefix,
                &s.fields,
                info.rename_all.as_deref(),
                actual,
            )?,
            Item::Enum(e) => {
                if let Some(tag) = &info.tag {
                    actual
                        .entry(reader.into())
                        .or_default()
                        .insert(join(prefix, tag));
                }
                for v in e.variants {
                    let attr = serde(&v.attrs)?;
                    if attr.skip || super::test_only(&v.attrs) {
                        continue;
                    }
                    let kind = attr
                        .rename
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
                        actual
                            .entry(branch.clone())
                            .or_default()
                            .insert(path.clone());
                    }
                    self.fields(
                        &branch,
                        &path,
                        &v.fields,
                        attr.rename_all
                            .as_deref()
                            .or(info.rename_all_fields.as_deref()),
                        actual,
                    )?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}
