//! Resolve service records from explicit entry points. Index declarations first
//! so that a new child in a separate file needs no inventory row to be found.
use super::{Readers, literal};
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

impl Records {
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
    pub fn import(&mut self, scope: &str, tree: &syn::UseTree) {
        self.use_tree(scope, None, tree);
    }

    fn use_tree(&mut self, scope: &str, prefix: Option<&str>, tree: &syn::UseTree) {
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
                return self.use_tree(scope, Some(&next), &p.tree);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.use_tree(scope, prefix, item);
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
            .insert(target);
    }

    fn select(&mut self, scope: &str, path: &str) -> Option<String> {
        let (parent, name) = path.rsplit_once('/')?;
        let choices = self.paths.get(&format!("{parent}:{name}"))?;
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

    fn imported(&mut self, module: &str, parts: &[String]) -> Option<String> {
        let mut scope = module;
        loop {
            for alias in [parts[0].as_str(), "*"] {
                let Some(bases) = self.imports.get(&(scope.into(), alias.into())).cloned() else {
                    continue;
                };
                let suffix = if alias == "*" { parts } else { &parts[1..] };
                let mut matches = BTreeSet::new();
                for base in bases {
                    let target = if suffix.is_empty() {
                        base
                    } else {
                        format!("{base}/{}", suffix.join("/"))
                    };
                    if let Some(reader) = self.select(module, &target) {
                        matches.insert(reader);
                    }
                }
                if matches.len() > 1 {
                    self.collisions
                        .insert(format!("ambiguous import {} in {scope}", parts.join("::")));
                    return None;
                }
                if let Some(reader) = matches.pop_first() {
                    return Some(reader);
                }
            }
            scope = scope.rsplit_once('#')?.0;
        }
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

    fn local(&self, scope: &str, name: &str) -> Option<String> {
        let mut current = scope;
        loop {
            let reader = format!("{current}:{name}");
            if self.items.contains_key(&reader) {
                return Some(reader);
            }
            current = current.rsplit_once('#')?.0;
        }
    }

    pub fn resolve(&mut self, module: &str, ty: &Type, prefix: &mut String) -> Option<String> {
        let Type::Path(t) = ty else { return None };
        let last = t.path.segments.last()?;
        let name = last.ident.to_string();
        if let PathArguments::AngleBracketed(args) = &last.arguments {
            match name.as_str() {
                "Vec" | "Map" | "BTreeMap" | "HashMap" => *prefix = join(prefix, "*"),
                "Box" | "Option" | "Arc" => (),
                _ => return None,
            }
            let GenericArgument::Type(inner) = args.args.last()? else {
                return None;
            };
            return self.resolve(module, inner, prefix);
        }
        let unit = module.split('/').next()?;
        let parts: Vec<_> = t
            .path
            .segments
            .iter()
            .map(|p| p.ident.to_string())
            .collect();
        if t.path.segments.len() == 1 {
            if let Some(reader) = self.local(module, &name) {
                return Some(reader);
            }
            if let Some(reader) = self.imported(module, &parts) {
                return Some(reader);
            }
            let targets = self.index.get(&(unit.into(), name))?;
            return (targets.len() == 1).then(|| targets.first().unwrap().clone());
        }
        if let Some(reader) = self.imported(module, &parts) {
            return Some(reader);
        }
        let mut base = logical(module.split('#').next()?);
        for part in t.path.segments.iter().take(t.path.segments.len() - 1) {
            match part.ident.to_string().as_str() {
                "crate" => base = unit.to_string(),
                "self" => (),
                "super" => base = base.rsplit_once('/')?.0.into(),
                other => base = format!("{base}/{other}"),
            }
        }
        self.select(module, &format!("{base}/{name}"))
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
                if let Some(child) = self.resolve(module, &field.ty, &mut path) {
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
            if let Some(child) = self.resolve(id.split_once(':').unwrap().0, &ty, &mut path) {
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
