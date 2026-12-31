//! Settings accessed through calls and named descriptors.
use super::records::{Records, join};
use super::{Readers, literal, test_only};
use std::collections::BTreeSet;
use syn::{Expr, visit::Visit};

pub(super) struct KeyUse {
    scope: String,
    reader: String,
    path: syn::Path,
    receiver: String,
}

// Manual tables use key constants and literal lookups instead of serde.
pub(super) struct Calls<'a> {
    pub matched: &'a mut BTreeSet<String>,
    pub scope: String,
    pub manual: &'a Readers,
    pub pending: Vec<KeyUse>,
    pub block: Option<usize>,
    pub records: &'a mut Records,
    pub actual: &'a mut Readers,
    pub roots: &'a mut Vec<(String, syn::Type, String)>,
}

impl Calls<'_> {
    fn module(&self) -> &str {
        self.scope.split('#').next().unwrap()
    }

    fn constant(&mut self, id: &syn::Ident, ty: &syn::Type, expr: &Expr, associated: bool) {
        if let Some(key) = literal(expr) {
            if associated {
                self.records.associated_constant(&self.scope, id, key);
            } else {
                self.records.constant(&self.scope, id, key);
            }
        }
        if let Some(name) = setting_name(expr)
            && (descriptor(ty)
                || (self.manual.contains_key(&format!("{}:@", self.module()))
                    && crate::rust_source::re!(r"^[a-z][a-z0-9_]*$").is_match(&name)))
        {
            self.record(&format!("@{id}"), &name, "");
        }
    }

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
        let prefix = if self.module().split('/').next() == Some(table.as_str()) {
            String::new()
        } else {
            table
        };
        self.roots.push((self.scope.clone(), ty.clone(), prefix));
    }

    fn key(&mut self, reader: &str, expr: &Expr, receiver: &str) {
        if let Expr::Path(p) = expr {
            self.pending.push(KeyUse {
                scope: self.scope.clone(),
                reader: reader.into(),
                path: p.path.clone(),
                receiver: receiver.into(),
            });
        } else if let Some(key) = literal(expr) {
            self.record(reader, &key, receiver);
        }
    }

    // Imports and constants can follow their uses, even in a different file.
    pub fn finish(mut self) {
        for usage in std::mem::take(&mut self.pending) {
            self.scope = usage.scope;
            for key in self.records.keys(&self.scope, &usage.path) {
                self.record(&usage.reader, &key, &usage.receiver);
            }
        }
    }

    fn record(&mut self, reader: &str, key: &str, receiver: &str) {
        let registration = format!("{}:@{receiver}", self.module());
        let prefixes = self.manual.get(&registration);
        if prefixes.is_some() {
            self.matched.insert(registration);
        }
        let reader = format!("{}:{reader}", self.module());
        if prefixes.is_none() && !receiver.is_empty() {
            return;
        }
        let keys = self.actual.entry(reader).or_default();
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
        let outer = self.block.take();
        visit(self);
        self.block = outer;
        self.scope.truncate(len);
    }
}

impl<'ast> Visit<'ast> for Calls<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        // The function body already has a scope. Keep nested imports and
        // constant shadows from affecting calls in sibling blocks.
        let len = self.scope.len();
        let body = self.block.is_none();
        let number = self.block.get_or_insert(0);
        if !body
            && block
                .stmts
                .iter()
                .any(|s| matches!(s, syn::Stmt::Item(syn::Item::Use(_) | syn::Item::Const(_))))
        {
            *number += 1;
            self.scope.push_str(&format!("#block{number}"));
        }
        syn::visit::visit_block(self, block);
        self.scope.truncate(len);
        if body {
            self.block = None;
        }
    }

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
                self.records.binding(&self.scope, &s.ident, &s.attrs);
                self.records.add(&self.scope, &s.ident, item)
            }
            Item::Enum(e) if !test_only(&e.attrs) => {
                self.records.binding(&self.scope, &e.ident, &e.attrs);
                self.records.add(&self.scope, &e.ident, item)
            }
            Item::Use(u) if !test_only(&u.attrs) => self.records.import(&self.scope, u),
            Item::Mod(m) if !test_only(&m.attrs) => {
                self.records.binding(&self.scope, &m.ident, &m.attrs);
                self.enter('/', &m.ident, |v| syn::visit::visit_item_mod(v, m));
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
            Item::Trait(t) if !test_only(&t.attrs) => {
                self.enter('#', &t.ident, |v| syn::visit::visit_item_trait(v, t))
            }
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
                self.constant(&c.ident, &c.ty, &c.expr, true);
                syn::visit::visit_impl_item_const(self, c)
            }
            _ => (),
        }
    }

    fn visit_trait_item_const(&mut self, c: &'ast syn::TraitItemConst) {
        if !test_only(&c.attrs)
            && let Some((_, expr)) = &c.default
        {
            self.constant(&c.ident, &c.ty, expr, true);
            syn::visit::visit_trait_item_const(self, c);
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
                        && self.manual.contains_key(&format!("{}:@", self.module())) =>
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
                .contains_key(&format!("{}:@{receiver}", self.module()))
            {
                self.key(&call.method.to_string(), arg, &receiver);
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_item_const(&mut self, c: &'ast syn::ItemConst) {
        self.records.binding(&self.scope, &c.ident, &c.attrs);
        self.constant(&c.ident, &c.ty, &c.expr, false);
        syn::visit::visit_item_const(self, c);
    }
}

// Roles uses descriptors instead of a deserialized struct.
fn setting_name(expr: &Expr) -> Option<String> {
    let Expr::Struct(value) = expr else {
        return literal(expr);
    };
    value.fields.iter().find_map(|f| match &f.member {
        syn::Member::Named(id) if id == "name" => literal(&f.expr),
        _ => None,
    })
}

fn descriptor(ty: &syn::Type) -> bool {
    let syn::Type::Path(t) = ty else {
        return false;
    };
    ["Wait", "Count", "Switch"]
        .iter()
        .any(|name| t.path.is_ident(*name))
}
