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
    /// Present when this contract's own root schema file requires a top-level
    /// `"v": {"const": <version>}` matching its own major version (not inherited from a shared
    /// `$ref` like `summary.v1.schema.json`).
    pub explicit_v: Option<u32>,
    /// Any integer `"v"` const/enum values accepted by this contract's top-level schema
    /// (including inherited `$ref`s), so multi-version dispatch only treats `explicit_v` as
    /// exclusive when no sibling version accepts that `"v"`.
    pub v_consts: BTreeSet<u64>,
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
/// all round-trip equal via the emitted `Serialize` / `Deserialize` implementations.
#[derive(Debug, Clone)]
pub(crate) enum FieldType {
    /// Required at top level, non-null (`pub x: T`).
    Required(RustType),
    /// Required at top level, nullable (`pub x: Option<T>`, serialized as `null` when `None`).
    RequiredNullable(RustType),
    /// Optional, non-null (`pub x: Option<T>`, omitted when `None`).
    Optional(RustType),
    /// Optional and nullable (`pub x: Option<Option<T>>`, omitted when `None`, `null` when `Some(None)`).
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
    unsatisfiable: bool,
    consts: Vec<Value>,
    enums: Vec<Vec<Value>>,
    open_list: Option<Vec<String>>,
    /// Tightest (largest) lower bound seen across overlays (if any).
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
        used_names: BTreeSet::from(["Body".to_owned(), "Self".to_owned()]),
        items: Vec::new(),
        value_fields: 0,
    };
    let root_node = Node {
        file: root_file,
        value: root_schema,
    };
    let (body, explicit_v, v_consts) = ctx.lower_top(root_node, version)?;
    Ok(ContractIr {
        id: id.to_owned(),
        kind: kind.to_owned(),
        version,
        explicit_v,
        v_consts,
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
    /// Allocate a unique valid PascalCase type name in this module.
    fn alloc_name(&mut self, parent: &str, hint: &str) -> String {
        let base = sanitize_pascal_ident(hint, "");
        if !base.is_empty() && !self.used_names.contains(&base) {
            self.used_names.insert(base.clone());
            return base;
        }
        let parent_part = sanitize_pascal_ident(parent, "");
        let raw_hint = to_pascal_case(hint);
        let prefixed = sanitize_pascal_ident(&format!("{parent_part}{raw_hint}"), "Type");
        if !self.used_names.contains(&prefixed) {
            self.used_names.insert(prefixed.clone());
            return prefixed;
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{prefixed}{n}");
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
            let mut variant = sanitize_pascal_ident(raw, "Empty");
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
    fn lower_top(
        &mut self,
        root: Node,
        version: u32,
    ) -> io::Result<(BodyKind, Option<u32>, BTreeSet<u64>)> {
        let root_file = root.file.clone();
        let flat = self.flatten_and(&[root], 0)?;
        let (explicit_v, v_consts) = self.detect_version_tags(&flat, &root_file, version)?;
        if let Some(s) = self.try_lower_object(&flat, "Body", true, 0)? {
            return Ok((BodyKind::Struct(s), explicit_v, v_consts));
        }
        let (ty, nullable) = self.lower_flat(&flat, "Body", "Body", 0)?;
        let final_ty = if nullable { wrap_option(ty) } else { ty };
        let body = match final_ty {
            RustType::Null => BodyKind::Unit,
            other => BodyKind::Transparent(other),
        };
        Ok((body, explicit_v, v_consts))
    }

    /// Detect whether this contract's own root schema file requires `"v": {"const": <version>}`
    /// matching its major version (never inherited from a shared `$ref`), and collect all
    /// top-level integer `"v"` const/enum values (including inherited `$ref`s) so sibling
    /// versions sharing a `"v"` constant never treat it as exclusive.
    fn detect_version_tags(
        &mut self,
        flat: &Flat,
        root_file: &std::path::Path,
        version: u32,
    ) -> io::Result<(Option<u32>, BTreeSet<u64>)> {
        let expected = u64::from(version);
        let mut v_consts = BTreeSet::new();
        self.collect_v_consts(flat, &mut v_consts)?;

        let mut explicit_v = None;
        if self.flat_has_own_v_const(flat, root_file, expected) {
            explicit_v = Some(version);
        } else if !flat.one_ofs.is_empty() {
            let leaves = self.expand_one_of_leaves(flat, 0)?;
            for leaf in &leaves {
                self.collect_v_consts(leaf, &mut v_consts)?;
            }
            if !leaves.is_empty()
                && leaves
                    .iter()
                    .all(|leaf| self.flat_has_own_v_const(leaf, root_file, expected))
            {
                explicit_v = Some(version);
            }
        }
        Ok((explicit_v, v_consts))
    }

    fn flat_has_own_v_const(
        &self,
        flat: &Flat,
        root_file: &std::path::Path,
        expected: u64,
    ) -> bool {
        if !flat.required.contains("v") {
            return false;
        }
        let Some(nodes) = flat.properties.get("v") else {
            return false;
        };
        nodes.iter().any(|n| {
            n.file == root_file
                && n.value
                    .get("const")
                    .and_then(Value::as_u64)
                    .is_some_and(|v| v == expected)
        })
    }

    fn collect_v_consts(&mut self, flat: &Flat, out: &mut BTreeSet<u64>) -> io::Result<()> {
        let Some(nodes) = flat.properties.get("v") else {
            return Ok(());
        };
        let v_flat = self.flatten_and(nodes, 0)?;
        for c in &v_flat.consts {
            if let Some(n) = c.as_u64() {
                out.insert(n);
            }
        }
        for e in &v_flat.enums {
            for item in e {
                if let Some(n) = item.as_u64() {
                    out.insert(n);
                }
            }
        }
        Ok(())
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
                    out.types = intersect_kinds(&out.types, &cur);
                    if out.types.is_empty() {
                        out.unsatisfiable = true;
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
        let mut inferred_object = false;
        for branches in std::mem::take(&mut flat.one_ofs) {
            let mut has_catch_all = false;
            let mut catch_all_typed_object = false;
            for b in &branches {
                if self.is_catch_all_object_branch(b, 0)? {
                    has_catch_all = true;
                    if b.value.get("type").and_then(Value::as_str) == Some("object") {
                        catch_all_typed_object = true;
                    }
                    break;
                }
            }
            if !has_catch_all {
                kept.push(branches);
            } else if catch_all_typed_object {
                inferred_object = true;
            }
        }
        flat.one_ofs = kept;
        if inferred_object && !flat.has_type_word {
            flat.types.insert(JsonKind::Object);
            flat.has_type_word = true;
        }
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
                let mut has_unconstrained_items = false;
                for b in &non_null_branches {
                    if !b.items.is_empty() {
                        branch_items.push(b.items.clone());
                    } else if !is_empty_array_const(b) {
                        has_unconstrained_items = true;
                    }
                }
                let elem = if (item_nodes.is_empty() && has_unconstrained_items)
                    || (item_nodes.is_empty() && branch_items.is_empty())
                {
                    if has_unconstrained_items && !branch_items.is_empty() {
                        self.value_fields += 1;
                    }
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
                    let mut has_unconstrained_ap = false;
                    for b in &non_null_branches {
                        if !b.additional_properties.is_empty() {
                            branch_ap.push(b.additional_properties.clone());
                        } else {
                            has_unconstrained_ap = true;
                        }
                    }
                    if (ap_nodes.is_empty() && has_unconstrained_ap)
                        || (ap_nodes.is_empty() && branch_ap.is_empty())
                    {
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

        // Only narrow `extra_value` when every branch constrains `additionalProperties`;
        // an open branch allows unknown fields of any JSON type.
        let mut ap_alts: Vec<Vec<Node>> = Vec::new();
        for b in branches {
            if !b.additional_properties.is_empty() {
                ap_alts.push(b.additional_properties.clone());
            }
        }
        let extra_value = if ap_alts.len() != branches.len() || ap_alts.is_empty() {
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
    if flat.unsatisfiable || flat.enums.iter().any(Vec::is_empty) {
        return true;
    }
    let has_constraint = flat.has_type_word || !flat.consts.is_empty() || !flat.enums.is_empty();
    has_constraint && effective_kinds_without_oneof(flat).is_empty()
}

fn is_empty_array_const(flat: &Flat) -> bool {
    !flat.consts.is_empty()
        && flat
            .consts
            .iter()
            .all(|v| v.as_array().is_some_and(Vec::is_empty))
}

fn is_catch_all_array_branch(node: &Node) -> bool {
    let Some(obj) = node.value.as_object() else {
        return false;
    };
    obj.iter().all(|(k, v)| match k.as_str() {
        "description" | "$schema" | "default" => true,
        "type" => v.as_str() == Some("array"),
        _ => false,
    })
}

fn is_array_const_only_branch(node: &Node) -> bool {
    let Some(obj) = node.value.as_object() else {
        return false;
    };
    obj.contains_key("const")
        && obj.iter().all(|(k, v)| match k.as_str() {
            "description" | "$schema" | "default" => true,
            "type" => v.as_str() == Some("array"),
            "const" => v.is_array(),
            _ => false,
        })
}

/// Non-empty array idiom: `oneOf` on an array where one branch is an unconstrained catch-all
/// (`{}` or `{"type": "array"}`) and every other branch rules out a fixed array (e.g. `{"const": []}`).
fn is_non_empty_array_one_of(flat: &Flat) -> bool {
    let top_kinds = effective_kinds_without_oneof(flat);
    top_kinds.contains(&JsonKind::Array)
        && !top_kinds.contains(&JsonKind::Object)
        && !flat.one_ofs.is_empty()
        && flat.one_ofs.iter().all(|branches| {
            branches.iter().any(is_catch_all_array_branch)
                && branches
                    .iter()
                    .all(|b| is_catch_all_array_branch(b) || is_array_const_only_branch(b))
        })
}

fn intersect_kinds(a: &BTreeSet<JsonKind>, b: &BTreeSet<JsonKind>) -> BTreeSet<JsonKind> {
    let mut out: BTreeSet<JsonKind> = a.intersection(b).copied().collect();
    if (a.contains(&JsonKind::Number) && b.contains(&JsonKind::Integer))
        || (a.contains(&JsonKind::Integer) && b.contains(&JsonKind::Number))
    {
        out.insert(JsonKind::Integer);
    }
    out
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
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0) {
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
    if flat.unsatisfiable {
        return BTreeSet::new();
    }
    let mut kinds: Option<BTreeSet<JsonKind>> = flat.has_type_word.then(|| flat.types.clone());
    for c in &flat.consts {
        let ck = BTreeSet::from([value_kind(c)]);
        kinds = Some(match kinds {
            Some(prev) => intersect_kinds(&prev, &ck),
            None => ck,
        });
    }
    for e in &flat.enums {
        if e.is_empty() {
            return BTreeSet::new();
        }
        let ek: BTreeSet<JsonKind> = e.iter().map(value_kind).collect();
        kinds = Some(match kinds {
            Some(prev) => intersect_kinds(&prev, &ek),
            None => ek,
        });
    }
    if let Some(k) = kinds {
        return k;
    }
    let mut inferred = BTreeSet::new();
    if !flat.properties.is_empty()
        || !flat.required.is_empty()
        || !flat.additional_properties.is_empty()
    {
        inferred.insert(JsonKind::Object);
    } else if !flat.items.is_empty() {
        inferred.insert(JsonKind::Array);
    } else if flat.open_list.is_some() {
        inferred.insert(JsonKind::String);
    }
    inferred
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

const RAW_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "do", "dyn",
    "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl", "in", "let",
    "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref", "return",
    "static", "struct", "trait", "true", "try", "type", "typeof", "unsafe", "unsized", "use",
    "virtual", "where", "while", "yield",
];

/// Convert a raw schema name or enum value into a valid PascalCase Rust type/variant
/// identifier (never empty, never starting with an ASCII digit, never `Self`).
fn sanitize_pascal_ident(raw: &str, empty_fallback: &str) -> String {
    let mut ident = to_pascal_case(raw);
    if ident.is_empty() {
        return empty_fallback.to_owned();
    }
    if ident.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        ident.insert(0, 'V');
    }
    if ident == "Self" {
        ident.push('_');
    }
    ident
}

fn is_raw_keyword(s: &str) -> bool {
    RAW_KEYWORDS.binary_search(&s).is_ok()
}
