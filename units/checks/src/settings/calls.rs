//! Settings accessed through calls and named descriptors.
use super::records::{Records, Targets, join};
use super::{
    RULE, Readers, literal,
    metadata::{Discovered, Setting, scalar},
    test_only,
};
use crate::finding::Finding;
use std::collections::BTreeSet;
use syn::{Expr, visit::Visit};

pub(super) struct KeyUse {
    active: u64,
    file: String,
    scope: String,
    reader: String,
    path: syn::Path,
    receiver: String,
    setting: Setting,
}

// Manual tables use key constants and literal lookups instead of serde.
pub(super) struct Calls<'a> {
    pub matched: &'a mut BTreeSet<String>,
    pub targets: Targets,
    pub path: String,
    pub scope: String,
    pub manual: &'a Readers,
    pub pending: Vec<KeyUse>,
    pub block: Option<usize>,
    pub records: &'a mut Records,
    pub actual: &'a mut Discovered,
    pub out: &'a mut crate::finding::Report,
    pub roots: &'a mut Vec<(String, syn::Type, String, u64)>,
}

impl Calls<'_> {
    fn within(&mut self, attrs: &[syn::Attribute], visit: impl FnOnce(&mut Self)) {
        let outer = self.targets;
        self.targets = outer.with(attrs);
        if self.targets.possible != 0 && !test_only(attrs) {
            visit(self);
        }
        self.targets = outer;
    }

    fn module(&self) -> &str {
        self.scope.split('#').next().unwrap()
    }

    fn constant(
        &mut self,
        id: &syn::Ident,
        ty: &syn::Type,
        expr: &Expr,
        attrs: &[syn::Attribute],
        associated: bool,
    ) {
        if let Some(key) = literal(expr) {
            if associated {
                self.records
                    .associated_constant(&self.scope, id, key, self.targets.possible);
            } else {
                self.records
                    .constant(&self.scope, id, key, self.targets.possible);
            }
        }
        if let Some(name) = setting_name(expr)
            && (descriptor(ty)
                || (self.manual.contains_key(&format!("{}:@", self.module()))
                    && crate::rust_source::re!(r"^[a-z][a-z0-9_]*$").is_match(&name)))
        {
            let setting = if let Expr::Struct(value) = expr {
                let default = value.fields.iter().find_map(|f| match &f.member {
                    syn::Member::Named(id) if id == "default" => scalar(&f.expr),
                    _ => None,
                });
                Setting::new(attrs, default.as_deref().unwrap_or("unspecified"), "file")
            } else {
                Setting::new(attrs, "unspecified", "no")
            };
            self.record(&format!("@{id}"), &name, "", setting);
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
        self.roots.push((
            self.scope.clone(),
            ty.clone(),
            prefix,
            self.targets.possible,
        ));
    }

    fn key(&mut self, reader: &str, expr: &Expr, receiver: &str, setting: Setting) {
        if let Expr::Path(p) = expr {
            self.pending.push(KeyUse {
                active: self.targets.possible,
                file: self.path.clone(),
                scope: self.scope.clone(),
                reader: reader.into(),
                path: p.path.clone(),
                receiver: receiver.into(),
                setting,
            });
        } else if let Some(key) = literal(expr) {
            self.record(reader, &key, receiver, setting);
        } else {
            let file = self.path.clone();
            self.unresolved_key(&file, reader);
        }
    }

    // Imports and constants can follow their uses, even in a different file.
    pub fn finish(mut self) {
        for usage in std::mem::take(&mut self.pending) {
            self.scope = usage.scope;
            let keys = self.records.keys(&self.scope, &usage.path, usage.active);
            if keys.is_empty() {
                self.unresolved_key(&usage.file, &usage.reader);
            } else {
                for key in keys {
                    self.record(&usage.reader, &key, &usage.receiver, usage.setting.clone());
                }
            }
        }
    }

    fn unresolved_key(&mut self, file: &str, reader: &str) {
        if matches!(reader, "Every" | "Count")
            && !self.manual.contains_key(&format!("{}:@", self.module()))
        {
            self.out.push(Finding::new(
                RULE,
                file,
                format!(
                    "{}:{reader} key must be a string literal or constant",
                    self.module()
                ),
            ));
        }
    }

    fn record(&mut self, reader: &str, key: &str, receiver: &str, setting: Setting) {
        let registration = format!("{}:@{receiver}", self.module());
        let prefixes = self.manual.get(&registration);
        if prefixes.is_some() {
            self.matched.insert(registration);
        }
        let reader = format!("{}:{reader}", self.module());
        if prefixes.is_none() && !receiver.is_empty() {
            return;
        }
        if let Some(prefixes) = prefixes {
            for prefix in prefixes {
                self.actual.add(&reader, join(prefix, key), setting.clone());
            }
        } else {
            self.actual.add(&reader, key.into(), setting);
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
    fn visit_expr_block(&mut self, expr: &'ast syn::ExprBlock) {
        self.within(&expr.attrs, |this| syn::visit::visit_expr_block(this, expr));
    }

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
        self.within(&local.attrs, |this| {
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
                            this.loaded(c, &pat.ty);
                            break;
                        }
                        _ => break,
                    }
                }
            }
            syn::visit::visit_local(this, local);
        });
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        use syn::Item;
        match item {
            Item::Struct(s) => self.within(&s.attrs, |v| {
                v.records.add(&v.scope, &s.ident, item, v.targets)
            }),
            Item::Enum(e) => self.within(&e.attrs, |v| {
                v.records.add(&v.scope, &e.ident, item, v.targets)
            }),
            Item::Use(u) => self.within(&u.attrs, |v| v.records.import(&v.scope, u, v.targets)),
            Item::Mod(m) => self.within(&m.attrs, |v| {
                v.records.binding(&v.scope, &m.ident, v.targets);
                v.enter('/', &m.ident, |v| {
                    v.actual.module(&v.scope, &m.attrs, v.out);
                    syn::visit::visit_item_mod(v, m);
                });
            }),
            Item::Fn(f) => self.within(&f.attrs, |v| {
                v.enter('#', &f.sig.ident, |v| syn::visit::visit_item_fn(v, f))
            }),
            Item::Impl(i) => self.within(&i.attrs, |v| {
                if let syn::Type::Path(ty) = &*i.self_ty
                    && let Some(segment) = ty.path.segments.last()
                {
                    v.enter('#', &segment.ident, |v| syn::visit::visit_item_impl(v, i));
                } else {
                    syn::visit::visit_item_impl(v, i)
                }
            }),
            Item::Const(c) => self.within(&c.attrs, |v| v.visit_item_const(c)),
            Item::Trait(t) => self.within(&t.attrs, |v| {
                v.enter('#', &t.ident, |v| syn::visit::visit_item_trait(v, t))
            }),
            Item::Static(s) => self.within(&s.attrs, |v| syn::visit::visit_item_static(v, s)),
            _ => (),
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        match item {
            syn::ImplItem::Fn(f) => self.within(&f.attrs, |v| {
                v.enter('#', &f.sig.ident, |v| syn::visit::visit_impl_item_fn(v, f))
            }),
            syn::ImplItem::Const(c) => self.within(&c.attrs, |v| {
                v.constant(&c.ident, &c.ty, &c.expr, &c.attrs, true);
                syn::visit::visit_impl_item_const(v, c)
            }),
            _ => (),
        }
    }

    fn visit_trait_item_const(&mut self, c: &'ast syn::TraitItemConst) {
        self.within(&c.attrs, |this| {
            if let Some((_, expr)) = &c.default {
                this.constant(&c.ident, &c.ty, expr, &c.attrs, true);
                syn::visit::visit_trait_item_const(this, c);
            }
        });
    }

    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        self.within(&f.attrs, |this| {
            this.enter('#', &f.sig.ident, |v| syn::visit::visit_trait_item_fn(v, f));
        });
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        self.within(&call.attrs, |this| {
            if let Expr::Path(p) = &*call.func {
                let mut parts = p.path.segments.iter().rev();
                match (parts.next(), parts.next()) {
                    (Some(f), _) if f.ident == "load_from" => {
                        if let syn::PathArguments::AngleBracketed(args) = &f.arguments
                            && let Some(syn::GenericArgument::Type(ty)) = args.args.first()
                        {
                            this.loaded(call, ty);
                        }
                    }
                    (Some(f), Some(t))
                        if f.ident == "new" && (t.ident == "Every" || t.ident == "Count") =>
                    {
                        if let Some(arg) = call.args.get(1) {
                            let mut default = call
                                .args
                                .get(2)
                                .and_then(scalar)
                                .unwrap_or_else(|| "unspecified".into());
                            if t.ident == "Every" && default.parse::<u64>().is_ok() {
                                default.push('s');
                            }
                            this.key(
                                &t.ident.to_string(),
                                arg,
                                "",
                                Setting::new(&call.attrs, &default, "file"),
                            );
                        }
                    }
                    (Some(f), _)
                        if f.ident == "hint"
                            && this.manual.contains_key(&format!("{}:@", this.module())) =>
                    {
                        if let Some(arg) = call.args.first() {
                            this.key(
                                "hint",
                                arg,
                                "",
                                Setting::new(&call.attrs, "unspecified", "no"),
                            );
                        }
                    }
                    _ => (),
                }
            }
            syn::visit::visit_expr_call(this, call);
        });
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.within(&call.attrs, |this| {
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
                if this
                    .manual
                    .contains_key(&format!("{}:@{receiver}", this.module()))
                {
                    this.key(
                        &call.method.to_string(),
                        arg,
                        &receiver,
                        Setting::new(&call.attrs, "unspecified", "no"),
                    );
                }
            }
            syn::visit::visit_expr_method_call(this, call);
        });
    }

    fn visit_item_const(&mut self, c: &'ast syn::ItemConst) {
        self.records.binding(&self.scope, &c.ident, self.targets);
        self.constant(&c.ident, &c.ty, &c.expr, &c.attrs, false);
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
