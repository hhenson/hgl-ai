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
            crate::rust_source::test_only_cfg(&list.tokens.to_string())
        }
        _ => a.path().segments.last().is_some_and(|p| p.ident == "test"),
    })
}

fn discover(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<Readers> {
    let mut roots = Vec::new();
    let mut manual = Readers::new();
    let mut explicit = Vec::new();
    let mut modules = BTreeSet::new();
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
        if unit.contains('/')
            || unit == "checks"
            || (!path.starts_with("units/") && unit != "kit")
            || file.split('/').any(|p| p == "tests")
        {
            continue;
        }
        let module = format!("{unit}/{file}");
        let Some(text) = head.read(path)? else {
            continue;
        };
        if !crate::rust_source::re!(r"\b(struct|enum|Every|Count|Switch|Wait|load_from)\b")
            .is_match(&text)
            && !manual.keys().any(|r| r.starts_with(&format!("{module}:@")))
        {
            continue;
        }
        let file = match syn::parse_file(&text) {
            Ok(file) => file,
            Err(error) => {
                out.push(Finding::new(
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
        modules.insert(module.clone());
        let constants = file
            .items
            .iter()
            .filter_map(|item| {
                if let syn::Item::Const(c) = item
                    && !test_only(&c.attrs)
                {
                    Some((c.ident.to_string(), literal(&c.expr)?))
                } else {
                    None
                }
            })
            .collect();
        Calls {
            module: &module,
            scope: module.clone(),
            manual: &manual,
            constants,
            records: &mut records,
            actual: &mut actual,
            roots: &mut roots,
        }
        .visit_file(&file);
    }
    let mut resolved = BTreeSet::new();
    for (path, line, reader, prefix) in explicit {
        if let Some((module, _)) = reader.split_once(":@") {
            if modules.contains(module) {
                continue;
            }
        } else if let Some(id) = records.registered(&reader) {
            resolved.insert((id, prefix));
            continue;
        }
        out.push(Finding::new(RULE, path, format!("unresolved service reader {reader}")).at(line));
    }
    for (scope, ty, mut prefix) in roots {
        if let Some(id) = records.resolve(&scope, &ty, &mut prefix) {
            resolved.insert((id, prefix));
        }
    }
    for (reader, prefix) in resolved {
        if let Err(e) = records.walk(&reader, &prefix, &mut actual) {
            out.push(Finding::new(
                RULE,
                LIST,
                format!("cannot read {reader}: {e}"),
            ));
        }
    }
    Ok(actual)
}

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
                    "move" | "rights" | "keys" | "hub" | "receiver" | "retired" | "rules"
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
                .insert(name.to_string());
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

pub(crate) fn check(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<()> {
    // A unit can add a reader and its inventory row in the same one-area change.
    let mut readers = Readers::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        if sidecar(path, "settings.tsv") {
            inventory(
                path,
                &head.read(path)?.unwrap_or_default(),
                &mut readers,
                &mut seen,
                out,
            );
        }
    }
    let actual = discover(head, paths, out)?;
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
}
