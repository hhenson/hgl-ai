//! Count production reads that still take a message body or document value as untyped JSON.
//! The count is advice for the typed-reader migration, not a judgement of a hand parser.

use anyhow::Result;
use syn::{Expr, Member, visit::Visit};

use crate::{
    finding::{Finding, Report},
    source::Source,
};

#[derive(Default)]
struct Reads {
    count: usize,
}

fn record_value(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Field(field)
            if matches!(&field.member, Member::Named(name) if name == "body" || name == "value")
    )
}

fn json_accessor(name: &syn::Ident) -> bool {
    let name = name.to_string();
    matches!(name.as_str(), "get" | "get_mut" | "pointer" | "pointer_mut")
        || name.starts_with("as_")
        || name.starts_with("is_")
}

fn read_value(expr: &Expr) -> bool {
    if record_value(expr) {
        return true;
    }
    match expr {
        Expr::Index(index) => read_value(&index.expr),
        Expr::MethodCall(call) if json_accessor(&call.method) => read_value(&call.receiver),
        Expr::Paren(paren) => read_value(&paren.expr),
        Expr::Group(group) => read_value(&group.expr),
        _ => false,
    }
}

impl<'ast> Visit<'ast> for Reads {
    fn visit_expr_index(&mut self, expr: &'ast syn::ExprIndex) {
        self.count += usize::from(read_value(&expr.expr));
        syn::visit::visit_expr_index(self, expr);
    }

    fn visit_expr_method_call(&mut self, expr: &'ast syn::ExprMethodCall) {
        if read_value(&expr.receiver) && json_accessor(&expr.method) {
            self.count += 1;
        }
        syn::visit::visit_expr_method_call(self, expr);
    }

    fn visit_expr_call(&mut self, expr: &'ast syn::ExprCall) {
        let from_value = matches!(&*expr.func, Expr::Path(path) if path.path.segments.last().is_some_and(|part| part.ident == "from_value"));
        if from_value && expr.args.first().is_some_and(record_value) {
            self.count += 1;
        }
        syn::visit::visit_expr_call(self, expr);
    }
}

pub(crate) fn check(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<()> {
    for path in paths {
        let source = path.strip_suffix(".rs");
        let Some((unit, _)) = source
            .and_then(|path| path.strip_prefix("units/"))
            .and_then(|path| path.split_once("/src/"))
        else {
            continue;
        };
        if unit.contains('/') {
            continue;
        }
        let Some(text) = head.read(path)? else {
            continue;
        };
        let production = crate::rust_source::mask_rust_tests(&text);
        let Ok(file) = syn::parse_file(&production) else {
            continue;
        };
        let mut reads = Reads::default();
        reads.visit_file(&file);
        if reads.count != 0 {
            out.push(
                Finding::new(
                    "untyped-read",
                    path,
                    format!(
                        "{} direct untyped message/document read(s); read by Contract instead",
                        reads.count
                    ),
                )
                .advisory(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn count(source: &str) -> usize {
        let head = Mem::new([("units/demo/src/main.rs", source)]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        out.findings().first().map_or(0, |finding| {
            finding
                .message
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        })
    }

    #[test]
    fn counts_direct_json_reads_but_not_contract_reads_or_writes() {
        assert_eq!(
            count(
                r#"
                fn read(message: Message, doc: Doc) {
                    let a = message.body["state"].as_str();
                    let b = doc.value.get("run").and_then(Value::as_u64);
                    let c = message.body.as_object();
                    let d: Row = serde_json::from_value(doc.value).unwrap();
                }
                fn typed(message: Message, doc: Doc) {
                    let _: Event = message.read().unwrap();
                    let _: Row = doc.read().unwrap();
                }
                fn write(message: &mut Message, doc: &mut Doc) {
                    message.body = json!({});
                    doc.value = json!({});
                }
                "#
            ),
            5
        );
    }

    #[test]
    fn ignores_tests_comments_other_files_and_unrelated_values() {
        assert_eq!(
            count(
                r#"
                // ignored.body["comment"]
                const TEXT: &str = "doc.value.get(\"text\")";
                #[cfg(test)]
                mod tests { fn read(doc: Doc) { let _ = doc.value["test"]; } }
                fn unrelated(row: Row) { let _ = row.state["ordinary"]; }
                "#
            ),
            0
        );
        let head = Mem::new([
            (
                "units/demo/tests/unit.rs",
                "fn t(doc: Doc) { doc.value[\"x\"]; }",
            ),
            ("kit/src/lib.rs", "fn t(doc: Doc) { doc.value[\"x\"]; }"),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert!(out.findings().is_empty());
    }
}
