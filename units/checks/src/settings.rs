//! Compare service settings with their readers in the tree under review.
//! No service files, installation or running services are needed.
use crate::{
    finding::{Finding, Report},
    source::Source,
};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use syn::{Expr, Lit, visit::Visit};
mod calls;
#[cfg(test)]
mod generation_tests;
mod metadata;
use metadata::{Discovered, Key};
mod records;
use calls::Calls;

const LIST: &str = "units/checks/settings.tsv";
const RULE: &str = "service-setting";

type Readers = BTreeMap<String, BTreeSet<String>>;

fn sidecar(path: &str, name: &str) -> bool {
    path.strip_prefix("kit/") == Some(name)
        || path
            .strip_prefix("units/")
            .and_then(|p| p.split_once('/'))
            .is_some_and(|(_, file)| file == name)
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| match &a.meta {
        syn::Meta::List(list) if a.path().is_ident("cfg") => {
            crate::test_code::requires_test(&list.tokens.to_string())
        }
        _ => a.path().segments.last().is_some_and(|p| p.ident == "test"),
    })
}

fn discover(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<Discovered> {
    let mut roots = Vec::new();
    let mut manual = Readers::new();
    let mut explicit = Vec::new();
    let mut matched = BTreeSet::new();
    for path in paths.iter().filter(|p| sidecar(p, "service-readers.tsv")) {
        for (i, line) in head.read(path)?.unwrap_or_default().lines().enumerate() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            match line.split_once('\t') {
                Some((reader, prefix))
                    if reader.contains('/')
                        && reader.contains(':')
                        && !prefix.is_empty()
                        && !prefix.contains('\t') =>
                {
                    let prefix = if prefix == "-" {
                        String::new()
                    } else {
                        prefix.to_string()
                    };
                    if reader.contains(":@") {
                        manual
                            .entry(reader.into())
                            .or_default()
                            .insert(prefix.clone());
                    }
                    explicit.push((path, i + 1, reader.to_string(), prefix));
                }
                _ => {
                    out.push(Finding::new(RULE, path, "expected reader and table prefix").at(i + 1))
                }
            }
        }
    }
    let mut records = records::Records::default();
    let mut actual = Discovered::default();
    let mut files = BTreeMap::new();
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
        if unit.contains('/')
            || unit == "checks"
            || (!path.starts_with("units/") && unit != "kit")
            || file.split('/').any(|p| p == "tests")
        {
            continue;
        }
        if let Some(text) = head.read(path)? {
            files.insert(path.clone(), text);
        }
    }
    let crates: BTreeSet<_> = files
        .keys()
        .filter_map(|path| crate::test_code::rust_target(path))
        .collect();
    let mut crate_roots = BTreeSet::new();
    for target in crates {
        let manifest = head.read(&format!("{target}/Cargo.toml"))?;
        crate_roots.extend(crate::test_code::service_roots(
            target,
            manifest.as_deref(),
            &files,
        ));
    }
    let targets = records::Targets::files(&files, &crate_roots);
    let mut calls = Calls {
        targets: records::Targets::ALL,
        matched: &mut matched,
        path: String::new(),
        scope: String::new(),
        manual: &manual,
        pending: Vec::new(),
        block: None,
        records: &mut records,
        actual: &mut actual,
        out,
        roots: &mut roots,
    };
    for (path, text) in files {
        if targets[&path].possible == 0 {
            continue;
        }
        let module = path
            .strip_prefix("units/")
            .unwrap_or(&path)
            .trim_end_matches(".rs")
            .replacen("/src/", "/", 1);
        if !crate::rust_source::re!(r"\b(struct|enum|Every|Count|Switch|Wait|load_from|const)\b")
            .is_match(&text)
            && !manual.keys().any(|r| {
                r.starts_with(&format!("{module}:@")) || r.starts_with(&format!("{module}/"))
            })
        {
            continue;
        }
        let file = match syn::parse_file(&text) {
            Ok(file) => file,
            Err(error) => {
                calls.out.push(Finding::new(
                    RULE,
                    path,
                    format!("cannot read settings: {error}"),
                ));
                continue;
            }
        };
        if test_only(&file.attrs) {
            continue;
        }
        calls.targets = targets[&path].with(&file.attrs);
        calls.actual.module(&module, &file.attrs, calls.out);
        calls.path = path;
        calls.scope = module;
        calls.visit_file(&file);
    }
    calls.finish();
    let mut resolved = BTreeSet::new();
    for (path, line, reader, prefix) in explicit {
        if reader.contains(":@") {
            if matched.contains(&reader) {
                continue;
            }
        } else if let Some(id) = records.registered(&reader) {
            resolved.insert((id, prefix, records::Targets::ALL.possible));
            continue;
        }
        out.push(Finding::new(RULE, path, format!("unresolved service reader {reader}")).at(line));
    }
    for (scope, ty, mut prefix, active) in roots {
        for (id, mask) in records.resolve(&scope, &ty, &mut prefix, active) {
            resolved.insert((id, prefix.clone(), mask));
        }
    }
    for (reader, prefix, active) in resolved {
        if let Err(e) = records.walk(&reader, &prefix, &mut actual, active) {
            out.push(Finding::new(
                RULE,
                LIST,
                format!("cannot read {reader}: {e}"),
            ));
        }
    }
    for why in records.collisions {
        out.push(Finding::new(RULE, LIST, why));
    }
    Ok(actual)
}

fn valid_reason(reason: &str) -> bool {
    reason.split_once(':').is_some_and(|(kind, why)| {
        matches!(
            kind,
            "move" | "rights" | "keys" | "hub" | "receiver" | "retired" | "rules"
        ) && !why.trim().is_empty()
    })
}

fn row_columns(line: &str) -> Vec<&str> {
    line.split('\t').map(str::trim).collect()
}

fn parse_row(line: &str) -> Result<(Key, bool), &'static str> {
    let columns = row_columns(line);
    let [unit, name, _, source, live, reason, reader] = columns.as_slice() else {
        return Err("expected seven tab-separated columns");
    };
    let service = *source == "service";
    if line.contains(['\r', '\n'])
        || columns.contains(&"")
        || !matches!(*source, "service" | "rules" | "repository" | "constant")
        || !(matches!(*live, "yes" | "no") || (*live == "file" && service))
        || !valid_reason(reason)
    {
        return Err("give the unit, setting, default, source, live status, reason and reader");
    }
    if service
        && !reader
            .split_once('/')
            .is_some_and(|(owner, rest)| (owner == *unit || owner == "kit") && rest.contains(':'))
    {
        return Err("expected unit/module:Type of the service reader");
    }
    Ok(((reader.to_string(), name.to_string()), service))
}

fn inventory(path: &str, text: &str, rows: &mut Inventory, out: &mut Report) {
    for (i, line) in text.lines().enumerate() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let bad = |why| Finding::new(RULE, path, why).at(i + 1);
        match parse_row(line) {
            Err(why) => out.push(bad(why)),
            Ok((key, _)) if !rows.seen.insert(key.clone()) => {
                out.push(bad("duplicate setting for this reader"))
            }
            Ok((key, true)) => {
                rows.service.insert(key, line.to_owned());
            }
            Ok((_, false)) => rows.output.push(line.to_owned()),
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

#[derive(Default)]
struct Inventory {
    seen: BTreeSet<Key>,
    service: BTreeMap<Key, String>,
    output: Vec<String>,
}

// Resolve each declaration independently before reducing a shared path to one row.
fn service_row(
    key: &Key,
    declarations: &[metadata::Setting],
    common: Option<&str>,
    legacy: Option<&str>,
) -> Result<String, &'static str> {
    let (reader, name) = key;
    let mut lines = BTreeSet::new();
    for setting in declarations {
        let line = if let Some(note) = common.or(setting.note.as_deref()) {
            let line = setting.row(reader, name, note);
            if !matches!(parse_row(&line), Ok((parsed, true)) if &parsed == key) {
                return Err("needs a valid setting reason and metadata");
            }
            line
        } else {
            legacy.ok_or("needs a setting reason")?.to_owned()
        };
        lines.insert(line);
    }
    // Keep the original TSV spelling when a fallback and a note agree.
    let first = legacy
        .and_then(|line| lines.take(line))
        .or_else(|| lines.pop_first())
        .expect("at least one declaration per path");
    if lines.is_empty() {
        return Ok(first);
    }
    // Only the default column admits "varies". Other differences need an
    // explicit path note so the inventory never picks one platform's policy.
    let mut columns = row_columns(&first);
    let mut varies = false;
    for line in lines {
        let other = row_columns(&line);
        if columns[..2] != other[..2] || columns[3..] != other[3..] {
            return Err("has conflicting metadata, give a common module setting note");
        }
        varies |= columns[2] != other[2];
    }
    if !varies {
        return Ok(first);
    }
    columns[2] = "varies";
    Ok(columns.join("\t"))
}

struct SchemaDefaults<'a> {
    head: &'a dyn Source,
    out: &'a mut Report,
    refs: BTreeSet<String>,
    values: BTreeMap<String, BTreeSet<String>>,
}

impl SchemaDefaults<'_> {
    fn walk(
        &mut self,
        path: &str,
        schema: &serde_json::Value,
        root: &serde_json::Value,
        prefix: &str,
        inherited: bool,
    ) -> Result<()> {
        let own = schema.get("default");
        if !prefix.is_empty()
            && !inherited
            && let Some(default) = own
        {
            self.values
                .entry(prefix.to_owned())
                .or_default()
                .insert(schema_default(default));
        }
        let inherited = inherited || own.is_some();
        if let Some(reference) = schema.get("$ref").and_then(serde_json::Value::as_str) {
            if let Some(local) = reference.strip_prefix('#') {
                let key = format!("{path}{reference}");
                if self.refs.insert(key.clone()) {
                    if let Some(target) = root.pointer(local) {
                        self.walk(path, target, root, prefix, inherited)?;
                    }
                    self.refs.remove(&key);
                }
            } else {
                let (file, fragment) = reference.split_once('#').unwrap_or((reference, ""));
                let target_path = crate::schema::target_path(path, file);
                let key = format!("{target_path}#{fragment}");
                if self.refs.insert(key.clone()) {
                    if let Some(text) = self.head.read(&target_path)? {
                        match serde_json::from_str::<serde_json::Value>(&text) {
                            Ok(target) => {
                                let selected = if fragment.is_empty() {
                                    Some(&target)
                                } else {
                                    target.pointer(fragment)
                                };
                                if let Some(selected) = selected {
                                    self.walk(&target_path, selected, &target, prefix, inherited)?;
                                }
                            }
                            Err(error) => self.out.push(
                                Finding::new(
                                    RULE,
                                    &target_path,
                                    format!("cannot read settings schema: {error}"),
                                )
                                .advisory(),
                            ),
                        }
                    }
                    self.refs.remove(&key);
                }
            }
        }
        if let Some(properties) = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            for (name, child) in properties {
                let child_path = records::join(prefix, name);
                self.walk(path, child, root, &child_path, false)?;
            }
        }
        for child in schema
            .get("oneOf")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            self.walk(path, child, root, prefix, inherited)?;
        }
        for child in [schema.get("items"), schema.get("additionalProperties")]
            .into_iter()
            .flatten()
            .filter(|child| child.is_object())
        {
            let child_path = records::join(prefix, "\u{2a}");
            self.walk(path, child, root, &child_path, false)?;
        }
        Ok(())
    }
}

fn schema_default(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text)
            if !text.trim().is_empty() && !text.contains(['\t', '\r', '\n']) =>
        {
            text.clone()
        }
        serde_json::Value::Null => "none".into(),
        serde_json::Value::Array(items) if items.is_empty() => "empty".into(),
        serde_json::Value::Object(entries) if entries.is_empty() => "empty".into(),
        other => serde_json::to_string(other).expect("JSON serializes"),
    }
}

fn schema_inventory(
    head: &dyn Source,
    paths: &[String],
    out: &mut Report,
) -> Result<(BTreeSet<String>, Vec<String>)> {
    let mut units = BTreeSet::new();
    let mut rows = Vec::new();
    for path in paths {
        let Some((unit, file)) = path
            .strip_prefix("contracts/")
            .and_then(|path| path.split_once('/'))
        else {
            continue;
        };
        if unit.contains('/') || file != format!("settings.{unit}.v1.schema.json") {
            continue;
        }
        let Some(text) = head.read(path)? else {
            continue;
        };
        let schema = match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(schema) => schema,
            Err(error) => {
                out.push(
                    Finding::new(RULE, path, format!("cannot read settings schema: {error}"))
                        .advisory(),
                );
                continue;
            }
        };
        units.insert(unit.to_owned());
        let mut defaults = SchemaDefaults {
            head,
            out,
            refs: BTreeSet::new(),
            values: BTreeMap::new(),
        };
        defaults.walk(path, &schema, &schema, "", false)?;
        for (name, values) in defaults.values {
            let default = if values.len() == 1 {
                values.first().expect("one default").clone()
            } else {
                out.push(
                    Finding::new(
                        RULE,
                        path,
                        format!(
                            "setting {name} has several schema defaults; inventory says varies"
                        ),
                    )
                    .advisory(),
                );
                "varies".into()
            };
            rows.push(format!(
                "{unit}\t{name}\t{default}\trules\tyes\trules: declared by settings schema\tsettings.{unit}.v1"
            ));
        }
    }
    Ok((units, rows))
}

fn generate(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<Vec<String>> {
    let mut rows = Inventory::default();
    for path in paths.iter().filter(|p| sidecar(p, "settings.tsv")) {
        inventory(path, &head.read(path)?.unwrap_or_default(), &mut rows, out);
    }
    let actual = discover(head, paths, out)?;
    for (key, declarations) in actual.fields {
        let (reader, name) = &key;
        let legacy = rows.service.remove(&key);
        let result = service_row(
            &key,
            &declarations,
            actual.notes.get(&key).map(String::as_str),
            legacy.as_deref(),
        );
        match result {
            Err(why) => out.push(Finding::new(
                RULE,
                LIST,
                format!("{reader} field {name} {why}"),
            )),
            Ok(_) if legacy.is_none() && rows.seen.contains(&key) => out.push(Finding::new(
                RULE,
                LIST,
                format!("duplicate setting for {reader} field {name}"),
            )),
            Ok(line) => rows.output.push(line),
        }
    }
    for (reader, name) in rows.service.into_keys() {
        out.push(Finding::new(RULE, LIST, format!("no field {name} in {reader}")).advisory());
    }
    let (schema_units, schema_rows) = schema_inventory(head, paths, out)?;
    rows.output.retain(|row| {
        let columns = row_columns(row);
        !(columns.get(3) == Some(&"rules")
            && columns
                .first()
                .is_some_and(|unit| schema_units.contains(*unit)))
    });
    rows.output.extend(schema_rows);
    rows.output.sort();
    Ok(rows.output)
}

pub(crate) fn check(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<()> {
    generate(head, paths, out).map(drop)
}

pub(crate) fn run(ctx: &hgl_ai_kit::command::Ctx) -> Result<hgl_ai_kit::command::Done> {
    let options = crate::options::Options::parse(ctx, false)?;
    anyhow::ensure!(options.rules.is_empty(), "settings does not take --rule");
    let input = crate::source::Input::read(ctx, &options, false)?;
    let mut out = Report::new("settings");
    let rows = generate(input.head.as_ref(), &input.head.paths()?, &mut out)?;
    out.finish()?;
    let text = std::iter::once("# unit\tname\tdefault\tsource\tlive\treason\treader")
        .chain(rows.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(hgl_ai_kit::command::Done::new(
        serde_json::json!({"rows": rows}),
        text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn findings(source: &str, list: &str) -> Vec<Finding> {
        registered("demo/main:Settings\t-", source, list)
    }

    fn registered(roots: &str, source: &str, list: &str) -> Vec<Finding> {
        let head = Mem::new([
            ("units/demo/service-readers.tsv", roots),
            (LIST, list),
            ("units/demo/src/main.rs", source),
        ]);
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
    fn a_settings_schema_supplies_rules_defaults_and_keeps_other_rows() {
        let schema = serde_json::json!({
            "properties": {
                "poll_ms": {"type": "integer", "default": 100},
                "nested": {"properties": {"enabled": {"default": true}}},
                "alias": {"$ref": "#/properties/nested"},
                "units": {"type": "object", "additionalProperties": {
                    "properties": {"limit": {"default": 2}}
                }},
                "names": {"type": "array", "default": []},
                "note": {"type": "string", "default": "plain"}
            }
        });
        let legacy = "demo\tpoll_ms\t1\trules\tyes\tmove: old inventory\tmanual";
        let constant = "demo\tretained\t0\tconstant\tno\tkeys: fixed key\tmanual";
        let head = Mem::new([
            (
                "contracts/demo/settings.demo.v1.schema.json",
                schema.to_string(),
            ),
            (LIST, format!("{legacy}\n{constant}")),
        ]);
        let mut out = Report::new("units");
        let rows = generate(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert!(out.findings().is_empty(), "{:?}", out.findings());
        assert!(!rows.iter().any(|row| row == legacy));
        assert!(rows.iter().any(|row| row == constant));
        for row in [
            "demo\tpoll_ms\t100\trules\tyes\trules: declared by settings schema\tsettings.demo.v1",
            "demo\tnested.enabled\ttrue\trules\tyes\trules: declared by settings schema\tsettings.demo.v1",
            "demo\talias.enabled\ttrue\trules\tyes\trules: declared by settings schema\tsettings.demo.v1",
            "demo\tunits.*.limit\t2\trules\tyes\trules: declared by settings schema\tsettings.demo.v1",
            "demo\tnames\tempty\trules\tyes\trules: declared by settings schema\tsettings.demo.v1",
            "demo\tnote\tplain\trules\tyes\trules: declared by settings schema\tsettings.demo.v1",
        ] {
            assert!(
                rows.iter().any(|actual| actual == row),
                "missing {row}: {rows:?}"
            );
        }
        assert_eq!(rows.len(), 7, "{rows:?}");
    }

    #[test]
    fn an_unreadable_settings_schema_is_advisory_and_leaves_the_legacy_rows() {
        let legacy = "demo\tpoll_ms\t1\trules\tyes\tmove: old inventory\tmanual";
        let head = Mem::new([
            ("contracts/demo/settings.demo.v1.schema.json", "{"),
            (LIST, legacy),
        ]);
        let mut out = Report::new("units");
        let rows = generate(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert_eq!(rows, [legacy]);
        assert_eq!(out.findings().len(), 1);
        assert!(out.findings()[0].advisory);
    }

    #[test]
    fn schema_file_refs_and_direct_defaults_are_reported_once() {
        let schema = serde_json::json!({
            "properties": {
                "aliased": {"$ref": "shared.v1.schema.json"},
                "overridden": {"$ref": "shared.v1.schema.json", "default": 7},
                "blank": {"default": "   "}
            }
        });
        let shared = serde_json::json!({
            "default": 1,
            "properties": {"poll": {"default": 100}}
        });
        let head = Mem::new([
            (
                "contracts/demo/settings.demo.v1.schema.json",
                schema.to_string(),
            ),
            ("contracts/demo/shared.v1.schema.json", shared.to_string()),
        ]);
        let mut out = Report::new("units");
        let rows = generate(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert!(out.findings().is_empty(), "{:?}", out.findings());
        let row = |name: &str, default: &str| {
            format!(
                "demo\t{name}\t{default}\trules\tyes\trules: declared by settings schema\tsettings.demo.v1"
            )
        };
        assert_eq!(
            rows,
            [
                row("aliased", "1"),
                row("aliased.poll", "100"),
                row("blank", "\"   \""),
                row("overridden", "7"),
                row("overridden.poll", "100"),
            ]
        );
    }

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
            #[derive(Deserialize)] struct Settings {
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
            ("units/demo/service-readers.tsv", "demo/main:Settings\t-"),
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
        let result = registered(
            "demo/main:Waits\twaits",
            "struct Waits { pub(crate) next: u32 }",
            &row,
        );
        assert_eq!(result.len(), 2);
        assert!(result[0].message.contains("next"));
        assert!(result[1].message.contains("poll_ms"));
    }

    #[test]
    fn discovers_unlisted_children_and_keeps_each_use_separate() {
        let head = Mem::new([
            (
                "units/demo/src/main.rs",
                r#"
                struct Host { forge: Remote, mirror: Remote, #[serde(flatten)] more: More }
                struct Remote { timeout: u32 }
                struct More { units: Option<BTreeMap<String, worker::Worker>> }
                fn read() { let h: Host = settings::load_from(path,"demo")?; }
            "#,
            ),
            (
                "units/demo/src/worker.rs",
                "struct Worker { binary: String }",
            ),
            (
                LIST,
                "demo\tforge.timeout\t10\tservice\tno\tmove: timeout\tdemo/main:Remote",
            ),
        ]);
        let mut report = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut report).unwrap();
        let messages: Vec<_> = report
            .findings()
            .iter()
            .map(|f| f.message.as_str())
            .collect();
        assert!(messages.iter().any(|m| m.contains("units.*.binary")));
        assert!(messages.iter().any(|m| m.contains("mirror.timeout")));
        assert!(
            !messages
                .iter()
                .any(|m| m.contains("forge.timeout") || m.contains("more"))
        );
    }

    #[test]
    fn tagged_alternatives_and_deserialize_spellings() {
        let result = findings(
            r#"
            #[serde(rename_all(deserialize="camelCase"))]
            struct Settings { send_to: Vec<Channel> }
            #[serde(tag="kind",rename_all="kebab-case",rename_all_fields="camelCase")]
            enum Channel {
                MailBox { smtp_server: String },
                #[serde(rename(deserialize="post"))]
                Hook { #[serde(rename(serialize="hidden",deserialize="url"))] address: String }
            }
        "#,
            "",
        );
        assert_eq!(result.len(), 4);
        for expected in [
            "field sendTo ",
            "field sendTo.*.kind ",
            "[kind=mail-box] field sendTo.*.smtpServer ",
            "[kind=post] field sendTo.*.url ",
        ] {
            assert!(
                result.iter().any(|f| f.message.contains(expected)),
                "missing {expected}"
            );
        }
    }

    #[test]
    fn repository_and_test_records_are_not_service_roots() {
        let repo = ROW
            .replace("service", "repository")
            .replace("Settings", "Config");
        assert!(
            registered(
                "",
                r#"
            #[derive(Deserialize)] struct Config { poll_ms: u64 }
            fn read() { let c: Config = repo::load_from(path, "demo")?; }
            #[cfg(test)] #[derive(Deserialize)] struct Settings { fixture: String }
            #[cfg(all(test,unix))] mod tests { fn example() { Every::new(file,"fake",1,2); } }
        "#,
                &repo
            )
            .is_empty()
        );
    }

    #[test]
    fn manual_and_call_keys_need_no_previous_rows() {
        let result = registered(
            "demo/main:@\t-",
            r#"
            const NEW: &str = "new_key";
            fn read() {
                Every::new(file, "beat", 1, 5);
                Count::new(file, "count", 2, 4);
                table.get("other");
                settings::load_from::<Custom>(file,"demo");
            }
            struct Custom { timeout: u64 }
        "#,
            "",
        );
        assert_eq!(result.len(), 5);
        for name in ["new_key", "beat", "count", "other", "timeout"] {
            assert!(
                result
                    .iter()
                    .any(|f| f.message.contains(&format!("field {name} ")))
            );
        }
    }

    #[test]
    fn function_local_and_inline_types_follow_their_own_loads() {
        let result = registered(
            "demo/main#second:Table\textra\ndemo/main:Typo\t-",
            r#"
            fn first() {
                struct Table { one: u32 }
                settings::load_from::<Table>(file,"demo");
            }
            fn second() { struct Table { two: u32 } }
            mod inner {
                struct Table { three: bool }
                fn read() { let cfg: Table = settings::load_from(file,"third")?; }
            }
            "#,
            "",
        );
        assert_eq!(result.len(), 4);
        for expected in [
            "unresolved service reader demo/main:Typo",
            "#first:Table field one ",
            "#second:Table field extra.two ",
            "/inner:Table field third.three ",
        ] {
            assert!(
                result.iter().any(|f| f.message.contains(expected)),
                "{expected}"
            );
        }
    }

    #[test]
    fn real_records_only_and_full_rust_module_paths() {
        let head = Mem::new([
            ("units/demo/service-readers.tsv", "demo/main:Root\t-"),
            (
                "units/demo/src/main.rs",
                r#"
                struct Root { worker: worker::Worker, #[serde(flatten)] remote: Remote }
                mod inner { pub struct Settings { value: super::worker::Worker } }
                fn read() { settings::load_from::<crate::inner::Settings>(file, "inner"); }
                // struct Remote {}
                const EXAMPLE: &str = "struct Remote {}";
            "#,
            ),
            (
                "units/demo/src/worker/mod.rs",
                "pub struct Worker { binary: String }",
            ),
            (
                "units/demo/src/other/worker.rs",
                "pub struct Worker { unrelated: String }",
            ),
            (
                "units/demo/src/other.rs",
                "#[cfg(test)] struct Remote { ignored: bool }",
            ),
            (
                "units/demo/src/model.rs",
                "pub struct Remote { url: String }",
            ),
            (
                "units/demo/settings.tsv",
                "demo\tworker\tdefault\tservice\tno\trights: trusted worker\tdemo/main:Root",
            ),
        ]);
        let mut report = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut report).unwrap();
        let messages: Vec<_> = report
            .findings()
            .iter()
            .map(|f| f.message.as_str())
            .collect();
        assert_eq!(messages.len(), 4, "{messages:?}");
        for expected in [
            "field url ",
            "worker.binary",
            "inner.value.binary",
            "field inner.value ",
        ] {
            assert!(
                messages.iter().any(|m| m.contains(expected)),
                "{messages:?}"
            );
        }
    }

    #[test]
    fn manual_tables_keep_each_prefix_and_ignore_other_maps() {
        let result = registered(
            "demo/main:@\tprimary\ndemo/main:@\tbackup",
            r#"
            const NAME: &str = "name";
            fn read(){
                table.get("port");
                table.remove("hub");
                cache.get("other");
                cache.remove("old");
            }
        "#,
            "",
        );
        assert_eq!(result.len(), 6);
        for prefix in ["primary", "backup"] {
            for name in ["port", "hub", "name"] {
                assert!(
                    result
                        .iter()
                        .any(|f| f.message.contains(&format!("field {prefix}.{name} ")))
                );
            }
        }
    }

    #[test]
    fn test_impls_and_associated_items_do_not_register_keys() {
        assert!(
            registered(
                "",
                r#"
            #[cfg(test)] impl Loader { fn read() { Every::new(file,"fake",1,5); } }
            impl Input {
                #[cfg(test)] fn test() { Count::new(file,"fake",1,5); }
                #[cfg(test)] const KEY: Wait = Wait { name:"fake" };
            }
        "#,
                ""
            )
            .is_empty()
        );
    }

    #[test]
    fn adjacent_content_and_children_are_specific_to_each_variant() {
        let result = findings(
            r#"
            #[serde(tag="kind",content="params")]
            enum Settings { Mail { server: Server }, Push { server: Server }, Off }
            struct Server { url: String }
        "#,
            "demo\tparams.server.url\tnone\tservice\tno\trights: destination\tdemo/main:Server[kind=Mail]",
        );
        assert_eq!(result.len(), 6);
        for expected in [
            "field kind ",
            "[kind=Mail] field params ",
            "[kind=Push] field params ",
            "Server[kind=Push] field params.server.url ",
        ] {
            assert!(
                result.iter().any(|f| f.message.contains(expected)),
                "{expected}"
            );
        }
    }
    #[test]
    fn conversion_reads_input_fields_only() {
        let result = findings(
            r#"
            #[serde(try_from="Input")] struct Settings { internal: bool }
            struct Input { visible: String }
        "#,
            "",
        );
        assert_eq!(result.len(), 1);
        assert!(result[0].message.contains("Input field visible"));
    }

    #[test]
    fn platform_records_contribute_all_fields() {
        let result = findings(
            r#"
            #[cfg(unix)] struct Settings { socket: String }
            #[cfg(windows)] struct Settings { pipe: String }
        "#,
            "",
        );
        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|f| f.message.contains("field socket ")));
        assert!(result.iter().any(|f| f.message.contains("field pipe ")));
    }

    #[test]
    fn overlapping_local_readers_fail_explicitly() {
        let result = registered(
            "",
            r#"
            fn read() {
                { struct Table { first: u32 } settings::load_from::<Table>(file,"left"); }
                { struct Table { second: u32 } settings::load_from::<Table>(file,"right"); }
            }
        "#,
            "",
        );
        assert!(
            result
                .iter()
                .any(|f| f.message.contains("ambiguous local service reader"))
        );
    }

    #[test]
    fn crate_paths_stay_with_their_root() {
        let head = Mem::new([
            (
                "units/demo/src/main.rs",
                r#"
                struct Settings { binary: bool }
                fn load() { settings::load_from::<crate::Settings>(file,"run"); }
            "#,
            ),
            (
                "units/demo/src/lib.rs",
                r#"
                struct Settings { library: bool }
                fn load() { settings::load_from::<crate::Settings>(file,"api"); }
            "#,
            ),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 2);
        assert!(
            out.findings()
                .iter()
                .any(|f| f.message.contains("demo/main:Settings field run.binary"))
        );
        assert!(
            out.findings()
                .iter()
                .any(|f| f.message.contains("demo/lib:Settings field api.library"))
        );
    }

    #[test]
    fn imported_modules_and_external_test_files() {
        let head = Mem::new([
            (
                "units/demo/src/lib.rs",
                "mod settings; mod worker; mod model; #[cfg(test)] mod fixture; #[cfg(any(windows, test))] mod windows;",
            ),
            (
                "units/demo/src/fixture.rs",
                r#"struct Remote { fake: u32 }
                fn read(){ Every::new(file,"test",1,2); }"#,
            ),
            ("units/demo/src/model.rs", "struct Remote { port: u32 }"),
            (
                "units/demo/src/windows.rs",
                r#"fn read(){ Every::new(file,"windows_interval",1,2); }"#,
            ),
            ("units/demo/src/worker.rs", "struct Worker { user: String }"),
            (
                "units/demo/src/settings.rs",
                r#"
                use crate::worker;
                use crate::{worker as other};
                struct Settings {
                    first: worker::Worker,
                    second: other::Worker,
                    #[serde(flatten)] remote: Remote,
                }
            "#,
            ),
            (
                "units/demo/service-readers.tsv",
                "demo/settings:Settings\t-",
            ),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        for key in ["first.user", "second.user", "port", "windows_interval"] {
            assert!(
                out.findings()
                    .iter()
                    .any(|f| f.message.contains(&format!("field {key} "))),
                "{key}"
            );
        }
        assert_eq!(out.findings().len(), 6);
    }

    #[test]
    fn manual_registrations_match_the_receiver_in_the_module() {
        let result = registered(
            "demo/main/inner:@\tservice\ndemo/main:@tre\ttree",
            r#"
            mod inner { fn read(){ table.remove("enabled"); } }
            fn read(){ tree.get("url"); }
        "#,
            "",
        );
        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|f| {
            f.message
                .contains("demo/main/inner:remove field service.enabled")
        }));
        assert!(result.iter().any(|f| {
            f.message
                .contains("unresolved service reader demo/main:@tre")
        }));
    }

    #[test]
    fn production_associated_descriptors_are_settings() {
        let result = registered(
            "",
            r#"
            impl Limits {
                const WAIT: Wait = Wait { name:"retry", default:1 };
                #[cfg(test)] const TEST: Wait = Wait { name:"fixture", default:1 };
            }
            trait Defaults {
                const LIMIT: Count = Count { name:"count", default:2 };
            }"#,
            "",
        );
        assert_eq!(result.len(), 2);
        assert!(
            result
                .iter()
                .any(|f| f.message.contains("@WAIT field retry "))
        );
        assert!(
            result
                .iter()
                .any(|f| f.message.contains("@LIMIT field count "))
        );
    }

    #[test]
    fn grouped_imports_can_reach_a_grandparent() {
        let result = registered(
            "demo/main/outer/inner:Settings\t-",
            r#"
            mod worker { struct Details { host: String } }
            mod outer {
                mod inner {
                    use super::super::{worker as target};
                    struct Settings { #[serde(flatten)] details: target::Details }
                }
            }"#,
            "",
        );
        assert_eq!(result.len(), 1);
        assert!(
            result[0]
                .message
                .contains("demo/main/worker:Details field host ")
        );
    }

    #[test]
    fn enum_conversion_reads_only_the_wire_record() {
        let result = findings(
            r#"
            #[serde(try_from="Input")] enum Settings { Mode { internal: bool } }
            struct Input { visible: u32 }
        "#,
            "",
        );
        assert_eq!(result.len(), 1);
        assert!(result[0].message.contains("Input field visible"));
    }

    #[test]
    fn local_module_precedes_glob_and_inner_import_precedes_outer_record() {
        let result = registered(
            "demo/main/service:Root\t-",
            r#"
            mod worker { pub struct Worker { parent: bool } }
            mod wire { pub struct Settings { imported: bool } }
            mod service {
                use super::*;
                mod worker { pub struct Worker { child: bool } }
                struct Root { #[serde(flatten)] worker: worker::Worker }
                struct Settings { outer: u32 }
                fn load() {
                    use crate::wire::Settings;
                    settings::load_from::<Settings>(file,"demo");
                }
            }
        "#,
            "",
        );
        assert_eq!(result.len(), 2);
        for key in ["child", "imported"] {
            assert!(
                result
                    .iter()
                    .any(|f| f.message.contains(&format!("field {key} "))),
                "{key}"
            );
        }
    }

    #[test]
    fn platform_imports_require_both_readers() {
        let source = r#"
            mod unix { pub struct Config { socket: String } }
            mod windows { pub struct Config { pipe: String } }
            #[cfg(unix)] use crate::unix::Config;
            #[cfg(windows)] use crate::windows::Config;
            struct Settings { #[serde(flatten)] config: Config }
        "#;
        let socket = ROW
            .replace("poll_ms", "socket")
            .replace("main:Settings", "main/unix:Config");
        let pipe = ROW
            .replace("poll_ms", "pipe")
            .replace("main:Settings", "main/windows:Config");
        let result = findings(source, &socket);
        assert_eq!(result.len(), 1);
        assert!(
            result[0]
                .message
                .contains("main/windows:Config field pipe ")
        );
        let complete = format!("{socket}\n{pipe}");
        assert!(findings(source, &complete).is_empty());
        let roots = "demo/main:Settings\t-\ndemo/main/unix:Config\t-\ndemo/main/windows:Config\t-";
        assert!(registered(roots, source, &complete).is_empty());
    }

    #[test]
    fn key_imports_can_refer_to_a_later_file() {
        let head = Mem::new([
            (
                "units/demo/src/main.rs",
                r#"
                mod names;
                use crate::names::INTERVAL as KEY;
                fn load() { Every::new(file, KEY, 1, 5); }
            "#,
            ),
            (
                "units/demo/src/names.rs",
                r#"pub const INTERVAL: &str = "refresh";"#,
            ),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 1);
        assert!(
            out.findings()[0]
                .message
                .contains("main:Every field refresh ")
        );
    }

    #[test]
    fn inline_key_imports_and_local_shadows_follow_scope() {
        let result = registered(
            "",
            r#"
            mod inner {
                use super::KEY;
                fn load() {
                    { const KEY: &str = "nested"; Count::new(file,KEY,1,5); }
                    Every::new(file,KEY,1,5);
                }
                fn local() { const KEY:&str="local"; Count::new(file,KEY,1,5); }
            }
            mod own {
                use super::*;
                const KEY:&str="own";
                fn load() { Every::new(file,KEY,1,5); }
            }
            const KEY:&str="retry";
        "#,
            "",
        );
        for expected in [
            "inner:Every field retry ",
            "inner:Count field local ",
            "inner:Count field nested ",
            "own:Every field own ",
        ] {
            assert!(
                result.iter().any(|f| f.message.contains(expected)),
                "{expected}"
            );
        }
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn conditional_child_leaves_the_glob_visible_elsewhere() {
        let source = r#"
            mod worker { pub struct Worker { parent: bool } }
            mod service {
                use super::*;
                #[cfg(unix)] mod worker { pub struct Worker { child: bool } }
                struct Root { #[serde(flatten)] worker: worker::Worker }
            }
        "#;
        let child = ROW
            .replace("poll_ms", "child")
            .replace("main:Settings", "main/service/worker:Worker");
        let parent = ROW
            .replace("poll_ms", "parent")
            .replace("main:Settings", "main/worker:Worker");
        let roots = "demo/main/service:Root\t-";
        let result = registered(roots, source, &child);
        assert_eq!(result.len(), 1);
        assert!(
            result[0]
                .message
                .contains("main/worker:Worker field parent ")
        );
        assert!(registered(roots, source, &format!("{child}\n{parent}")).is_empty());
        let unix_field = source.replace("#[serde(flatten)]", "#[cfg(unix)] #[serde(flatten)]");
        assert!(registered(roots, &unix_field, &child).is_empty());
        // With a local binding on every target, the parent is hidden.
        let covered = source.replace(
            "#[cfg(unix)]",
            "#[cfg(windows)] mod worker { pub struct Worker { child: bool } }
             #[cfg(unix)]",
        );
        assert!(registered(roots, &covered, &child).is_empty());
    }

    #[test]
    fn external_modules_inherit_targets_for_fields_and_calls() {
        let child = ROW
            .replace("poll_ms", "child")
            .replace("main:Settings", "service/worker:Worker");
        let key = ROW
            .replace("poll_ms", "local")
            .replace("main:Settings", "service:Every");
        let list = format!("{child}\n{key}");
        for (root, parent, binary, missing) in [
            ("mod worker; #[cfg(unix)] mod service;", "", "", 0),
            (
                "mod worker; #[cfg(unix)] mod outer;",
                "#[path = \"service.rs\"] mod service;",
                "",
                0,
            ),
            (
                "mod worker; #[cfg(unix)] mod service;",
                "",
                "mod worker; #[cfg(windows)] mod service;",
                2,
            ),
        ] {
            let head = Mem::new([
                ("units/demo/src/lib.rs", root),
                ("units/demo/src/main.rs", binary),
                ("units/demo/src/outer.rs", parent),
                (
                    "units/demo/src/worker.rs",
                    "pub struct Worker { parent: bool }",
                ),
                (
                    "units/demo/src/service.rs",
                    r#"
                    use super::*;
                    #[cfg(unix)] mod worker { pub struct Worker { child: bool } }
                    struct Root { #[serde(flatten)] worker: worker::Worker }
                    const KEY: &str = "outer";
                    fn read() {
                        #[cfg(unix)] const KEY: &str = "local";
                        Every::new(file, KEY, 1, 5);
                    }
                "#,
                ),
                ("units/demo/service-readers.tsv", "demo/service:Root\t-"),
                (LIST, list.as_str()),
            ]);
            let mut out = Report::new("units");
            check(&head, &head.paths().unwrap(), &mut out).unwrap();
            assert_eq!(out.findings().len(), missing, "{:?}", out.findings());
            if missing > 0 {
                for field in ["parent", "outer"] {
                    assert!(
                        out.findings()
                            .iter()
                            .any(|f| f.message.contains(&format!("field {field} ")))
                    );
                }
            }
        }
    }

    #[test]
    fn manifest_root_limits_both_sibling_modules_and_included_library() {
        let head = Mem::new([
            ("units/demo/Cargo.toml", "[lib]\npath = 'src/root.rs'\n"),
            (
                "units/demo/src/root.rs",
                r#"
                #[cfg(windows)] pub mod windows;
                #[cfg(unix)] include!("lib.rs");
            "#,
            ),
            ("units/demo/src/windows.rs", "pub mod prepared;"),
            (
                "units/demo/src/windows/prepared.rs",
                r#"
                const KEY: &str = "wrong_unix";
                fn read() {
                    #[cfg(windows)] const KEY: &str = "prepared";
                    Every::new(file, KEY, 1, 5);
                }
            "#,
            ),
            (
                "units/demo/src/lib.rs",
                r#"
                const KEY: &str = "wrong_windows";
                fn read() {
                    #[cfg(unix)] const KEY: &str = "library";
                    Count::new(file, KEY, 1, 5);
                }
            "#,
            ),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        let findings = out.findings();
        assert_eq!(findings.len(), 2, "{findings:?}");
        for expected in [
            "windows/prepared:Every field prepared ",
            "lib:Count field library ",
        ] {
            assert!(
                findings.iter().any(|f| f.message.contains(expected)),
                "{expected}"
            );
        }
    }

    #[test]
    fn complementary_imports_hide_the_outer_key() {
        let result = registered(
            "",
            r#"
            const KEY: &str = "outer";
            mod one { pub const KEY: &str = "first"; }
            mod two { pub const KEY: &str = "second"; }
            fn read() {
                #[cfg(unix)] use crate::one::KEY;
                #[cfg(windows)] use crate::two::*;
                Every::new(file, KEY, 1, 5);
                #[cfg(windows)] Count::new(file, KEY, 1, 5);
            }
        "#,
            "",
        );
        for key in [
            "Every field first ",
            "Every field second ",
            "Count field second ",
        ] {
            assert!(result.iter().any(|f| f.message.contains(key)), "{key}");
        }
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn bare_keys_and_associated_keys_use_separate_namespaces() {
        let result = registered(
            "",
            r#"
            const KEY: &str = "retry";
            struct Limits;
            impl Limits {
                const KEY: &str = "other";
                fn read() {
                    Every::new(file, KEY, 1, 5);
                    Count::new(file, Self::KEY, 1, 5);
                }
            }
        "#,
            "",
        );
        assert_eq!(result.len(), 2);
        assert!(
            result
                .iter()
                .any(|f| f.message.contains("Every field retry "))
        );
        assert!(
            result
                .iter()
                .any(|f| f.message.contains("Count field other "))
        );
    }

    #[test]
    fn unresolved_call_keys_are_refused_unless_module_is_registered() {
        let source = r#"
            fn read(key: &str) {
                Every::new(file, key, 1, 5);
                Every::new(file, &key, 1, 5);
                Count::new(file, concat!("a", "b"), 1, 5);
            }
            #[cfg(test)]
            fn in_tests(key: &str) {
                Every::new(file, key, 1, 5);
            }
        "#;
        let result = registered("", source, "");
        assert_eq!(result.len(), 3, "{result:?}");
        assert!(result.iter().all(|f| !f.advisory && f.rule == RULE));
        assert!(result.iter().all(|f| f.file == "units/demo/src/main.rs"));

        let manual_source = format!(
            "//! setting hint ok: 1 | no | move: registered manual reader\n\
             fn manual() {{ hint(\"ok\", 1); }}\n{source}"
        );
        let manual = registered("demo/main:@\t-", &manual_source, "");
        assert!(manual.is_empty(), "{manual:?}");
    }
}
