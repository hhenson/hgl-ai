//! What the schemas of a tree say about one instance, wherever they say it (hgl-ai#3095).
//! `schema.rs` asks it whether a property is new to a schema that others refer to: what
//! stands beside a reference, and what an enclosing choice or reference says, holds for
//! the same instance. New in v3, as the comparison is.

use std::{
    collections::{BTreeMap, BTreeSet},
    ptr::from_ref,
};

use serde_json::Value;

use crate::schema::target_path;

/// Where a schema stands in the one that holds it.
#[derive(Clone, Copy)]
enum Place<'a> {
    Property(&'a str),
    Items,
    /// `additionalProperties` of this map: any property that the map does not declare.
    Values(&'a Value),
    /// A branch of `oneOf`: it speaks of its holder's instance.
    Branch,
}

struct Node<'a> {
    file: &'a str,
    schema: &'a Value,
    /// It is no schema but a value in a `const` or an `enum`, or a part of one.
    literal: bool,
    holder: Option<(usize, Place<'a>)>,
    /// What its `$ref` leads to.
    target: Option<usize>,
    /// The schemas whose `$ref` leads here.
    callers: Vec<usize>,
    /// It, or a reference to it, has a form that this does not follow.
    unread: bool,
}

/// Schemas by their place in `Tree::nodes`, with `UNREAD` where one more may apply that
/// cannot be read.
type Set = BTreeSet<usize>;
const UNREAD: usize = usize::MAX;

/// Every schema of a tree, with its holder and its references.
pub(crate) struct Tree<'a> {
    nodes: Vec<Node<'a>>,
    ids: BTreeMap<*const Value, usize>,
    /// What `redirect` found: a caller may have known more of its instance than is said.
    redirected: Set,
}

impl<'a> Tree<'a> {
    pub(crate) fn new(schemas: &BTreeMap<&'a str, &'a Value>) -> Self {
        let mut tree = Self {
            nodes: Vec::new(),
            ids: BTreeMap::new(),
            redirected: Set::new(),
        };
        // The files that a reference leads into at a place that is not known.
        let mut unread = BTreeSet::new();
        for (&file, &schema) in schemas {
            tree.add(file, schema, None, &mut unread);
        }
        for id in 0..tree.nodes.len() {
            let Node {
                file,
                schema,
                literal,
                ..
            } = tree.nodes[id];
            let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
                continue;
            };
            if literal {
                continue;
            }
            let (relative, pointer) = reference.split_once('#').unwrap_or((reference, ""));
            let path = target_path(file, relative);
            let target = schemas
                .get(path.as_str())
                .and_then(|schema| schema.pointer(pointer))
                .and_then(|schema| tree.id(schema))
                .filter(|target| !tree.nodes[*target].literal);
            if let Some(target) = target {
                tree.nodes[id].target = Some(target);
                tree.nodes[target].callers.push(id);
            } else {
                tree.nodes[id].unread = true;
                unread.insert(path);
            }
        }
        for node in &mut tree.nodes {
            node.unread |= unread.contains(node.file);
        }
        tree
    }

    /// Takes a schema of this tree, and what it was before the change. By a reference that
    /// it did not have at that place, a caller comes to a target for which the old tree does
    /// not say what the caller knew. What is reached so is open. Returns the files of it.
    pub(crate) fn redirect(&mut self, was: &Value, now: &Value) -> BTreeSet<String> {
        let mut from = Vec::new();
        self.new_references(Some(was), now, &mut from);
        let mut files = BTreeSet::new();
        if from.is_empty() {
            return files;
        }
        let mut held: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (id, node) in self.nodes.iter().enumerate() {
            if let Some((holder, _)) = node.holder {
                held.entry(holder).or_default().push(id);
            }
        }
        let mut pending: Vec<usize> = Vec::new();
        for id in from {
            let Node {
                file,
                schema,
                target,
                ..
            } = self.nodes[id];
            if target.is_none()
                && let Some(reference) = schema.get("$ref").and_then(Value::as_str)
            {
                // It names no place in its file, which is all unread.
                let relative = reference.split('#').next().unwrap_or_default();
                files.insert(target_path(file, relative));
            }
            pending.extend(target);
        }
        while let Some(id) = pending.pop() {
            if !self.redirected.insert(id) {
                continue;
            }
            files.insert(self.nodes[id].file.to_owned());
            pending.extend(self.nodes[id].target);
            pending.extend(held.get(&id).into_iter().flatten());
        }
        files
    }

    /// The schemas in `now` whose `$ref` is not what stood at the same place in `was`.
    fn new_references(&self, was: Option<&Value>, now: &Value, out: &mut Vec<usize>) {
        let before = |word: &str| was.and_then(|was| was.get(word));
        if now.get("$ref").is_some_and(Value::is_string) && now.get("$ref") != before("$ref") {
            out.extend(self.id(now));
        }
        let properties = now.get("properties").and_then(Value::as_object);
        for (name, child) in properties.into_iter().flatten() {
            let was = before("properties").and_then(|all| all.get(name));
            self.new_references(was, child, out);
        }
        for word in ["items", "additionalProperties"] {
            if let Some(child) = now.get(word) {
                self.new_references(before(word), child, out);
            }
        }
        for (i, branch) in list(now, "oneOf").enumerate() {
            let was = before("oneOf").and_then(|all| all.get(i));
            self.new_references(was, branch, out);
        }
    }

    fn id(&self, schema: &Value) -> Option<usize> {
        self.ids.get(&from_ref(schema)).copied()
    }

    fn add(
        &mut self,
        file: &'a str,
        schema: &'a Value,
        holder: Option<(usize, Place<'a>)>,
        unread: &mut BTreeSet<String>,
    ) {
        let id = self.nodes.len();
        self.ids.insert(from_ref(schema), id);
        self.nodes.push(Node {
            file,
            schema,
            literal: false,
            holder,
            target: None,
            callers: Vec::new(),
            unread: !schema.is_object(),
        });
        for (word, value) in schema.as_object().into_iter().flatten() {
            match (word.as_str(), value) {
                ("properties", Value::Object(children)) => {
                    for (name, child) in children {
                        self.add(file, child, Some((id, Place::Property(name))), unread);
                    }
                }
                ("items", Value::Object(_)) => {
                    self.add(file, value, Some((id, Place::Items)), unread);
                }
                ("additionalProperties", Value::Object(_)) => {
                    self.add(file, value, Some((id, Place::Values(schema))), unread);
                }
                ("oneOf", Value::Array(branches)) => {
                    for branch in branches {
                        self.add(file, branch, Some((id, Place::Branch)), unread);
                    }
                }
                ("const", _) => self.add_literal(file, value),
                ("enum", Value::Array(values)) => {
                    for value in values {
                        self.add_literal(file, value);
                    }
                }
                ("$ref", Value::String(_)) | ("required", Value::Array(_)) => {}
                (
                    "$schema" | "description" | "default" | "type" | "pattern" | "minimum"
                    | "maximum" | "minLength" | "maxLength",
                    _,
                ) => {}
                // No word of a contract, or not in its form: what it refers to is
                // constrained in a way that is not known.
                _ => {
                    self.nodes[id].unread = true;
                    references_in(file, value, unread);
                }
            }
        }
    }

    /// An object or an array that a schema gives as a value, and those in it. Any other
    /// value has no part and names nothing.
    fn add_literal(&mut self, file: &'a str, value: &'a Value) {
        let parts: Vec<&'a Value> = match value {
            Value::Object(map) => map.values().collect(),
            Value::Array(values) => values.iter().collect(),
            _ => return,
        };
        self.ids.insert(from_ref(value), self.nodes.len());
        self.nodes.push(Node {
            file,
            schema: value,
            literal: true,
            holder: None,
            target: None,
            callers: Vec::new(),
            unread: false,
        });
        for part in parts {
            self.add_literal(file, part);
        }
    }

    /// The branches of a schema, in it and in them, and the schema.
    fn with_branches(&self, id: usize, out: &mut Set) {
        out.insert(id);
        for branch in list(self.nodes[id].schema, "oneOf") {
            if let Some(branch) = self.id(branch) {
                self.with_branches(branch, out);
            }
        }
    }

    /// A schema and all that it brings to its instance: its branches and what it refers to.
    fn brings(&self, id: usize, out: &mut Set) {
        if !out.insert(id) {
            return;
        }
        let node = &self.nodes[id];
        if node.unread {
            out.insert(UNREAD);
        }
        if let Some(target) = node.target {
            self.brings(target, out);
        }
        if node.literal {
            return;
        }
        for branch in list(node.schema, "oneOf") {
            if let Some(branch) = self.id(branch) {
                self.brings(branch, out);
            }
        }
    }

    /// What the schemas of one instance say about a part of it.
    fn step(&self, from: &Set, place: Place, out: &mut Set) {
        if matches!(place, Place::Branch) {
            out.extend(from);
            return;
        }
        for &id in from {
            if id == UNREAD {
                out.insert(UNREAD);
                continue;
            }
            let Node {
                schema, literal, ..
            } = self.nodes[id];
            let literals: Vec<&Value> = if literal {
                vec![schema]
            } else {
                let named = schema.get("const").into_iter();
                named.chain(list(schema, "enum")).collect()
            };
            for part in literals.into_iter().flat_map(|v| literal_parts(v, place)) {
                out.extend(self.id(part));
            }
            if literal {
                continue;
            }
            for part in schema_parts(schema, place) {
                match self.id(part) {
                    Some(part) => self.brings(part, out),
                    None => _ = out.insert(UNREAD),
                }
            }
        }
    }

    /// All that can apply to the instance of a schema: what the schema brings, and what
    /// each caller and holder says of it, whose own instance is found in the same way.
    /// References can form a cycle, so the sets grow until none does.
    fn said(&self, id: usize) -> Set {
        let mut sets: BTreeMap<usize, Set> = BTreeMap::new();
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            if sets.contains_key(&id) {
                continue;
            }
            let mut set = Set::new();
            self.brings(id, &mut set);
            if self.redirected.contains(&id) {
                set.insert(UNREAD);
            }
            sets.insert(id, set);
            pending.extend(&self.nodes[id].callers);
            pending.extend(self.nodes[id].holder.map(|(holder, _)| holder));
        }
        let ids: Vec<usize> = sets.keys().copied().collect();
        loop {
            let mut grew = false;
            for &id in &ids {
                let node = &self.nodes[id];
                let mut more = Set::new();
                for caller in &node.callers {
                    more.extend(&sets[caller]);
                }
                if let Some((holder, place)) = node.holder {
                    self.step(&sets[&holder], place, &mut more);
                }
                let set = sets.entry(id).or_default();
                let was = set.len();
                set.append(&mut more);
                grew |= set.len() > was;
            }
            if !grew {
                return sets.remove(&id).unwrap_or_default();
            }
        }
    }

    /// Whether a schema names a property of its instance itself, or can name any.
    fn names(&self, id: usize, name: &str) -> bool {
        if id == UNREAD {
            return true;
        }
        let schema = self.nodes[id].schema;
        let literal = |value: &Value| value.get(name).is_some();
        if self.nodes[id].literal {
            return literal(schema);
        }
        schema.get("additionalProperties").is_some()
            || schema.get("properties").is_some_and(literal)
            || list(schema, "required").any(|n| n == name)
            || schema.get("const").is_some_and(literal)
            || list(schema, "enum").any(literal)
    }
}

fn list<'v>(schema: &'v Value, word: &str) -> impl Iterator<Item = &'v Value> {
    let values = schema.get(word).and_then(Value::as_array);
    values.into_iter().flatten()
}

fn declares(map: &Value, name: &str) -> bool {
    map.get("properties").is_some_and(|p| p.get(name).is_some())
}

/// The schemas that `schema` itself has for a part of its instance.
fn schema_parts<'v>(schema: &'v Value, place: Place) -> Vec<&'v Value> {
    let properties = schema.get("properties").and_then(Value::as_object);
    let values = schema.get("additionalProperties");
    match place {
        Place::Property(name) => properties
            .and_then(|all| all.get(name))
            .or(values)
            .into_iter()
            .collect(),
        Place::Items => schema.get("items").into_iter().collect(),
        Place::Values(map) => properties
            .into_iter()
            .flatten()
            .filter(|(name, _)| !declares(map, name))
            .map(|(_, part)| part)
            .chain(values)
            .collect(),
        Place::Branch => vec![schema],
    }
}

/// What a literal value has at a part of itself.
fn literal_parts<'v>(value: &'v Value, place: Place) -> Vec<&'v Value> {
    match place {
        Place::Property(name) => value.get(name).into_iter().collect(),
        Place::Items => value.as_array().into_iter().flatten().collect(),
        Place::Values(map) => value
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, _)| !declares(map, name))
            .map(|(_, part)| part)
            .collect(),
        Place::Branch => vec![value],
    }
}

/// The files that any `$ref` in `value` names.
fn references_in(file: &str, value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                let relative = reference.split('#').next().unwrap_or_default();
                out.insert(target_path(file, relative));
            }
            for value in map.values() {
                references_in(file, value, out);
            }
        }
        Value::Array(values) => {
            for value in values {
                references_in(file, value, out);
            }
        }
        _ => {}
    }
}

/// The schemas before and after a change.
pub(crate) struct Callers<'a> {
    pub(crate) old: Tree<'a>,
    pub(crate) new: Tree<'a>,
}

impl Callers<'_> {
    /// What is said of the instance of a schema, by its two versions in the two trees.
    pub(crate) fn at(&self, old: &Value, new: &Value) -> Option<Said<'_>> {
        let (old, new) = (self.old.id(old)?, self.new.id(new)?);
        let mut own = Set::new();
        self.new.with_branches(new, &mut own);
        Some(Said {
            trees: self,
            old: self.old.said(old),
            new: self.new.said(new),
            own,
        })
    }

    /// What the old tree alone says of the instance of a schema.
    pub(crate) fn before(&self, old: &Value) -> Option<Said<'_>> {
        Some(Said {
            trees: self,
            old: self.old.said(self.old.id(old)?),
            new: Set::new(),
            own: Set::new(),
        })
    }
}

/// All that is said of one instance, before and after a change.
pub(crate) struct Said<'t> {
    trees: &'t Callers<'t>,
    old: Set,
    new: Set,
    /// The part of `new` that is the changed schema itself: what it adds is what is judged.
    own: Set,
}

impl Said<'_> {
    /// Whether the old tree names the property, or a caller in the new one does.
    pub(crate) fn names(&self, name: &str) -> bool {
        let Callers { old, new } = self.trees;
        self.old.iter().any(|id| old.names(*id, name))
            || self
                .new
                .difference(&self.own)
                .any(|id| new.names(*id, name))
    }

    /// What is said of a property of the instance.
    pub(crate) fn property(&self, name: &str) -> Self {
        let Callers { old, new } = self.trees;
        let mut said = Self {
            trees: self.trees,
            old: Set::new(),
            new: Set::new(),
            own: Set::new(),
        };
        old.step(&self.old, Place::Property(name), &mut said.old);
        new.step(&self.new, Place::Property(name), &mut said.new);
        for id in &self.own {
            let properties = new.nodes[*id].schema.get("properties");
            if let Some(child) = properties.and_then(|p| new.id(p.get(name)?)) {
                new.with_branches(child, &mut said.own);
            }
        }
        said
    }
}
