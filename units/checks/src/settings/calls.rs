//! Settings accessed through calls and named descriptors.
use super::records::{Records, join};
use super::{Readers, literal, test_only};
use std::collections::BTreeMap;
use syn::{Expr, visit::Visit};

// Manual tables use key constants and literal lookups instead of serde.
pub(super) struct Calls<'a> {
    pub module: &'a str,
    pub scope: String,
    pub manual: &'a Readers,
    pub constants: BTreeMap<String, String>,
    pub records: &'a mut Records,
    pub actual: &'a mut Readers,
    pub roots: &'a mut Vec<(String, syn::Type, String)>,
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
        let Some(table) = call.args.get(1).and_then(literal) else {
            return;
        };
        let prefix = if self.module.split('/').next() == Some(table.as_str()) {
            String::new()
        } else {
            table
        };
        self.roots.push((self.scope.clone(), ty.clone(), prefix));
    }

    fn key(&mut self, reader: &str, expr: &Expr, receiver: &str) {
        let key = match expr {
            Expr::Path(p) => p
                .path
                .get_ident()
                .and_then(|id| self.constants.get(&id.to_string()))
                .cloned(),
            _ => literal(expr),
        };
        if let Some(key) = key {
            self.record(reader, &key, receiver);
        }
    }

    fn record(&mut self, reader: &str, key: &str, receiver: &str) {
        let prefixes = self.manual.get(&format!("{}:@{receiver}", self.module));
        if prefixes.is_none() && !receiver.is_empty() {
            return;
        }
        let keys = self
            .actual
            .entry(format!("{}:{reader}", self.module))
            .or_default();
        if let Some(prefixes) = prefixes {
            for prefix in prefixes {
                keys.insert(join(prefix, key));
            }
        } else {
            keys.insert(key.into());
        }
    }

    fn enter(&mut self, sep: char, name: &syn::Ident, visit: impl FnOnce(&mut Self)) {
        let len = self.scope.len();
        self.scope.push(sep);
        self.scope.push_str(&name.to_string());
        visit(self);
        self.scope.truncate(len);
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
        use syn::Item;
        match item {
            Item::Struct(s) if !test_only(&s.attrs) => {
                self.records.add(&self.scope, &s.ident, item)
            }
            Item::Enum(e) if !test_only(&e.attrs) => self.records.add(&self.scope, &e.ident, item),
            Item::Mod(m) if !test_only(&m.attrs) => {
                self.enter('/', &m.ident, |v| syn::visit::visit_item_mod(v, m))
            }
            Item::Fn(f) if !test_only(&f.attrs) => {
                self.enter('#', &f.sig.ident, |v| syn::visit::visit_item_fn(v, f))
            }
            Item::Impl(i) if !test_only(&i.attrs) => {
                if let syn::Type::Path(ty) = &*i.self_ty
                    && let Some(segment) = ty.path.segments.last()
                {
                    self.enter('#', &segment.ident, |v| syn::visit::visit_item_impl(v, i));
                } else {
                    syn::visit::visit_item_impl(self, i)
                }
            }
            Item::Const(c) if !test_only(&c.attrs) => self.visit_item_const(c),
            Item::Trait(t) if !test_only(&t.attrs) => syn::visit::visit_item_trait(self, t),
            Item::Static(s) if !test_only(&s.attrs) => syn::visit::visit_item_static(self, s),
            _ => (),
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        match item {
            syn::ImplItem::Fn(f) if !test_only(&f.attrs) => {
                self.enter('#', &f.sig.ident, |v| syn::visit::visit_impl_item_fn(v, f))
            }
            syn::ImplItem::Const(c) if !test_only(&c.attrs) => {
                syn::visit::visit_impl_item_const(self, c)
            }
            _ => (),
        }
    }

    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        if !test_only(&f.attrs) {
            self.enter('#', &f.sig.ident, |v| syn::visit::visit_trait_item_fn(v, f));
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
                        self.key(&t.ident.to_string(), arg, "");
                    }
                }
                (Some(f), _)
                    if f.ident == "hint"
                        && self.manual.contains_key(&format!("{}:@", self.module)) =>
                {
                    if let Some(arg) = call.args.first() {
                        self.key("hint", arg, "");
                    }
                }
                _ => (),
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if (call.method == "get" || call.method == "remove")
            && let Expr::Path(p) = &*call.receiver
            && let Some(id) = p.path.get_ident()
            && let Some(arg) = call.args.first()
        {
            let receiver = if id == "table" {
                String::new()
            } else {
                id.to_string()
            };
            if self
                .manual
                .contains_key(&format!("{}:@{receiver}", self.module))
            {
                self.key(&call.method.to_string(), arg, &receiver);
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_item_const(&mut self, c: &'ast syn::ItemConst) {
        if let Some(name) = setting_name(c)
            && (descriptor(c)
                || (self.manual.contains_key(&format!("{}:@", self.module))
                    && crate::rust_source::re!(r"^[a-z][a-z0-9_]*$").is_match(&name)))
        {
            self.record(&format!("@{}", c.ident), &name, "");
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
