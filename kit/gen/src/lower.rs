//! Lowers JSON Schema definitions (in the restricted words of `contracts/README.md`) into a
//! typed Rust IR for one contract module.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;

use serde_json::Value;

use super::store::{MAX_DEPTH, Store};

/// One schema fragment together with the canonical file it came from, so relative `$ref`s
/// always resolve against the originating file.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub file: PathBuf,
    pub value: Value,
}

/// Lowered contents of one contract module (`pub mod <id_snake>`).
#[derive(Debug)]
pub(crate) struct ContractIr {
    pub id: String,
    pub kind: String,
    pub version: u32,
    pub body: BodyKind,
    pub items: Vec<TypeDef>,
    pub value_fields: usize,
}

/// How the top-level `pub struct Body` is represented.
#[derive(Debug)]
pub(crate) enum BodyKind {
    Struct(StructDef),
    Unit,
    Transparent(RustType),
}

/// A named type generated inside a contract module.
#[derive(Debug)]
pub(crate) enum TypeDef {
    Struct(StructDef),
    Enum(EnumDef),
}

#[derive(Debug)]
pub(crate) struct StructDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
    /// Type of values in the flattened unknown-fields map.
    pub extra_field: String,
    pub extra_value: RustType,
}

#[derive(Debug)]
pub(crate) struct FieldDef {
    pub json_name: String,
    pub rust_name: String,
    pub ty: FieldType,
}

/// Exact optionality and nullability of a struct field, so absent, `null`, and present values
/// all round-trip equal.
#[derive(Debug, Clone)]
pub(crate) enum FieldType {
    /// Required at top level, non-null (`pub x: T`).
    Required(RustType),
    /// Required at top level, nullable (`pub x: Option<T>`, serialized as `null` when `None`).
    RequiredNullable(RustType),
    /// Optional, non-null (`Option<T>` with `skip_serializing_if = "Option::is_none"`).
    /// Uses `some_value` / `some_unit` when `T` is `Value` / `Null`.
    Optional(RustType),
    /// Optional and nullable (`Option<Option<T>>` with `some_option`).
    OptionalNullable(RustType),
}

#[derive(Debug)]
pub(crate) struct EnumDef {
    pub name: String,
    pub variants: Vec<(String, String)>, // (RustVariant, json_string)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RustType {
    String,
    U64,
    I64,
    F64,
    Bool,
    Null,
    Value,
    Vec(Box<RustType>),
    Map(Box<RustType>),
    Option(Box<RustType>),
    Named(String),
    Open(String),
}

/// Coarse JSON value kind for merging schemas across overlays and `oneOf` branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JsonKind {
    Null,
    Bool,
    Integer,
    Number,
    String,
    Array,
    Object,
}

/// One resolved AND-chain of overlays (a node plus every `$ref` it follows), keeping any
/// `oneOf` branches attached with their own originating files.
#[derive(Debug, Clone, Default)]
struct Flat {
    types: BTreeSet<JsonKind>,
    has_type_word: bool,
    consts: Vec<Value>,
    enums: Vec<Vec<Value>>,
    open_list: Option<Vec<String>>,
    /// Smallest lower bound seen across overlays (if any).
    minimum: Option<f64>,
    required: BTreeSet<String>,
    properties: BTreeMap<String, Vec<Node>>,
    additional_properties: Vec<Node>,
    items: Vec<Node>,
    one_ofs: Vec<Vec<Node>>,
}

/// Lower one contract schema into its module IR.
pub(crate) fn lower_contract(
    store: &mut Store,
    id: &str,
    kind: &str,
    version: u32,
    root_file: PathBuf,
    root_schema: Value,
) -> io::Result<ContractIr> {
    let mut ctx = LowerCtx {
        store,
        used_names: BTreeSet::from(["Body".to_owned()]),
        items: Vec::new(),
        value_fields: 0,
    };
    let root_node = Node {
        file: root_file,
        value: root_schema,
    };
    let (body_ty, root_struct) = ctx.lower_top(root_node)?;
    let body = match root_struct {
        Some(s) => BodyKind::Struct(s),
        None => match body_ty {
            RustType::Null => BodyKind::Unit,
            other => BodyKind::Transparent(other),
        },
    };
    Ok(ContractIr {
        id: id.to_owned(),
        kind: kind.to_owned(),
        version,
        body,
        items: ctx.items,
        value_fields: ctx.value_fields,
    })
}

struct LowerCtx<'a> {
    store: &'a mut Store,
    used_names: BTreeSet<String>,
    items: Vec<TypeDef>,
    value_fields: usize,
}

impl<'a> LowerCtx<'a> {
    /// Allocate a unique PascalCase type name in this module.
    fn alloc_name(&mut self, parent: &str, hint: &str) -> String {
        let base = to_pascal_case(hint);
        if !base.is_empty() && !self.used_names.contains(&base) {
            self.used_names.insert(base.clone());
            return base;
        }
        let prefixed = format!("{}{}", to_pascal_case(parent), base);
        if !prefixed.is_empty() && !self.used_names.contains(&prefixed) {
            self.used_names.insert(prefixed.clone());
            return prefixed;
        }
        let stem = if !prefixed.is_empty() {
            prefixed
        } else {
            "Type".to_owned()
        };
        let mut n = 2usize;
        loop {
            let candidate = format!("{stem}{n}");
            if !self.used_names.contains(&candidate) {
                self.used_names.insert(candidate.clone());
                return candidate;
            }
            n += 1;
        }
    }

    fn push_enum(&mut self, parent: &str, hint: &str, values: &[String]) -> String {
        let name = self.alloc_name(parent, hint);
        let mut seen_variants = BTreeSet::new();
        let mut variants = Vec::with_capacity(values.len());
        for raw in values {
            let base = to_pascal_case(raw);
            let mut variant = if base.is_empty() {
                "Empty".to_owned()
            } else {
                base
            };
            if variant.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                variant.insert(0, 'V');
            }
            if !seen_variants.insert(variant.clone()) {
                let mut n = 2usize;
                loop {
                    let candidate = format!("{variant}{n}");
                    if seen_variants.insert(candidate.clone()) {
                        variant = candidate;
                        break;
                    }
                    n += 1;
                }
            }
            variants.push((variant, raw.clone()));
        }
        self.items.push(TypeDef::Enum(EnumDef {
            name: name.clone(),
            variants,
        }));
        name
    }

    /// Lower the top-level schema of a contract. If it lowers to a struct, return it directly
    /// as `Body` rather than wrapping it in a transparent newtype.
    fn lower_top(&mut self, root: Node) -> io::Result<(RustType, Option<StructDef>)> {
        let flat = self.flatten_and(&[root], 0)?;
        if let Some(s) = self.try_lower_object(&flat, "Body", true, 0)? {
            return Ok((RustType::Named("Body".into()), Some(s)));
        }
        let (ty, nullable) = self.lower_flat(&flat, "Body", "Body", 0)?;
        let final_ty = if nullable { wrap_option(ty) } else { ty };
        Ok((final_ty, None))
    }

    /// Flatten a list of AND-combined schema nodes (a schema plus its `$ref` chain).
    fn flatten_and(&mut self, nodes: &[Node], depth: usize) -> io::Result<Flat> {
        let mut flat = Flat::default();
        for node in nodes {
            self.merge_and_node(node, &mut flat, depth)?;
        }
        Ok(flat)
    }

    fn merge_and_node(&mut self, node: &Node, out: &mut Flat, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Ok(());
        }
        let Some(obj) = node.value.as_object() else {
            return Ok(());
        };
        if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
            let (target_file, target_val) = self.store.resolve(&node.file, reference)?;
            let target = Node {
                file: target_file,
                value: target_val,
            };
            self.merge_and_node(&target, out, depth + 1)?;
        }
        if let Some(t) = obj.get("type") {
            let mut cur = BTreeSet::new();
            match t {
                Value::String(s) => {
                    if let Some(k) = parse_json_kind(s) {
                        cur.insert(k);
                    }
                }
                Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str()
                            && let Some(k) = parse_json_kind(s)
                        {
                            cur.insert(k);
                        }
                    }
                }
                _ => {}
            }
            if !cur.is_empty() {
                if out.has_type_word {
                    let inter: BTreeSet<JsonKind> = out.types.intersection(&cur).copied().collect();
                    if !inter.is_empty() {
                        out.types = inter;
                    } else {
                        out.types.extend(cur);
                    }
                } else {
                    out.types = cur;
                    out.has_type_word = true;
                }
            }
        }
        if let Some(c) = obj.get("const") {
            out.consts.push(c.clone());
        }
        if let Some(Value::Array(e)) = obj.get("enum") {
            out.enums.push(e.clone());
        }
        if let Some(desc) = obj.get("description").and_then(Value::as_str)
            && let Some(vals) = parse_open_list(desc)
        {
            out.open_list = Some(vals);
        }
        if let Some(m) = obj.get("minimum").and_then(Value::as_f64) {
            out.minimum = Some(match out.minimum {
                Some(prev) => prev.max(m),
                None => m,
            });
        }
        if let Some(Value::Array(req)) = obj.get("required") {
            for r in req.iter().filter_map(Value::as_str) {
                out.required.insert(r.to_owned());
            }
        }
        if let Some(Value::Object(props)) = obj.get("properties") {
            for (k, v) in props {
                out.properties.entry(k.clone()).or_default().push(Node {
                    file: node.file.clone(),
                    value: v.clone(),
                });
            }
        }
        if let Some(ap) = obj.get("additionalProperties")
            && ap.is_object()
        {
            out.additional_properties.push(Node {
                file: node.file.clone(),
                value: ap.clone(),
            });
        }
        if let Some(items) = obj.get("items")
            && items.is_object()
        {
            out.items.push(Node {
                file: node.file.clone(),
                value: items.clone(),
            });
        }
        if let Some(Value::Array(branches)) = obj.get("oneOf") {
            let mut list = Vec::with_capacity(branches.len());
            for b in branches {
                list.push(Node {
                    file: node.file.clone(),
                    value: b.clone(),
                });
            }
            if !list.is_empty() {
                out.one_ofs.push(list);
            }
        }
        Ok(())
    }

    /// Lower an OR-union of multiple schema alternatives (e.g. a field defined differently across
    /// `oneOf` branches, plus optional top-level AND-base schemas).
    fn lower_field_alternatives(
        &mut self,
        base: &[Node],
        branch_alts: &[Vec<Node>],
        has_unrefined_base: bool,
        parent: &str,
        hint: &str,
        depth: usize,
    ) -> io::Result<(RustType, bool)> {
        if branch_alts.is_empty() {
            let flat = self.flatten_and(base, depth)?;
            return self.lower_flat(&flat, parent, hint, depth);
        }
        let base_flat = if base.is_empty() {
            None
        } else {
            let mut bf = self.flatten_and(base, depth)?;
            self.strip_forbid_one_ofs(&mut bf)?;
            bf.one_ofs.clear();
            Some(bf)
        };
        // Build one or more leaf Flats per alternative (expanding any nested `oneOf`s!).
        let mut flats = Vec::new();
        for alt in branch_alts {
            let mut combined = base.to_vec();
            combined.extend(alt.iter().cloned());
            let mut flat = self.flatten_and(&combined, depth)?;
            self.strip_forbid_one_ofs(&mut flat)?;
            // Strip non-empty array constraint `oneOf` so arrays don't expand into empty const + array.
            if is_non_empty_array_one_of(&flat) {
                flat.one_ofs.clear();
            }
            if !flat.one_ofs.is_empty() && depth < MAX_DEPTH {
                flats.extend(self.expand_one_of_leaves(&flat, depth)?);
            } else {
                flats.push(flat);
            }
        }
        self.lower_or_flats(
            base_flat.as_ref(),
            &flats,
            has_unrefined_base,
            parent,
            hint,
            depth,
        )
    }

    /// Remove forbid-rule `oneOf` arrays: a `oneOf` on an object that has a catch-all branch
    /// (`{}` or `{"type": "object"}` with no constraints) only rules out the other branches
    /// (`contracts/README.md`, "Lists of values").
    fn strip_forbid_one_ofs(&mut self, flat: &mut Flat) -> io::Result<()> {
        if flat.one_ofs.is_empty() {
            return Ok(());
        }
        let top_kinds = effective_kinds_without_oneof(flat);
        let is_obj_parent = top_kinds.is_empty() || top_kinds.contains(&JsonKind::Object);
        if !is_obj_parent {
            return Ok(());
        }
        let mut kept = Vec::with_capacity(flat.one_ofs.len());
        for branches in std::mem::take(&mut flat.one_ofs) {
            let mut has_catch_all = false;
            for b in &branches {
                if self.is_catch_all_object_branch(b, 0)? {
                    has_catch_all = true;
                    break;
                }
            }
            if !has_catch_all {
                kept.push(branches);
            }
        }
        flat.one_ofs = kept;
        Ok(())
    }

    fn is_catch_all_object_branch(&mut self, node: &Node, depth: usize) -> io::Result<bool> {
        if depth > MAX_DEPTH {
            return Ok(false);
        }
        let Some(obj) = node.value.as_object() else {
            return Ok(false);
        };
        if let Some(r) = obj.get("$ref").and_then(Value::as_str) {
            if obj.len() > 2 || (obj.len() == 2 && !obj.contains_key("description")) {
                return Ok(false);
            }
            let (tf, tv) = self.store.resolve(&node.file, r)?;
            return self.is_catch_all_object_branch(
                &Node {
                    file: tf,
                    value: tv,
                },
                depth + 1,
            );
        }
        for (k, v) in obj {
            match k.as_str() {
                "description" | "$schema" | "default" => {}
                "type" if v.as_str() == Some("object") => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Lower a single flattened node, returning `(RustType, nullable)`.
    fn lower_flat(
        &mut self,
        flat: &Flat,
        parent: &str,
        hint: &str,
        depth: usize,
    ) -> io::Result<(RustType, bool)> {
        let mut flat = flat.clone();
        self.strip_forbid_one_ofs(&mut flat)?;
        // 1. If there are `oneOf`s, expand and merge them.
        if !flat.one_ofs.is_empty() {
            return self.lower_with_one_ofs(&flat, parent, hint, depth);
        }

        // 2. Check for pure object (with properties or additionalProperties or explicit object type).
        let kinds = effective_kinds(&flat);
        let nullable = kinds.contains(&JsonKind::Null) && kinds.len() > 1;
        let non_null: Vec<JsonKind> = kinds
            .iter()
            .copied()
            .filter(|k| *k != JsonKind::Null)
            .collect();

        if non_null.is_empty() {
            if kinds.contains(&JsonKind::Null) {
                return Ok((RustType::Null, false));
            }
            // Untyped schema `{}` (accepts any JSON value).
            if !is_forbidden(&flat) {
                self.value_fields += 1;
            }
            return Ok((RustType::Value, false));
        }

        // Multiple incompatible non-null types -> serde_json::Value.
        if non_null.len() > 1 {
            if non_null.len() == 2
                && non_null.contains(&JsonKind::Integer)
                && non_null.contains(&JsonKind::Number)
            {
                return Ok((RustType::F64, nullable));
            }
            self.value_fields += 1;
            return Ok((RustType::Value, false));
        }

        let ty = match non_null[0] {
            JsonKind::Null => RustType::Null,
            JsonKind::Bool => RustType::Bool,
            JsonKind::Integer => {
                if is_non_negative_int(&flat) {
                    RustType::U64
                } else {
                    RustType::I64
                }
            }
            JsonKind::Number => RustType::F64,
            JsonKind::String => self.lower_string(&flat, parent, hint),
            JsonKind::Array => {
                let elem = if flat.items.is_empty() {
                    RustType::Value
                } else {
                    let elem_flat = self.flatten_and(&flat.items, depth + 1)?;
                    let (t, opt) =
                        self.lower_flat(&elem_flat, parent, &format!("{hint}_item"), depth + 1)?;
                    if opt { wrap_option(t) } else { t }
                };
                RustType::Vec(Box::new(elem))
            }
            JsonKind::Object => {
                if !flat.properties.is_empty() {
                    let name = self.alloc_name(parent, hint);
                    if let Some(s) = self.try_lower_object(&flat, &name, false, depth)? {
                        self.items.push(TypeDef::Struct(s));
                        RustType::Named(name)
                    } else {
                        RustType::Map(Box::new(RustType::Value))
                    }
                } else if !flat.additional_properties.is_empty() {
                    let val_flat = self.flatten_and(&flat.additional_properties, depth + 1)?;
                    let (t, opt) =
                        self.lower_flat(&val_flat, parent, &format!("{hint}_value"), depth + 1)?;
                    let val_ty = if opt { wrap_option(t) } else { t };
                    RustType::Map(Box::new(val_ty))
                } else {
                    RustType::Map(Box::new(RustType::Value))
                }
            }
        };
        Ok((ty, nullable))
    }

    fn lower_string(&mut self, flat: &Flat, parent: &str, hint: &str) -> RustType {
        // Closed enum of strings (filtering out null, which was already recorded as `nullable`).
        if let Some(values) = closed_string_enum(flat) {
            let name = self.push_enum(parent, hint, &values);
            return RustType::Named(name);
        }
        // Open list documented in `description`.
        if let Some(ref values) = flat.open_list {
            let name = self.push_enum(parent, hint, values);
            return RustType::Open(name);
        }
        RustType::String
    }

    /// Lower a flattened schema that contains one or more `oneOf` arrays.
    fn lower_with_one_ofs(
        &mut self,
        flat: &Flat,
        parent: &str,
        hint: &str,
        depth: usize,
    ) -> io::Result<(RustType, bool)> {
        // Special case: non-empty array idiom `{"type": "array", "items": ..., "oneOf": [{"const": []}, {"type": "array"}]}`.
        if is_non_empty_array_one_of(flat) {
            let mut stripped = flat.clone();
            stripped.one_ofs.clear();
            return self.lower_flat(&stripped, parent, hint, depth);
        }

        // Expand leaf branches from `flat.one_ofs`.
        let leaves = self.expand_one_of_leaves(flat, depth)?;
        let mut base = flat.clone();
        base.one_ofs.clear();
        self.lower_or_flats(Some(&base), &leaves, false, parent, hint, depth)
    }

    /// Expand nested `oneOf`s into leaf `Flat` branches (capped to prevent blowup).
    fn expand_one_of_leaves(&mut self, flat: &Flat, depth: usize) -> io::Result<Vec<Flat>> {
        let mut base = flat.clone();
        self.strip_forbid_one_ofs(&mut base)?;
        let one_ofs = std::mem::take(&mut base.one_ofs);
        if one_ofs.is_empty() {
            return Ok(vec![base]);
        }
        // Start from the first oneOf; if there are additional oneOf arrays on the same object,
        // expand them if the total stays <= 64, otherwise merge their properties into all leaves.
        let mut current = vec![base];
        for branches in one_ofs {
            if current.len().saturating_mul(branches.len()) > 64 {
                let mut combined = Flat::default();
                for cur in &current {
                    merge_flat_as_or(&mut combined, cur);
                }
                for b in &branches {
                    let bf = self.flatten_and(std::slice::from_ref(b), depth + 1)?;
                    merge_flat_as_or(&mut combined, &bf);
                }
                return Ok(vec![combined]);
            }
            let mut next = Vec::new();
            for cur in &current {
                for b in &branches {
                    let mut branch_flat = cur.clone();
                    self.merge_and_node(b, &mut branch_flat, depth + 1)?;
                    self.strip_forbid_one_ofs(&mut branch_flat)?;
                    if !branch_flat.one_ofs.is_empty() && depth < MAX_DEPTH {
                        let sub = self.expand_one_of_leaves(&branch_flat, depth + 1)?;
                        next.extend(sub);
                    } else {
                        next.push(branch_flat);
                    }
                }
            }
            current = next;
        }
        Ok(current)
    }

    /// Lower an OR-union of leaf `Flat` branches (with optional top-level `base` for requiredness).
    fn lower_or_flats(
        &mut self,
        base: Option<&Flat>,
        branches: &[Flat],
        has_unrefined_base: bool,
        parent: &str,
        hint: &str,
        depth: usize,
    ) -> io::Result<(RustType, bool)> {
        let mut nullable = false;
        let mut non_null_branches: Vec<&Flat> = Vec::new();
        for b in branches {
            // `enum: []` forbids a field in this branch and never matches any value.
            if is_forbidden(b) {
                continue;
            }
            let ks = effective_kinds(b);
            if ks.len() == 1 && ks.contains(&JsonKind::Null) {
                nullable = true;
            } else {
                if ks.contains(&JsonKind::Null) {
                    nullable = true;
                }
                non_null_branches.push(b);
            }
        }
        if non_null_branches.is_empty() {
            if nullable {
                return Ok((RustType::Null, false));
            }
            // All branches forbid this key (`enum: []`); no valid JSON ever supplies it.
            return Ok((RustType::Value, false));
        }

        // Gather all non-null kinds across all non-null branches.
        let mut union_kinds = BTreeSet::new();
        let mut any_untyped = false;
        for b in &non_null_branches {
            let ks = effective_kinds(b);
            let nn: Vec<JsonKind> = ks
                .iter()
                .copied()
                .filter(|k| *k != JsonKind::Null)
                .collect();
            if nn.is_empty() {
                any_untyped = true;
            } else {
                union_kinds.extend(nn);
            }
        }

        // If the outer base already tells us it's an object (or all typed branches are object),
        // an empty branch like `{}` is still an object constraint.
        if any_untyped && union_kinds.len() == 1 && union_kinds.contains(&JsonKind::Object) {
            any_untyped = false;
        }

        if any_untyped || union_kinds.is_empty() {
            self.value_fields += 1;
            return Ok((RustType::Value, false));
        }

        // Non-zero number idiom (`number` + `const: 0` which is `integer`) -> `f64`.
        if union_kinds.len() == 2
            && union_kinds.contains(&JsonKind::Integer)
            && union_kinds.contains(&JsonKind::Number)
        {
            return Ok((RustType::F64, nullable));
        }

        // Multiple incompatible non-null types -> serde_json::Value.
        if union_kinds.len() > 1 {
            self.value_fields += 1;
            return Ok((RustType::Value, false));
        }

        let kind = *union_kinds.iter().next().unwrap();
        let ty = match kind {
            JsonKind::Null => RustType::Null,
            JsonKind::Bool => RustType::Bool,
            JsonKind::Integer => {
                let non_neg = non_null_branches.iter().all(|b| is_non_negative_int(b));
                if non_neg {
                    RustType::U64
                } else {
                    RustType::I64
                }
            }
            JsonKind::Number => RustType::F64,
            JsonKind::String => {
                // If every branch restricts to string const/enum values, merge into a closed enum.
                if let Some(vals) = merged_string_enum(base, &non_null_branches) {
                    let name = self.push_enum(parent, hint, &vals);
                    RustType::Named(name)
                } else if let Some(vals) = base
                    .and_then(|b| b.open_list.as_ref())
                    .or_else(|| non_null_branches.iter().find_map(|b| b.open_list.as_ref()))
                {
                    let name = self.push_enum(parent, hint, vals);
                    RustType::Open(name)
                } else {
                    RustType::String
                }
            }
            JsonKind::Array => {
                let mut item_nodes = Vec::new();
                if let Some(b) = base {
                    item_nodes.extend(b.items.iter().cloned());
                }
                let mut branch_items: Vec<Vec<Node>> = Vec::new();
                for b in &non_null_branches {
                    if !b.items.is_empty() {
                        branch_items.push(b.items.clone());
                    }
                }
                let elem = if item_nodes.is_empty() && branch_items.is_empty() {
                    RustType::Value
                } else {
                    let (t, opt) = self.lower_field_alternatives(
                        &item_nodes,
                        &branch_items,
                        has_unrefined_base,
                        parent,
                        &format!("{hint}_item"),
                        depth + 1,
                    )?;
                    if opt { wrap_option(t) } else { t }
                };
                RustType::Vec(Box::new(elem))
            }
            JsonKind::Object => {
                let struct_name = if parent == "Body" && hint == "Body" {
                    "Body".to_owned()
                } else {
                    self.alloc_name(parent, hint)
                };
                if let Some(s) = self.lower_merged_objects(
                    base,
                    &non_null_branches,
                    has_unrefined_base,
                    &struct_name,
                    depth,
                )? {
                    if struct_name == "Body" && parent == "Body" && hint == "Body" {
                        // Should be handled via try_lower_object for Body, but if reached here
                        // (e.g. nullable top-level object), register a distinct name.
                        let alt_name = self.alloc_name("Body", "Inner");
                        let mut s = s;
                        s.name = alt_name.clone();
                        self.items.push(TypeDef::Struct(s));
                        RustType::Named(alt_name)
                    } else {
                        self.items.push(TypeDef::Struct(s));
                        RustType::Named(struct_name)
                    }
                } else {
                    // Pure map object (additionalProperties only, or bare object).
                    let mut ap_nodes = Vec::new();
                    if let Some(b) = base {
                        ap_nodes.extend(b.additional_properties.iter().cloned());
                    }
                    let mut branch_ap: Vec<Vec<Node>> = Vec::new();
                    for b in &non_null_branches {
                        if !b.additional_properties.is_empty() {
                            branch_ap.push(b.additional_properties.clone());
                        }
                    }
                    if ap_nodes.is_empty() && branch_ap.is_empty() {
                        RustType::Map(Box::new(RustType::Value))
                    } else {
                        let (t, opt) = self.lower_field_alternatives(
                            &ap_nodes,
                            &branch_ap,
                            false,
                            parent,
                            &format!("{hint}_value"),
                            depth + 1,
                        )?;
                        let val_ty = if opt { wrap_option(t) } else { t };
                        RustType::Map(Box::new(val_ty))
                    }
                }
            }
        };
        Ok((ty, nullable))
    }

    /// Try to lower a schema (possibly containing `oneOf`) as a named struct (`Body` or nested).
    /// Returns `Ok(None)` when the schema is NOT a struct (e.g. primitive, array, nullable, or
    /// pure map with no `properties`).
    fn try_lower_object(
        &mut self,
        flat: &Flat,
        struct_name: &str,
        is_top: bool,
        depth: usize,
    ) -> io::Result<Option<StructDef>> {
        let mut flat = flat.clone();
        self.strip_forbid_one_ofs(&mut flat)?;
        if !flat.one_ofs.is_empty() {
            if is_non_empty_array_one_of(&flat) {
                return Ok(None);
            }
            let top_kinds = effective_kinds_without_oneof(&flat);
            let leaves = self.expand_one_of_leaves(&flat, depth)?;
            // If any leaf is non-object (e.g. null, string, array), this is not a plain struct.
            for leaf in &leaves {
                let ks = effective_kinds(leaf);
                if ks.iter().any(|k| *k != JsonKind::Object) {
                    return Ok(None);
                }
                if ks.is_empty() && !top_kinds.contains(&JsonKind::Object) {
                    return Ok(None);
                }
            }
            let mut base = flat.clone();
            base.one_ofs.clear();
            let refs: Vec<&Flat> = leaves.iter().collect();
            return self.lower_merged_objects(Some(&base), &refs, false, struct_name, depth);
        }

        let kinds = effective_kinds(&flat);
        if kinds.len() != 1 || !kinds.contains(&JsonKind::Object) {
            return Ok(None);
        }
        if flat.properties.is_empty() && !is_top {
            return Ok(None);
        }
        if flat.properties.is_empty() && !flat.additional_properties.is_empty() {
            return Ok(None);
        }
        if flat.properties.is_empty() && is_top {
            // Bare top-level object with no properties: still a struct `Body { extra }`, or map.
            return Ok(Some(StructDef {
                name: struct_name.to_owned(),
                fields: Vec::new(),
                extra_field: "extra".to_owned(),
                extra_value: RustType::Value,
            }));
        }
        self.lower_merged_objects(Some(&flat), &[&flat], false, struct_name, depth)
    }

    /// Merge a top-level `base` object and its object `branches` into one `StructDef`.
    /// Returns `Ok(None)` if there are no named properties anywhere (pure map).
    fn lower_merged_objects(
        &mut self,
        base: Option<&Flat>,
        branches: &[&Flat],
        has_unrefined_base: bool,
        struct_name: &str,
        depth: usize,
    ) -> io::Result<Option<StructDef>> {
        // Collect all property names across base and all branches (sorted for determinism).
        let mut prop_names = BTreeSet::new();
        if let Some(b) = base {
            prop_names.extend(b.properties.keys().cloned());
        }
        for b in branches {
            prop_names.extend(b.properties.keys().cloned());
        }
        if prop_names.is_empty() {
            return Ok(None);
        }

        // Required at top level (from `base`, or common to every branch when `base` is absent).
        let mut top_required: BTreeSet<String> =
            base.map(|b| b.required.clone()).unwrap_or_default();
        if base.is_none() && !branches.is_empty() {
            let mut common = branches[0].required.clone();
            for b in &branches[1..] {
                common.retain(|k| b.required.contains(k));
            }
            top_required = common;
        }

        // Detect tag keys: a key that has a string `const` (or string `enum`/`const` with at
        // least one `const`) in EVERY branch of a multi-branch `oneOf`.
        let mut tag_enums: BTreeMap<String, (Vec<String>, bool)> = BTreeMap::new();
        if branches.len() > 1 {
            for key in &prop_names {
                if let Some(values) = detect_branch_tag(branches, key, self.store)? {
                    let req_every = branches.iter().all(|b| b.required.contains(key));
                    tag_enums.insert(key.clone(), (values, req_every));
                }
            }
        }

        // Check if one branch leaves the object completely unrefined (only the common base
        // properties, no branch-specific `const` tag, no `additionalProperties`) while another
        // branch adds extra typed properties (e.g. `AdapterRelease` vs `Release`).
        let common_keys: BTreeSet<&String> = if branches.len() > 1 {
            let mut keys: BTreeSet<&String> = branches[0].properties.keys().collect();
            for b in &branches[1..] {
                keys.retain(|k| b.properties.contains_key(*k));
            }
            keys
        } else {
            BTreeSet::new()
        };
        let has_branch_const = |b: &&Flat| -> bool {
            tag_enums.keys().any(|k| {
                b.properties
                    .get(k)
                    .is_some_and(|nodes| nodes.iter().any(|n| n.value.get("const").is_some()))
            })
        };
        let has_unrefined_open_branch = has_unrefined_base
            && branches.len() > 1
            && !common_keys.is_empty()
            && branches.iter().any(|b| {
                b.properties.len() == common_keys.len()
                    && b.properties.keys().all(|k| common_keys.contains(k))
                    && b.additional_properties.is_empty()
                    && !has_branch_const(b)
            })
            && branches
                .iter()
                .any(|b| b.properties.len() > common_keys.len());

        let mut fields = Vec::with_capacity(prop_names.len());
        let mut used_rust_fields = BTreeSet::new();

        for json_name in prop_names {
            let rust_name = alloc_field_name(&json_name, &mut used_rust_fields);

            // Check if this field is a `oneOf` tag enum.
            if let Some((tag_values, req_every)) = tag_enums.get(&json_name) {
                let enum_name = self.push_enum(struct_name, &json_name, tag_values);
                let ty = RustType::Named(enum_name);
                let required = top_required.contains(&json_name) || *req_every;
                let field_ty = if required {
                    FieldType::Required(ty)
                } else {
                    FieldType::Optional(ty)
                };
                fields.push(FieldDef {
                    json_name,
                    rust_name,
                    ty: field_ty,
                });
                continue;
            }

            // If an untagged branch leaves this object unrefined, any field added only by
            // another branch is unconstrained in the open branch and can hold any JSON value.
            if has_unrefined_open_branch && !common_keys.contains(&json_name) {
                self.value_fields += 1;
                let required = top_required.contains(&json_name);
                let field_ty = if required {
                    FieldType::Required(RustType::Value)
                } else {
                    FieldType::Optional(RustType::Value)
                };
                fields.push(FieldDef {
                    json_name,
                    rust_name,
                    ty: field_ty,
                });
                continue;
            }

            let base_nodes: Vec<Node> = base
                .and_then(|b| b.properties.get(&json_name))
                .cloned()
                .unwrap_or_default();
            let mut branch_alts: Vec<Vec<Node>> = Vec::new();
            for b in branches {
                if let Some(nodes) = b.properties.get(&json_name)
                    && !nodes.is_empty()
                {
                    branch_alts.push(nodes.clone());
                }
            }

            // If a parent `base` defined this field, check whether some branch refined it
            // (added nodes beyond `base_nodes`) while another branch left it completely unrefined.
            let field_unrefined = !base_nodes.is_empty()
                && branch_alts.iter().any(|alt| alt.len() == base_nodes.len())
                && branch_alts.iter().any(|alt| alt.len() > base_nodes.len());

            let (ty, nullable) = if branches.len() == 1 && !branch_alts.is_empty() {
                let flat = self.flatten_and(&branch_alts[0], depth + 1)?;
                self.lower_flat(&flat, struct_name, &json_name, depth + 1)?
            } else if branch_alts.is_empty() {
                let flat = self.flatten_and(&base_nodes, depth + 1)?;
                self.lower_flat(&flat, struct_name, &json_name, depth + 1)?
            } else {
                self.lower_field_alternatives(
                    &[],
                    &branch_alts,
                    field_unrefined,
                    struct_name,
                    &json_name,
                    depth + 1,
                )?
            };

            let required = top_required.contains(&json_name);
            let field_ty = match (required, nullable) {
                (true, false) => FieldType::Required(ty),
                (true, true) => FieldType::RequiredNullable(ty),
                (false, false) => FieldType::Optional(ty),
                (false, true) => FieldType::OptionalNullable(ty),
            };
            fields.push(FieldDef {
                json_name,
                rust_name,
                ty: field_ty,
            });
        }

        // Determine the type of `additionalProperties` if any was declared alongside `properties`.
        let mut ap_alts: Vec<Vec<Node>> = Vec::new();
        for b in branches {
            if !b.additional_properties.is_empty() {
                ap_alts.push(b.additional_properties.clone());
            }
        }
        let extra_value = if ap_alts.is_empty() {
            RustType::Value
        } else {
            let (t, opt) = self.lower_field_alternatives(
                &[],
                &ap_alts,
                false,
                struct_name,
                "extra",
                depth + 1,
            )?;
            if opt { wrap_option(t) } else { t }
        };

        let extra_field = alloc_field_name("extra", &mut used_rust_fields);

        Ok(Some(StructDef {
            name: struct_name.to_owned(),
            fields,
            extra_field,
            extra_value,
        }))
    }
}

fn is_forbidden(flat: &Flat) -> bool {
    flat.enums.iter().any(Vec::is_empty)
}

fn is_non_empty_array_one_of(flat: &Flat) -> bool {
    let top_kinds = effective_kinds_without_oneof(flat);
    top_kinds.contains(&JsonKind::Array)
        && !top_kinds.contains(&JsonKind::Object)
        && !flat.one_ofs.is_empty()
        && flat.one_ofs.iter().all(|branches| {
            branches.iter().all(|b| {
                b.value.get("type").and_then(Value::as_str) == Some("array")
                    || b.value.get("const").is_some_and(Value::is_array)
            })
        })
}

fn wrap_option(ty: RustType) -> RustType {
    match ty {
        RustType::Option(_) | RustType::Value => ty,
        other => RustType::Option(Box::new(other)),
    }
}

fn parse_json_kind(s: &str) -> Option<JsonKind> {
    match s {
        "null" => Some(JsonKind::Null),
        "boolean" => Some(JsonKind::Bool),
        "integer" => Some(JsonKind::Integer),
        "number" => Some(JsonKind::Number),
        "string" => Some(JsonKind::String),
        "array" => Some(JsonKind::Array),
        "object" => Some(JsonKind::Object),
        _ => None,
    }
}

fn value_kind(v: &Value) -> JsonKind {
    match v {
        Value::Null => JsonKind::Null,
        Value::Bool(_) => JsonKind::Bool,
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                JsonKind::Integer
            } else {
                JsonKind::Number
            }
        }
        Value::String(_) => JsonKind::String,
        Value::Array(_) => JsonKind::Array,
        Value::Object(_) => JsonKind::Object,
    }
}

fn effective_kinds_without_oneof(flat: &Flat) -> BTreeSet<JsonKind> {
    let mut kinds = BTreeSet::new();
    if flat.has_type_word {
        kinds.extend(flat.types.iter().copied());
    }
    if !flat.consts.is_empty() {
        let mut const_kinds = BTreeSet::new();
        for c in &flat.consts {
            const_kinds.insert(value_kind(c));
        }
        if kinds.is_empty() {
            kinds = const_kinds;
        }
    }
    if !flat.enums.is_empty() {
        let mut enum_kinds = BTreeSet::new();
        for e in &flat.enums {
            for v in e {
                enum_kinds.insert(value_kind(v));
            }
        }
        if kinds.is_empty() {
            kinds = enum_kinds;
        } else {
            // Preserve nullability from enum (e.g. `enum: ["full", null]`).
            if enum_kinds.contains(&JsonKind::Null) {
                kinds.insert(JsonKind::Null);
            }
        }
    }
    if kinds.is_empty() {
        if !flat.properties.is_empty()
            || !flat.required.is_empty()
            || !flat.additional_properties.is_empty()
        {
            kinds.insert(JsonKind::Object);
        } else if !flat.items.is_empty() {
            kinds.insert(JsonKind::Array);
        } else if flat.open_list.is_some() {
            kinds.insert(JsonKind::String);
        }
    }
    kinds
}

fn effective_kinds(flat: &Flat) -> BTreeSet<JsonKind> {
    effective_kinds_without_oneof(flat)
}

fn is_non_negative_int(flat: &Flat) -> bool {
    if let Some(m) = flat.minimum
        && m >= 0.0
    {
        return true;
    }
    if !flat.consts.is_empty() && flat.consts.iter().all(|v| v.as_u64().is_some()) {
        return true;
    }
    if !flat.enums.is_empty()
        && flat
            .enums
            .iter()
            .all(|e| !e.is_empty() && e.iter().all(|v| v.is_null() || v.as_u64().is_some()))
    {
        return true;
    }
    false
}

/// Extract closed string enum values from `flat.enums` (ignoring `null`, which is handled via
/// `nullable`). Returns `None` if there is no string enum.
fn closed_string_enum(flat: &Flat) -> Option<Vec<String>> {
    if flat.enums.is_empty() {
        return None;
    }
    // If multiple enum keywords appear in an AND-chain (e.g. $ref + narrower enum), intersect
    // them; preserve the order of the last (narrowest) enum.
    let mut sets: Vec<Vec<String>> = Vec::new();
    for e in &flat.enums {
        let mut vals = Vec::new();
        for v in e {
            if v.is_null() {
                continue;
            }
            let s = v.as_str()?;
            if !vals.iter().any(|x| x == s) {
                vals.push(s.to_owned());
            }
        }
        if vals.is_empty() {
            return None;
        }
        sets.push(vals);
    }
    let last = sets.pop()?;
    let result: Vec<String> = last
        .into_iter()
        .filter(|s| sets.iter().all(|other| other.contains(s)))
        .collect();
    (!result.is_empty()).then_some(result)
}

/// Extract string values if every non-null branch in an OR-union specifies a string `const` or
/// closed string `enum`.
fn merged_string_enum(base: Option<&Flat>, branches: &[&Flat]) -> Option<Vec<String>> {
    let mut vals = Vec::new();
    let mut any_const = false;
    let mut all_restricted = true;
    for b in branches {
        let mut branch_vals = Vec::new();
        for c in &b.consts {
            if c.is_null() {
                continue;
            }
            let s = c.as_str()?;
            any_const = true;
            branch_vals.push(s.to_owned());
        }
        if branch_vals.is_empty() {
            if let Some(e) = closed_string_enum(b) {
                branch_vals.extend(e);
            } else {
                all_restricted = false;
                break;
            }
        }
        for s in branch_vals {
            if !vals.contains(&s) {
                vals.push(s);
            }
        }
    }
    if all_restricted
        && !vals.is_empty()
        && (any_const || branches.iter().all(|b| !b.enums.is_empty()))
    {
        return Some(vals);
    }
    // Fall back to base's own closed enum if present.
    base.and_then(closed_string_enum)
}

/// Check whether `key` is a string `const` in every leaf branch of a `oneOf` (ignoring null-only
/// branches, which were already stripped). Returns the ordered distinct string values.
fn detect_branch_tag(
    branches: &[&Flat],
    key: &str,
    store: &mut Store,
) -> io::Result<Option<Vec<String>>> {
    let mut vals = Vec::new();
    let mut any_const = false;
    for b in branches {
        let Some(nodes) = b.properties.get(key) else {
            return Ok(None);
        };
        let mut branch_const: Option<String> = None;
        let mut branch_enum: Option<Vec<String>> = None;
        for n in nodes {
            collect_string_const_or_enum(n, store, 0, &mut branch_const, &mut branch_enum)?;
        }
        if let Some(s) = branch_const {
            any_const = true;
            if !vals.contains(&s) {
                vals.push(s);
            }
        } else if let Some(list) = branch_enum {
            for s in list {
                if !vals.contains(&s) {
                    vals.push(s);
                }
            }
        } else {
            return Ok(None);
        }
    }
    if any_const && !vals.is_empty() {
        Ok(Some(vals))
    } else {
        Ok(None)
    }
}

fn collect_string_const_or_enum(
    node: &Node,
    store: &mut Store,
    depth: usize,
    out_const: &mut Option<String>,
    out_enum: &mut Option<Vec<String>>,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let Some(obj) = node.value.as_object() else {
        return Ok(());
    };
    if let Some(r) = obj.get("$ref").and_then(Value::as_str) {
        let (tf, tv) = store.resolve(&node.file, r)?;
        collect_string_const_or_enum(
            &Node {
                file: tf,
                value: tv,
            },
            store,
            depth + 1,
            out_const,
            out_enum,
        )?;
    }
    if let Some(s) = obj.get("const").and_then(Value::as_str) {
        *out_const = Some(s.to_owned());
    }
    if let Some(Value::Array(arr)) = obj.get("enum")
        && !arr.is_empty()
        && arr.iter().all(Value::is_string)
    {
        *out_enum = Some(
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
        );
    }
    Ok(())
}

/// Merge `other` into `target` as an OR-fallback (used only when Cartesian `oneOf` expansion
/// would exceed the cap).
fn merge_flat_as_or(target: &mut Flat, other: &Flat) {
    target.types.extend(other.types.iter().copied());
    target.has_type_word = target.has_type_word || other.has_type_word;
    for (k, v) in &other.properties {
        target
            .properties
            .entry(k.clone())
            .or_default()
            .extend(v.iter().cloned());
    }
    target
        .additional_properties
        .extend(other.additional_properties.iter().cloned());
    target.items.extend(other.items.iter().cloned());
}

/// Parse `Open list: `a`, `b`; a reader takes any other as "other".` from a schema description.
pub(crate) fn parse_open_list(description: &str) -> Option<Vec<String>> {
    const START: &str = "Open list:";
    const END: &str = "; a reader takes any other as \"other\".";
    let rest = description.split_once(START)?.1;
    let body = rest.split_once(END)?.0;
    let mut vals = Vec::new();
    let mut iter = body.split('`');
    let _ = iter.next(); // text before first backtick
    while let Some(item) = iter.next() {
        if !item.is_empty() && !vals.iter().any(|v| v == item) {
            vals.push(item.to_owned());
        }
        let _ = iter.next(); // text between closing and next opening backtick
    }
    (!vals.is_empty()).then_some(vals)
}

/// Convert an arbitrary string (`evt.tester.verdict`, `pull-request-opened`, `group of two units`)
/// to a valid PascalCase Rust identifier stem.
pub(crate) fn to_pascal_case(s: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            if cap {
                out.push(ch.to_ascii_uppercase());
                cap = false;
            } else {
                out.push(ch);
            }
        } else {
            cap = true;
        }
    }
    out
}

/// Allocate a valid, unique Rust struct field name for `json_name`.
fn alloc_field_name(json_name: &str, used: &mut BTreeSet<String>) -> String {
    let mut snake = String::with_capacity(json_name.len());
    for ch in json_name.chars() {
        if ch.is_ascii_alphanumeric() {
            snake.push(ch.to_ascii_lowercase());
        } else {
            snake.push('_');
        }
    }
    if snake.is_empty() || snake.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        snake.insert(0, '_');
    }
    let base = if is_non_raw_keyword(&snake) {
        format!("{snake}_")
    } else if is_raw_keyword(&snake) {
        format!("r#{snake}")
    } else {
        snake
    };
    if used.insert(base.clone()) {
        return base;
    }
    let stem = base.strip_prefix("r#").unwrap_or(&base);
    let mut n = 2usize;
    loop {
        let candidate = format!("{stem}_{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn is_non_raw_keyword(s: &str) -> bool {
    matches!(s, "self" | "Self" | "super" | "crate" | "_")
}

fn is_raw_keyword(s: &str) -> bool {
    matches!(
        s,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "static"
            | "struct"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_list_from_description() {
        let desc = "What started the pass. Open list: `daily`, `new-issues`, `refill`; a reader takes any other as \"other\". Extra note.";
        assert_eq!(
            parse_open_list(desc),
            Some(vec![
                "daily".to_owned(),
                "new-issues".to_owned(),
                "refill".to_owned()
            ])
        );
        assert_eq!(parse_open_list("Plain description."), None);
    }

    #[test]
    fn converts_identifiers_and_keywords() {
        assert_eq!(to_pascal_case("evt.tester.verdict"), "EvtTesterVerdict");
        assert_eq!(to_pascal_case("group of two units"), "GroupOfTwoUnits");
        let mut used = BTreeSet::new();
        assert_eq!(alloc_field_name("type", &mut used), "r#type");
        assert_eq!(alloc_field_name("for", &mut used), "r#for");
        assert_eq!(alloc_field_name("self", &mut used), "self_");
        assert_eq!(alloc_field_name("hgl-issues", &mut used), "hgl_issues");
    }
}
