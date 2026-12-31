//! Compare service settings with their readers in the tree under review.
//! No service files, installation or running services are needed.
use crate::{
    finding::{Finding, Report},
    source::Source,
};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use syn::{Expr, Fields, Item, Lit, Meta, Token, punctuated::Punctuated};

const LIST: &str = "units/checks/settings.tsv";
const RULE: &str = "service-setting";

type Readers = BTreeMap<String, BTreeSet<String>>;

fn inventory(
    path: &str,
    text: &str,
    readers: &mut Readers,
    seen: &mut BTreeSet<(String, String)>,
    out: &mut Report,
) {
    for (i, line) in text.lines().enumerate() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let columns: Vec<_> = line.split('\t').map(str::trim).collect();
        let bad = |why| Finding::new(RULE, path, why).at(i + 1);
        let [unit, name, _, source, live, reason, reader] = columns.as_slice() else {
            out.push(bad("expected seven tab-separated columns"));
            continue;
        };
        if columns.contains(&"")
            || !matches!(*source, "service" | "rules" | "repository" | "constant")
            || !(matches!(*live, "yes" | "no") || (*live == "file" && *source == "service"))
            || !reason.split_once(':').is_some_and(|(kind, why)| {
                matches!(
                    kind,
                    "move"
                        | "rights"
                        | "keys"
                        | "hub"
                        | "receiver"
                        | "inline"
                        | "retired"
                        | "rules"
                ) && !why.trim().is_empty()
            })
        {
            out.push(bad(
                "give the unit, setting, default, source, live status, reason and reader",
            ));
            continue;
        }
        if !seen.insert((reader.to_string(), name.to_string())) {
            out.push(bad("duplicate setting for this reader"));
        }
        if *source == "service" {
            if !reader.split_once('/').is_some_and(|(owner, rest)| {
                (owner == *unit || owner == "kit") && rest.contains(':')
            }) {
                out.push(bad("expected unit/module:Type of the service reader"));
                continue;
            }
            readers
                .entry(reader.to_string())
                .or_default()
                .insert(name.rsplit('.').next().unwrap().to_string());
        }
    }
}

fn literal(expr: &Expr) -> Option<String> {
    if let Expr::Lit(value) = expr
        && let Lit::Str(s) = &value.lit
    {
        Some(s.value())
    } else {
        None
    }
}

fn fields_of(fields: &Fields, names: &mut BTreeSet<String>) -> syn::Result<()> {
    'field: for field in fields {
        let Some(id) = &field.ident else { continue };
        let mut name = id.to_string();
        for attr in field.attrs.iter().filter(|a| a.path().is_ident("serde")) {
            for meta in attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
                if meta.path().is_ident("skip") || meta.path().is_ident("skip_deserializing") {
                    continue 'field;
                }
                if let Meta::NameValue(pair) = &meta
                    && pair.path.is_ident("alias")
                    && let Some(alias) = literal(&pair.value)
                {
                    names.insert(alias);
                }
                if let Meta::NameValue(pair) = meta
                    && pair.path.is_ident("rename")
                    && let Some(value) = literal(&pair.value)
                {
                    name = value;
                }
            }
        }
        names.insert(name);
    }
    Ok(())
}

// Roles uses descriptors instead of a deserialized struct.
fn setting_name(item: &syn::ItemConst) -> Option<String> {
    let Expr::Struct(value) = &*item.expr else {
        return literal(&item.expr);
    };
    value.fields.iter().find_map(|f| match &f.member {
        syn::Member::Named(id) if id == "name" => literal(&f.expr),
        _ => None,
    })
}

fn settings_root(item: &syn::ItemStruct) -> bool {
    if !["Settings", "Config", "Options", "Tuning"]
        .iter()
        .any(|name| item.ident == *name)
    {
        return false;
    }
    item.attrs
        .iter()
        .filter(|a| a.path().is_ident("derive"))
        .any(|a| {
            a.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
                .is_ok_and(|paths| {
                    paths
                        .iter()
                        .any(|p| p.segments.last().is_some_and(|s| s.ident == "Deserialize"))
                })
        })
}

fn descriptor(item: &syn::ItemConst) -> bool {
    let syn::Type::Path(t) = &*item.ty else {
        return false;
    };
    ["Wait", "Count", "Switch"]
        .iter()
        .any(|name| t.path.is_ident(*name))
}

fn inspect(module: &str, text: &str, readers: &Readers, actual: &mut Readers) -> syn::Result<()> {
    for item in syn::parse_file(text)?.items {
        match item {
            Item::Struct(s) => {
                let reader = format!("{module}:{}", s.ident);
                if readers.contains_key(&reader) || settings_root(&s) {
                    fields_of(&s.fields, actual.entry(reader).or_default())?;
                }
            }
            Item::Enum(e) => {
                let reader = format!("{module}:{}", e.ident);
                if readers.contains_key(&reader) {
                    for variant in e.variants {
                        fields_of(&variant.fields, actual.entry(reader.clone()).or_default())?;
                    }
                }
            }
            Item::Const(c) => {
                let reader = format!("{module}:@{}", c.ident);
                if (readers.contains_key(&reader) || descriptor(&c))
                    && let Some(name) = setting_name(&c)
                {
                    actual.entry(reader).or_default().insert(name);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn check(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<()> {
    // A unit can add a reader and its inventory row in the same one-area change.
    let mut readers = Readers::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        if path == "kit/settings.tsv"
            || path
                .strip_prefix("units/")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(_, file)| file == "settings.tsv")
        {
            inventory(
                path,
                &head.read(path)?.unwrap_or_default(),
                &mut readers,
                &mut seen,
                out,
            );
        }
    }
    let modules: BTreeSet<_> = readers
        .keys()
        .filter_map(|r| r.split_once(':').map(|p| p.0))
        .collect();
    let mut actual = Readers::new();
    for path in paths {
        let Some(source) = path.strip_suffix(".rs") else {
            continue;
        };
        let Some((unit, file)) = source
            .strip_prefix("units/")
            .unwrap_or(source)
            .split_once("/src/")
        else {
            continue;
        };
        if unit.contains('/') || unit == "checks" || (!path.starts_with("units/") && unit != "kit")
        {
            continue;
        }
        let module = format!("{unit}/{file}");
        let Some(text) = head.read(path)? else {
            continue;
        };
        if !modules.contains(module.as_str())
            && !crate::rust_source::re!(
                r"\bstruct\s+(Settings|Config|Options|Tuning)\b|:\s*(Wait|Count|Switch)\s*="
            )
            .is_match(&text)
        {
            continue;
        }
        if let Err(error) = inspect(&module, &text, &readers, &mut actual) {
            out.push(Finding::new(
                RULE,
                path,
                format!("cannot read settings: {error}"),
            ));
        }
    }
    for (reader, names) in &actual {
        for name in names {
            if !readers.get(reader).is_some_and(|set| set.contains(name)) {
                out.push(Finding::new(
                    RULE,
                    LIST,
                    format!("list {reader} field {name} with its default and reason"),
                ));
            }
        }
    }
    for (reader, names) in &readers {
        for name in names {
            if !actual.get(reader).is_some_and(|set| set.contains(name)) {
                out.push(
                    Finding::new(RULE, LIST, format!("no field {name} in {reader}")).advisory(),
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn findings(source: &str, list: &str) -> Vec<Finding> {
        let head = Mem::new([(LIST, list), ("units/demo/src/main.rs", source)]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        out.findings().to_vec()
    }

    const SOURCE: &str = r#"#[derive(serde::Deserialize)]
        struct Settings {
            #[serde(default, rename="poll_ms")] poll: Option<u32>,
            #[serde(skip)] cache: Cache,
        }"#;
    const ROW: &str = "demo\tpoll_ms\t100\tservice\tno\tmove: polling interval\tdemo/main:Settings";

    #[test]
    fn requires_a_reason_even_for_an_optional_setting() {
        assert!(findings(SOURCE, ROW).is_empty());
        assert!(findings(SOURCE, "")[0].message.contains("poll_ms"));
        assert!(!findings(SOURCE, &ROW.replace("polling interval", "")).is_empty());
        assert!(!findings(SOURCE, &ROW.replace("service", "rules")).is_empty());
        assert!(!findings(SOURCE, &format!("{ROW}\n{ROW}")).is_empty());
    }

    #[test]
    fn catches_aliases_in_new_readers_but_ignores_unrelated_records() {
        let findings = findings(
            r#"
            #[derive(Deserialize)] struct Event { when: u32 }
            #[derive(Deserialize)] struct Config {
                #[serde(alias="old")] new: u32,
                #[serde(skip_deserializing)] ignored: u32,
            }"#,
            "",
        );
        assert_eq!(findings.len(), 2);
        assert!(findings[0].message.contains("field new"));
        assert!(findings[1].message.contains("field old"));
    }

    #[test]
    fn unit_rows_and_named_descriptors_are_checked() {
        let head = Mem::new([
            ("units/demo/settings.tsv", ROW),
            ("units/demo/src/main.rs", SOURCE),
            (
                "units/roles/src/limits.rs",
                r#"const NEXT: Wait = Wait { name: "next", default: 5 };"#,
            ),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 1);
        assert!(out.findings()[0].message.contains("next"));
    }

    #[test]
    fn checks_nested_readers_and_stale_entries() {
        let row = ROW
            .replace("Settings", "Waits")
            .replace("poll_ms", "waits.poll_ms");
        let result = findings("struct Waits { pub(crate) next: u32 }", &row);
        assert_eq!(result.len(), 2);
        assert!(result[0].message.contains("next"));
        assert!(result[1].message.contains("poll_ms"));
    }
}
