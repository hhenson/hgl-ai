//! Attach documentation to discovered paths only. A note cannot create a setting.
use super::{LIST, RULE, literal};
use crate::finding::{Finding, Report};
use std::collections::BTreeMap;
use syn::{Attribute, Expr, Lit, Meta, Type};

pub(super) type Key = (String, String);

#[derive(Default)]
pub(super) struct Discovered {
    pub fields: BTreeMap<Key, Vec<Setting>>,
    pub notes: BTreeMap<Key, String>,
}

impl Discovered {
    pub fn module(&mut self, module: &str, attrs: &[Attribute], out: &mut Report) {
        for line in docs(attrs) {
            let Some((target, note)) = line
                .trim()
                .strip_prefix("setting ")
                .and_then(|s| s.split_once(": "))
            else {
                continue;
            };
            if let Some((reader, name)) = target.split_once(' ') {
                let key = (format!("{module}:{reader}"), name.into());
                if self.notes.insert(key, note.into()).is_some() {
                    out.push(Finding::new(
                        RULE,
                        LIST,
                        format!("duplicate setting note for {module}:{target}"),
                    ));
                }
            }
        }
    }

    pub fn add(&mut self, reader: &str, name: String, setting: Setting) {
        self.fields
            .entry((reader.into(), name))
            .or_default()
            .push(setting);
    }
}

fn docs(attrs: &[Attribute]) -> impl Iterator<Item = String> + '_ {
    attrs.iter().filter_map(|a| match &a.meta {
        Meta::NameValue(m) if m.path.is_ident("doc") => literal(&m.value),
        _ => None,
    })
}

#[derive(Clone)]
pub(super) struct Setting {
    default: String,
    live: &'static str,
    pub note: Option<String>,
}

impl Setting {
    pub fn new(attrs: &[Attribute], default: &str, live: &'static str) -> Self {
        let note =
            docs(attrs).find_map(|s| s.trim().strip_prefix("setting:").map(|s| s.trim().into()));
        Self {
            default: default.into(),
            live,
            note,
        }
    }

    pub fn field(field: &syn::Field, default: Option<&str>) -> Self {
        let ty = match &field.ty {
            Type::Path(t) => t.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        };
        let fallback = match (default, ty.as_deref()) {
            (Some(func), _) if !func.is_empty() => func,
            (_, Some("Option")) => "none",
            (None, _) => "required",
            (_, Some("bool")) => "false",
            (_, Some("Vec" | "String" | "HashMap" | "BTreeMap" | "HashSet" | "BTreeSet")) => {
                "empty"
            }
            (
                _,
                Some(
                    "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize",
                ),
            ) => "0",
            _ => "type default",
        };
        Self::new(&field.attrs, fallback, "no")
    }

    pub fn row(&self, reader: &str, name: &str, note: &str) -> String {
        let owner = reader.split_once('/').unwrap().0;
        // Only the optional prefix is delimited. The explanation is free text.
        let mut parts = note.splitn(3, '|').map(str::trim);
        // A default such as rules::LIMIT starts with a path separator, not a tag.
        let qualified = note
            .split_once(':')
            .is_some_and(|(_, tail)| tail.starts_with(':'));
        let (unit, default, live, reason) = if !qualified && super::valid_reason(note) {
            (owner, "-", "-", note)
        } else if let (Some(first), Some(second), Some(rest)) =
            (parts.next(), parts.next(), parts.next())
        {
            if super::valid_reason(rest) {
                (owner, first, second, rest)
            } else if let Some((live, reason)) = rest.split_once('|') {
                (first, second, live.trim(), reason.trim())
            } else {
                (owner, first, second, rest)
            }
        } else {
            (owner, "-", "-", "")
        };
        let default = if default == "-" {
            &self.default
        } else {
            default
        };
        let live = if live == "-" { self.live } else { live };
        format!("{unit}\t{name}\t{default}\tservice\t{live}\t{reason}\t{reader}")
    }
}

pub(super) fn scalar(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(value) => match &value.lit {
            Lit::Int(n) => Some(n.base10_digits().into()),
            Lit::Bool(b) => Some(b.value.to_string()),
            _ => literal(expr),
        },
        Expr::Path(p) => p.path.get_ident().map(ToString::to_string),
        _ => None,
    }
}
