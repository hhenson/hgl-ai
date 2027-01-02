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
    matches!(
        name.to_string().as_str(),
        "get"
            | "get_mut"
            | "pointer"
            | "pointer_mut"
            | "as_object"
            | "as_object_mut"
            | "as_array"
            | "as_array_mut"
            | "as_str"
            | "as_i64"
            | "as_u64"
            | "as_f64"
            | "as_bool"
            | "as_null"
            | "as_number"
            | "is_object"
            | "is_array"
            | "is_string"
            | "is_number"
            | "is_i64"
            | "is_u64"
            | "is_f64"
            | "is_boolean"
            | "is_null"
    )
}

fn read_value(expr: &Expr) -> bool {
    if record_value(expr) {
        return true;
    }
    match expr {
        Expr::Index(index) => read_value(&index.expr),
        Expr::MethodCall(call)
            if json_accessor(&call.method)
                || matches!(call.method.to_string().as_str(), "clone" | "take") =>
        {
            read_value(&call.receiver)
        }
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
        if from_value && expr.args.first().is_some_and(read_value) {
            self.count += 1;
        }
        syn::visit::visit_expr_call(self, expr);
    }
}

pub(crate) fn check(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<()> {
    let mut files = std::collections::BTreeMap::new();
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
        if let Some(text) = head.read(path)? {
            files.insert(path.clone(), text);
        }
    }
    for (path, production) in crate::test_code::production_code(&files) {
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
    fn counts_owned_and_parenthesized_from_value_arguments() {
        assert_eq!(
            count(
                r#"
                fn read(message: Message, doc: Doc) {
                    let a: Row = serde_json::from_value(doc.value.clone()).unwrap();
                    let b: Row = serde_json::from_value(message.body.take()).unwrap();
                    let c: Row = serde_json::from_value((doc.value)).unwrap();
                }
                "#
            ),
            3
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
                fn not_json(reply: Reply, request: Request, plan: Plan) {
                    reply.body.is_empty();
                    request.body.is_some();
                    plan.body.as_ref();
                    plan.body.as_deref();
                    plan.body.as_bytes();
                }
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

    #[test]
    fn ignores_out_of_line_test_modules_and_standalone_test_functions() {
        let head = Mem::new([
            (
                "units/demo/src/lib.rs",
                r#"
                #[cfg(test)] mod tests;
                #[cfg(test)] mod whole;
                mod production;
                #[test]
                fn standalone() { let _ = doc.value["test"]; }
                "#,
            ),
            (
                "units/demo/src/tests.rs",
                "fn t(doc: Doc) { doc.value[\"test\"]; }",
            ),
            (
                "units/demo/src/whole.rs",
                "#![cfg(test)]\nfn t(doc: Doc) { doc.value[\"test\"]; }",
            ),
            (
                "units/demo/src/production.rs",
                "fn read(doc: Doc) { doc.value[\"production\"]; }",
            ),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 1, "{:?}", out.findings());
        assert_eq!(out.findings()[0].file, "units/demo/src/production.rs");
        assert!(out.findings()[0].message.starts_with('1'));
    }
}
