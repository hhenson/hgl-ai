//! Settings accessed through calls and named descriptors.
use super::{Readers, literal, test_only};
use std::collections::BTreeSet;
use syn::{Expr, visit::Visit};

// Manual tables use key constants and literal lookups instead of serde.
pub(super) struct Calls<'a> {
    pub module: &'a str,
    pub manual: bool,
    pub actual: &'a mut Readers,
    pub roots: &'a mut BTreeSet<(String, String)>,
}

impl Calls<'_> {
    // The table is implicit for the unit's own settings. Keep it for
    // readers of a different unit's table in the same host file.
    fn loaded(&mut self, call: &syn::ExprCall, ty: &syn::Type) {
        let Expr::Path(func) = &*call.func else {
            return;
        };
        if !func
            .path
            .segments
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|s| s.ident == "settings")
        {
            return;
        }
        let syn::Type::Path(path) = ty else { return };
        let Some(id) = path.path.get_ident() else {
            return;
        };
        let Some(table) = call.args.get(1).and_then(literal) else {
            return;
        };
        let prefix = if self.module.split('/').next() == Some(table.as_str()) {
            String::new()
        } else {
            table
        };
        self.roots.insert((format!("{}:{id}", self.module), prefix));
    }

    fn key(&mut self, reader: &str, expr: &Expr) {
        if let Some(key) = literal(expr) {
            self.actual
                .entry(format!("{}:{reader}", self.module))
                .or_default()
                .insert(key);
        }
    }
}

impl<'ast> Visit<'ast> for Calls<'_> {
    fn visit_local(&mut self, local: &'ast syn::Local) {
        if let syn::Pat::Type(pat) = &local.pat
            && let Some(init) = &local.init
        {
            let mut expr = init.expr.as_ref();
            loop {
                expr = match expr {
                    Expr::Try(t) => &t.expr,
                    Expr::MethodCall(m) => &m.receiver,
                    Expr::Call(c)
                        if let Expr::Path(p) = &*c.func
                            && p.path
                                .segments
                                .last()
                                .is_some_and(|s| s.ident == "load_from") =>
                    {
                        self.loaded(c, &pat.ty);
                        break;
                    }
                    _ => break,
                }
            }
        }
        syn::visit::visit_local(self, local);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Mod(m) => &m.attrs,
            syn::Item::Fn(f) => &f.attrs,
            syn::Item::Const(c) => &c.attrs,
            _ => return syn::visit::visit_item(self, item),
        };
        if !test_only(attrs) {
            syn::visit::visit_item(self, item)
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(p) = &*call.func {
            let mut parts = p.path.segments.iter().rev();
            match (parts.next(), parts.next()) {
                (Some(f), _) if f.ident == "load_from" => {
                    if let syn::PathArguments::AngleBracketed(args) = &f.arguments
                        && let Some(syn::GenericArgument::Type(ty)) = args.args.first()
                    {
                        self.loaded(call, ty);
                    }
                }
                (Some(f), Some(t))
                    if f.ident == "new" && (t.ident == "Every" || t.ident == "Count") =>
                {
                    if let Some(arg) = call.args.get(1) {
                        self.key(&t.ident.to_string(), arg);
                    }
                }
                (Some(f), _) if f.ident == "hint" && self.manual => {
                    if let Some(arg) = call.args.first() {
                        self.key("hint", arg);
                    }
                }
                _ => (),
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if self.manual
            && call.method == "get"
            && let Some(arg) = call.args.first()
        {
            self.key("get", arg);
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_item_const(&mut self, c: &'ast syn::ItemConst) {
        if let Some(name) = setting_name(c)
            && (descriptor(c)
                || (self.manual && crate::rust_source::re!(r"^[a-z][a-z0-9_]*$").is_match(&name)))
        {
            self.actual
                .entry(format!("{}:@{}", self.module, c.ident))
                .or_default()
                .insert(name);
        }
        syn::visit::visit_item_const(self, c);
    }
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

fn descriptor(item: &syn::ItemConst) -> bool {
    let syn::Type::Path(t) = &*item.ty else {
        return false;
    };
    ["Wait", "Count", "Switch"]
        .iter()
        .any(|name| t.path.is_ident(*name))
}
