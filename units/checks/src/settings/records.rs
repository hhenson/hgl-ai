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

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.into()
    } else {
        format!("{prefix}.{key}")
    }
}

#[derive(Default)]
pub(super) struct Records {
    pub(super) modules: BTreeMap<String, Vec<Item>>,
    pub index: BTreeMap<(String, String), BTreeSet<String>>,
    pub texts: BTreeMap<String, String>,
    stack: BTreeSet<String>,
    visited: BTreeSet<(String, String)>,
}

impl Records {
    fn resolve(&self, module: &str, ty: &Type, prefix: &mut String) -> Option<String> {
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
        let unit = module.split_once('/')?.0;
        let targets = self.index.get(&(unit.to_string(), name.clone()))?;
        let parent = t.path.segments.iter().rev().nth(1);
        let mut candidates = targets.iter().filter(|m| match parent {
            Some(p) => m.rsplit('/').next().is_some_and(|tail| p.ident == tail),
            None => m.as_str() == module,
        });
        let found = match candidates.next() {
            Some(m) if candidates.next().is_none() => m,
            None if targets.len() == 1 && parent.is_none() => targets.first()?,
            _ => return None,
        };
        Some(format!("{found}:{name}"))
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
                    self.walk(&child, &path, actual)?;
                }
            }
        }
        Ok(())
    }

    pub fn walk(&mut self, reader: &str, prefix: &str, actual: &mut Readers) -> syn::Result<()> {
        let Some((module, name)) = reader.split_once(':') else {
            return Ok(());
        };
        if self.stack.contains(reader) || !self.visited.insert((reader.into(), prefix.into())) {
            return Ok(());
        }
        if let Some(text) = self.texts.remove(module) {
            let file = syn::parse_file(&text)?;
            if super::test_only(&file.attrs) {
                return Ok(());
            }
            self.modules.insert(module.into(), file.items);
        }
        let Some(items) = self.modules.get(module) else {
            return Ok(());
        };
        self.stack.insert(reader.into());
        let record = items
            .iter()
            .find(|item| match item {
                Item::Struct(s) => s.ident == name && !super::test_only(&s.attrs),
                Item::Enum(e) => e.ident == name && !super::test_only(&e.attrs),
                _ => false,
            })
            .cloned();
        match record {
            Some(Item::Struct(s)) => {
                let info = serde(&s.attrs)?;
                self.fields(
                    reader,
                    prefix,
                    &s.fields,
                    info.rename_all.as_deref(),
                    actual,
                )?;
            }
            Some(Item::Enum(e)) => {
                let info = serde(&e.attrs)?;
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
                    self.fields(
                        &branch,
                        prefix,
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
        self.stack.remove(reader);
        Ok(())
    }
}
