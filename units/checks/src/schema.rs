//! Comparing two versions of a schema: inside a major version nothing is removed or made
//! stricter, a closed list gains no value, and what is added has an example
//! (design/v3/3-contracts.md, contracts, "Guarantees"; contracts/README.md, "Lists of
//! values"). v2 has no code that reads a schema, so this is new and small. It
//! compares in the words that `contracts/README.md` allows, and nothing else.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::callers::{Callers, Said, Tree};

/// What a rule refuses in a change of one schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A property is gone.
    FieldRemoved,
    /// A name joined `required`.
    RequiredAdded,
    /// A word that makes the schema accept less.
    Stricter,
    /// A closed list (`enum`, `const`, the branches of `oneOf`) takes what it did not: a
    /// reader with the old schema refuses it (hgl-ai#4095).
    ClosedList,
}

impl Kind {
    pub fn rule(self) -> &'static str {
        match self {
            Self::FieldRemoved => "field-removed",
            Self::RequiredAdded => "required-added",
            Self::Stricter => "stricter",
            Self::ClosedList => "closed-list",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Change {
    pub kind: Kind,
    /// Where in the schema, such as `properties.n.minimum`.
    pub at: String,
    pub message: String,
}

/// What the new schema keeps, loses and gains against the old one.
#[derive(Debug, Default, PartialEq)]
pub struct Comparison {
    pub refused: Vec<Change>,
    /// The properties that the new schema has and the old one did not, by their path.
    pub added: Vec<String>,
}

pub fn compare(old: &Value, new: &Value) -> Comparison {
    // A standalone schema can still have references to its own fragments.
    let (was, now) = (BTreeMap::from([("", old)]), BTreeMap::from([("", new)]));
    // A caller can start to constrain its target in this change.
    let shared = [&was, &now]
        .map(shared_targets)
        .iter()
        .any(|s| s.contains(""));
    let callers = Callers {
        old: Tree::new(&was),
        new: Tree::new(&now),
    };
    compare_in_context(old, new, shared, Some(&callers))
}

/// `callers` holds the trees of `old` and `new`, or is `None` where a reference in one of
/// them cannot be followed: a shared schema then has no new property.
pub(crate) fn compare_in_context(
    old: &Value,
    new: &Value,
    shared: bool,
    callers: Option<&Callers>,
) -> Comparison {
    let mut out = Comparison::default();
    let peers = (!shared).then(Vec::new);
    let elsewhere = callers.map(|callers| Elsewhere { callers, shared });
    node(
        (old, new),
        &[],
        "",
        shared,
        peers.as_deref(),
        elsewhere,
        &mut out,
    );
    out.refused.sort();
    out
}

/// If a caller constrains the same object as a reference, the target's local
/// fields are incomplete. Judge that file, including its pointer targets, with
/// what its callers say (`Callers`), and follow its references once even in a cycle.
pub(crate) fn shared_targets(schemas: &BTreeMap<&str, &Value>) -> BTreeSet<String> {
    let mut shared = BTreeSet::new();
    let mut pending = Vec::new();
    for (path, schema) in schemas {
        references(schemas, path, schema, false, vec![], &mut |caller, file| {
            pending.push(target_path(caller, file));
        });
    }
    while let Some(path) = pending.pop() {
        if let Some(schema) = schemas.get(path.as_str())
            && shared.insert(path.clone())
        {
            referenced_files(&path, schema, &mut |caller, file| {
                pending.push(target_path(caller, file));
            });
        }
    }
    shared
}

/// With the whole file treated as shared, every reference is followed
/// regardless of its siblings. This pass needs no resolved targets.
pub(crate) fn referenced_files(path: &str, schema: &Value, visit: &mut impl FnMut(&str, &str)) {
    references(&BTreeMap::new(), path, schema, true, vec![], visit);
}

/// One step in the path to a `$ref` inside a schema.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RefStep {
    Property(String),
    Items,
    AdditionalProperties,
    OneOf(usize),
}

/// Every `$ref` of a schema, with its place in the schema, its target file and its
/// fragment (without `#`, empty when absent). Values inside `const`, `enum` and `default`
/// are literals and not visited.
pub(crate) fn schema_refs(schema: &Value, visit: &mut impl FnMut(&[RefStep], &str, &str)) {
    fn walk(schema: &Value, at: &mut Vec<RefStep>, visit: &mut impl FnMut(&[RefStep], &str, &str)) {
        let Some(map) = schema.as_object() else {
            return;
        };
        if let Some(r) = map.get("$ref").and_then(Value::as_str) {
            let (file, fragment) = r.split_once('#').unwrap_or((r, ""));
            visit(at, file, fragment);
        }
        if let Some(branches) = map.get("oneOf").and_then(Value::as_array) {
            for (i, branch) in branches.iter().enumerate() {
                at.push(RefStep::OneOf(i));
                walk(branch, at, visit);
                at.pop();
            }
        }
        if let Some(props) = map.get("properties").and_then(Value::as_object) {
            for (name, child) in props {
                at.push(RefStep::Property(name.clone()));
                walk(child, at, visit);
                at.pop();
            }
        }
        if let Some(child) = map.get("items") {
            at.push(RefStep::Items);
            walk(child, at, visit);
            at.pop();
        }
        if let Some(child) = map.get("additionalProperties") {
            at.push(RefStep::AdditionalProperties);
            walk(child, at, visit);
            at.pop();
        }
    }
    let mut at = Vec::new();
    walk(schema, &mut at, visit);
}

/// Resolve a contract-relative path in the input tree (also used for requests).
pub(crate) fn target_path(path: &str, relative: &str) -> String {
    if relative.is_empty() {
        return path.to_owned();
    }
    let mut parts: Vec<_> = path.split('/').collect();
    parts.pop();
    for part in relative.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    parts.join("/")
}

fn references<'a>(
    schemas: &BTreeMap<&str, &'a Value>,
    path: &str,
    schema: &'a Value,
    shared: bool,
    mut peers: Vec<&'a Value>,
    visit: &mut impl FnMut(&str, &str),
) {
    let Some(map) = schema.as_object() else {
        return;
    };
    if let Some(r) = map.get("$ref").and_then(Value::as_str) {
        let (file, pointer) = r.split_once('#').unwrap_or((r, ""));
        let resolved = target_path(path, file);
        let target = schemas
            .get(resolved.as_str())
            .and_then(|s| s.pointer(pointer));
        if shared
            || !peers.is_empty()
            || map
                .keys()
                .any(|k| !matches!(k.as_str(), "$ref" | "$schema" | "description" | "default"))
        {
            visit(path, file);
        }
        peers.extend(target);
    }
    // A branch sees its parent's instance. For a child property, carry only
    // the constraints on that child (a rule on request.body says nothing
    // about request.env). Decline when another choice or reference obscures it.
    if let Some(branches) = map.get("oneOf").and_then(Value::as_array) {
        for branch in branches {
            references(schemas, path, branch, true, vec![], visit);
            peers.push(branch);
        }
    }
    let children_shared = shared
        || map.contains_key("const")
        || map.contains_key("enum")
        || peers.iter().any(|peer| {
            ["$ref", "oneOf", "const", "enum"]
                .iter()
                .any(|k| peer.get(k).is_some())
        });
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        for (name, child) in props {
            let constraints = peers
                .iter()
                .filter_map(|peer| {
                    peer.get("properties")
                        .and_then(|p| p.get(name))
                        .or_else(|| peer.get("additionalProperties"))
                })
                .collect();
            references(schemas, path, child, children_shared, constraints, visit);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = map.get(key) {
            references(
                schemas,
                path,
                child,
                children_shared || !peers.is_empty(),
                vec![],
                visit,
            );
        }
    }
}

fn join(at: &str, part: &str) -> String {
    if at.is_empty() {
        part.to_owned()
    } else {
        format!("{at}.{part}")
    }
}

fn stricter(out: &mut Comparison, at: &str, word: &str, message: String) {
    out.refused.push(Change {
        kind: Kind::Stricter,
        at: join(at, word),
        message,
    });
}

fn closed_list(out: &mut Comparison, at: &str, word: &str, what: &str) {
    out.refused.push(Change {
        kind: Kind::ClosedList,
        at: join(at, word),
        message: format!(
            "{what}: a reader with the old schema refuses it, so it needs the next major version"
        ),
    });
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// Where to ask what the rest of the tree says of an instance.
#[derive(Clone, Copy)]
struct Elsewhere<'a> {
    callers: &'a Callers<'a>,
    /// Whether a caller can constrain the file that is compared.
    shared: bool,
}

impl<'a> Elsewhere<'a> {
    /// In a file that no caller constrains, the new version's other words are judged where
    /// they stand: only the old ones tell whether a property is new.
    fn said(self, old: &Value, new: &Value) -> Option<Said<'a>> {
        if self.shared {
            self.callers.at(old, new)
        } else {
            self.callers.before(old)
        }
    }
}

/// `peers` is all else that the old schema says about the same instance, or `None` where
/// that is not known here, as in a shared schema; `elsewhere` then finds it in the tree.
fn node(
    (old, new): (&Value, &Value),
    required_above: &[&str],
    at: &str,
    shared: bool,
    peers: Option<&[&Value]>,
    elsewhere: Option<Elsewhere>,
    out: &mut Comparison,
) {
    let all: Option<Vec<&Value>> = peers.map(|p| p.iter().copied().chain([old]).collect());
    let (parent, now) = (old, new);
    let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
        // A boolean schema or a value that is no schema: only a change is told.
        if old != new {
            stricter(out, at, "schema", "the schema changed its form".into());
        }
        return;
    };
    // A reference that is dropped leaves its target's words for inline ones, which this
    // comparison cannot read as the same: in a kept version it is refused.
    if old.contains_key("$ref") && !new.contains_key("$ref") {
        stricter(out, at, "$ref", "$ref is gone".into());
    }
    for word in ["type", "const", "pattern", "$ref"] {
        match (old.get(word), new.get(word)) {
            (o, Some(n)) if o != Some(n) => stricter(
                out,
                at,
                word,
                match o {
                    Some(o) => format!("{word} changed from {o} to {n}"),
                    None => format!("{word} {n} is new"),
                },
            ),
            _ => {}
        }
    }
    if let Some(new_enum) = new.get("enum").and_then(Value::as_array) {
        match old.get("enum").and_then(Value::as_array) {
            None => stricter(out, at, "enum", "enum is new".into()),
            Some(old_enum) => {
                for value in old_enum.iter().filter(|v| !new_enum.contains(v)) {
                    stricter(out, at, "enum", format!("enum no longer has {value}"));
                }
            }
        }
    }
    // Two different `const` are told above.
    if let Some(was) = literals(old)
        && !(old.contains_key("const") && new.contains_key("const"))
    {
        let word = if old.contains_key("const") {
            "const"
        } else {
            "enum"
        };
        match literals(new) {
            None => closed_list(out, at, word, &format!("{word} is gone")),
            Some(now) => {
                for value in now.iter().filter(|n| !was.iter().any(|w| same(w, n))) {
                    closed_list(out, at, word, &format!("{value} is new in {word}"));
                }
            }
        }
    }
    for (word, raised) in [
        ("minimum", true),
        ("minLength", true),
        ("maximum", false),
        ("maxLength", false),
    ] {
        let Some(n) = new.get(word).and_then(number) else {
            continue;
        };
        match old.get(word).and_then(number) {
            None => stricter(out, at, word, format!("{word} {n} is new")),
            Some(o) if (raised && n > o) || (!raised && n < o) => {
                let way = if raised { "raised" } else { "lowered" };
                stricter(out, at, word, format!("{word} {way} from {o} to {n}"));
            }
            _ => {}
        }
    }
    let was = str_list(old, "required");
    for name in str_list(new, "required") {
        if !was.contains(&name) && !required_above.contains(&name) {
            out.refused.push(Change {
                kind: Kind::RequiredAdded,
                at: join(at, "required"),
                message: format!("{name} is now required"),
            });
        }
    }
    let empty = serde_json::Map::new();
    let old_props = old
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let new_props = new
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    // A reference or an existing choice can constrain the same instance elsewhere.
    // A literal on an ancestor can also supply fields in any of its children.
    let shared = shared || old.contains_key("$ref") || old.contains_key("oneOf");
    let children_shared = shared || old.contains_key("const") || old.contains_key("enum");
    for (name, was) in old_props {
        let here = join(&join(at, "properties"), name);
        match new_props.get(name) {
            None => out.refused.push(Change {
                kind: Kind::FieldRemoved,
                at: here.clone(),
                message: format!("property {name} is gone"),
            }),
            Some(now) => {
                let peers = all.as_deref().and_then(|all| about(all, name));
                node(
                    (was, now),
                    &[],
                    &here,
                    children_shared,
                    peers.as_deref(),
                    elsewhere,
                    out,
                );
            }
        }
    }
    // An item, or a value of a map, has no other words only where no peer and no choice
    // speaks of this instance.
    let alone = !children_shared && peers.is_some_and(<[_]>::is_empty);
    let inner: Option<&[&Value]> = alone.then_some(&[]);
    for (name, now) in new_props
        .iter()
        .filter(|(n, _)| !old_props.contains_key(*n))
    {
        let here = join(&join(at, "properties"), name);
        // A map took any name with a value of its own schema: a name that is declared now
        // takes no less. What it adds needs an example by its own name alone.
        if let Some(was) = old.get("additionalProperties") {
            let mut value = Comparison::default();
            node(
                (was, now),
                &[],
                &here,
                children_shared,
                inner,
                elsewhere,
                &mut value,
            );
            out.refused.append(&mut value.refused);
        }
        out.added.push(here);
    }
    match (old.get("items"), new.get("items")) {
        (Some(o), Some(n)) => node(
            (o, n),
            &[],
            &join(at, "items"),
            children_shared,
            inner,
            elsewhere,
            out,
        ),
        (None, Some(_)) => stricter(out, at, "items", "items is new".into()),
        _ => {}
    }
    match (
        old.get("additionalProperties"),
        new.get("additionalProperties"),
    ) {
        (Some(o), Some(n)) => node(
            (o, n),
            &[],
            &join(at, "additionalProperties"),
            children_shared,
            inner,
            elsewhere,
            out,
        ),
        (None, Some(_)) => stricter(
            out,
            at,
            "additionalProperties",
            "additionalProperties is new".into(),
        ),
        _ => {}
    }
    match (
        old.get("oneOf").and_then(Value::as_array),
        new.get("oneOf").and_then(Value::as_array),
    ) {
        (Some(o), Some(n)) => {
            if n.len() < o.len() {
                stricter(
                    out,
                    at,
                    "oneOf",
                    format!("oneOf has {} branches, it had {}", n.len(), o.len()),
                );
            }
            // A oneOf branch constrains the same object as its ancestors.
            let required_here: Vec<_> = required_above.iter().copied().chain(was).collect();
            for (i, (o, n)) in o.iter().zip(n).enumerate() {
                let here = join(at, &format!("oneOf[{i}]"));
                node(
                    (o, n),
                    &required_here,
                    &here,
                    true,
                    all.as_deref(),
                    elsewhere,
                    out,
                );
            }
            // Beside a branch that matches everything, one more match only rules out: the
            // old schema takes all that the new one takes.
            if !o.iter().any(unconditional) {
                for i in o.len()..n.len() {
                    closed_list(out, at, "oneOf", &format!("oneOf[{i}] is new"));
                }
            }
            // Each is enough to tell that a property is new: the tree also follows a
            // reference, where the words here stop.
            let said = elsewhere.and_then(|elsewhere| elsewhere.said(parent, now));
            let known: Vec<Known> = all
                .map(Known::Here)
                .into_iter()
                .chain(said.map(Known::Elsewhere))
                .collect();
            second_matches([parent, now], [o, n], &required_here, &known, at, out);
        }
        (None, Some(branches)) => {
            let said = elsewhere
                .filter(|_| shared)
                .and_then(|elsewhere| elsewhere.said(parent, now));
            let is_new = |name: &str| {
                new_props.contains_key(name)
                    && !old_props.contains_key(name)
                    && !was.contains(&name)
                    && !required_above.contains(&name)
                    && !old.get("const").is_some_and(|v| v.get(name).is_some())
                    && !old
                        .get("enum")
                        .and_then(Value::as_array)
                        .is_some_and(|values| values.iter().any(|v| v.get(name).is_some()))
                    && !said.as_ref().is_some_and(|said| said.names(name))
            };
            // `required` does not exclude non-objects.
            if (!shared || said.is_some())
                && !old.contains_key("additionalProperties")
                && old.get("type").and_then(Value::as_str) == Some("object")
                && preserves_old_objects(branches, &is_new)
            {
                // The branches that name a new field are exclusions: the one branch
                // that matches every object makes a second match a rejection. What
                // they mention is not a variant that an example can carry; a new
                // top-level property is already recorded above.
            } else {
                stricter(out, at, "oneOf", "oneOf is new".into());
            }
        }
        // The branches are what a reader accepted: taking them away, for inline words
        // or for none, is not a change that this comparison can call a growth.
        (Some(_), None) => stricter(out, at, "oneOf", "oneOf is gone".into()),
        _ => {}
    }
}

fn str_list<'a>(map: &'a Map<String, Value>, word: &str) -> Vec<&'a str> {
    map.get(word)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn child<'a>(schema: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    schema?.get("properties")?.get(name)
}

fn is_object(schema: Option<&Value>) -> bool {
    schema.and_then(|s| s.get("type")).and_then(Value::as_str) == Some("object")
}

/// `oneOf` takes exactly one match, so a value that one old branch matched is refused once
/// a second one matches it. A branch that is appended, or that accepts more than it did,
/// must be apart from each other old branch; an appended one may also ask for a property
/// that the old schema did not know.
fn second_matches(
    [parent, now]: [&Value; 2],
    [old_branches, new_branches]: [&[Value]; 2],
    required_above: &[&str],
    known: &[Known],
    at: &str,
    out: &mut Comparison,
) {
    for (j, branch) in new_branches.iter().enumerate() {
        let grown = match old_branches.get(j) {
            Some(was) => accepts_more(was, branch, required_above),
            None => !known
                .iter()
                .any(|old| needs_new_field(branch, old, Some(parent), Some(now))),
        };
        // What the schema around the branches says holds for every old value too, such as
        // an `enum` that did not have the branch's value yet.
        if !grown || apart(branch, parent, Some(parent)) {
            continue;
        }
        if let Some(i) = (0..old_branches.len())
            .find(|i| *i != j && !apart(branch, &old_branches[*i], Some(parent)))
        {
            stricter(
                out,
                at,
                "oneOf",
                format!("oneOf[{j}] can also match what oneOf[{i}] matched alone"),
            );
        }
    }
}

/// Whether the way back from `new` to `old` makes the schema accept less. A property that
/// only `new` declares was open before, so its loss on the way back says nothing.
fn accepts_more(old: &Value, new: &Value, required_above: &[&str]) -> bool {
    let mut back = Comparison::default();
    node((new, old), required_above, "", true, None, None, &mut back);
    back.refused
        .iter()
        .any(|c| matches!(c.kind, Kind::Stricter | Kind::RequiredAdded))
}

/// All that is known of one instance before a property is added to it.
enum Known<'a> {
    /// What the schema itself says, where nothing else can say more.
    Here(Vec<&'a Value>),
    /// What the whole tree says.
    Elsewhere(Said<'a>),
}

impl Known<'_> {
    fn names(&self, name: &str) -> bool {
        match self {
            Self::Here(old) => knows(old, name),
            Self::Elsewhere(said) => said.names(name),
        }
    }

    /// What is known of a property, or `None` where that cannot be told.
    fn property(&self, name: &str) -> Option<Self> {
        match self {
            Self::Here(old) => about(old, name).map(Self::Here),
            Self::Elsewhere(said) => Some(Self::Elsewhere(said.property(name))),
        }
    }
}

/// Whether some schema of `old`, all of which describe one instance, names the property,
/// or can name any.
fn knows(old: &[&Value], name: &str) -> bool {
    old.iter().any(|schema| {
        let literal = |v: &Value| v.get(name).is_some();
        let list = |word: &str| schema.get(word).and_then(Value::as_array);
        schema.get("$ref").is_some()
            || schema.get("additionalProperties").is_some()
            || child(Some(schema), name).is_some()
            || list("required").is_some_and(|names| names.iter().any(|n| n == name))
            || schema.get("const").is_some_and(literal)
            || list("enum").is_some_and(|values| values.iter().any(literal))
            || list("oneOf").is_some_and(|b| b.iter().any(|b| knows(&[b], name)))
    })
}

/// What the schemas of `old` say about a property, or `None` where one says it in a word
/// that this does not follow.
fn about<'a>(old: &[&'a Value], name: &str) -> Option<Vec<&'a Value>> {
    let mut found = Vec::new();
    for schema in old {
        if ["$ref", "additionalProperties", "const", "enum"]
            .iter()
            .any(|word| schema.get(word).is_some())
        {
            return None;
        }
        found.extend(child(Some(schema), name));
        if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
            found.extend(about(&branches.iter().collect::<Vec<_>>(), name)?);
        }
    }
    Some(found)
}

/// Whether each value that the branch matches has a declared property that the old schema
/// did not know. `old` is all that is known of the instance; `was` and `now`
/// are the schema that holds the branch, before and after.
fn needs_new_field(branch: &Value, old: &Known, was: Option<&Value>, now: Option<&Value>) -> bool {
    let Some(map) = branch.as_object() else {
        return false;
    };
    if let Some(nested) = map.get("oneOf").and_then(Value::as_array)
        && !nested.is_empty()
        && nested.iter().all(|b| needs_new_field(b, old, was, now))
    {
        return true;
    }
    // `required` and `properties` say nothing about a value that is no object.
    if !is_object(was) && !is_object(Some(branch)) {
        return false;
    }
    let mut required = str_list(map, "required");
    if required.iter().any(|name| {
        !old.names(name) && (child(now, name).is_some() || child(Some(branch), name).is_some())
    }) {
        return true;
    }
    required.extend(
        was.and_then(Value::as_object)
            .map(|w| str_list(w, "required"))
            .unwrap_or_default(),
    );
    required.iter().any(|name| {
        child(Some(branch), name).is_some_and(|inner| {
            old.property(name)
                .is_some_and(|old| needs_new_field(inner, &old, child(was, name), child(now, name)))
        })
    })
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The values that a schema names, where it names them.
fn literals(map: &Map<String, Value>) -> Option<Vec<&Value>> {
    match map.get("const") {
        Some(value) => Some(vec![value]),
        None => Some(map.get("enum")?.as_array()?.iter().collect()),
    }
}

/// JSON Schema's equality: a number is its value, however it is written.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a == b || a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, a)| b.get(k).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

/// Whether no value that `parent` takes can match both schemas: their types or the values
/// they name differ, at the top or on a property that such a value must have.
fn apart(a: &Value, b: &Value, parent: Option<&Value>) -> bool {
    let (Some(left), Some(right)) = (a.as_object(), b.as_object()) else {
        return false;
    };
    let types = |map: &Map<String, Value>| -> Option<Vec<String>> {
        let named = match map.get("type") {
            Some(t) => vec![t.as_str()?.to_owned()],
            None => literals(map)?
                .iter()
                .map(|v| json_type(v).to_owned())
                .collect(),
        };
        // An integer is a number too.
        Some(
            named
                .iter()
                .map(|t| t.replace("integer", "number"))
                .collect(),
        )
    };
    if let (Some(l), Some(r)) = (types(left), types(right))
        && !l.iter().any(|t| r.contains(t))
    {
        return true;
    }
    if let (Some(l), Some(r)) = (literals(left), literals(right))
        && !l.iter().any(|l| r.iter().any(|r| same(l, r)))
    {
        return true;
    }
    for (one, other) in [(left, b), (right, a)] {
        if let Some(nested) = one.get("oneOf").and_then(Value::as_array)
            && !nested.is_empty()
            && nested.iter().all(|n| apart(n, other, parent))
        {
            return true;
        }
    }
    if ![Some(a), Some(b), parent].into_iter().any(is_object) {
        return false;
    }
    [Some(left), Some(right), parent.and_then(Value::as_object)]
        .into_iter()
        .flatten()
        .flat_map(|map| str_list(map, "required"))
        .any(|name| match (child(Some(a), name), child(Some(b), name)) {
            (Some(l), Some(r)) => apart(l, r, child(parent, name)),
            _ => false,
        })
}

/// A branch that says nothing matches every value.
fn unconditional(branch: &Value) -> bool {
    branch.as_object().is_some_and(|map| {
        map.keys()
            .all(|key| matches!(key.as_str(), "description" | "default"))
    })
}

/// With the new fields absent, exactly one branch must match every old object.
fn preserves_old_objects(branches: &[Value], is_new: &impl Fn(&str) -> bool) -> bool {
    let (all, rest): (Vec<_>, Vec<_>) = branches.iter().partition(|b| unconditional(b));
    all.len() == 1 && rest.iter().all(|b| requires_new_field(b, is_new))
}

fn requires_new_field(branch: &Value, is_new: &impl Fn(&str) -> bool) -> bool {
    let Some(map) = branch.as_object() else {
        return false;
    };
    // Property constraints may narrow a match, but cannot require presence.
    if !map.keys().all(|key| {
        matches!(
            key.as_str(),
            "description" | "default" | "required" | "properties" | "oneOf"
        )
    }) {
        return false;
    }
    if let Some(nested) = map.get("oneOf") {
        return nested.as_array().is_some_and(|branches| {
            !branches.is_empty() && branches.iter().all(|b| requires_new_field(b, is_new))
        });
    }
    map.get("required")
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|name| name.as_str().is_some_and(is_new)))
}

/// How a description says that a string is an open list (contracts/README.md): these words
/// around the known values, each in backticks.
const OPEN: &str = "Open list:";
const OTHER: &str = "; a reader takes any other as \"other\".";

/// A string that takes values its description does not name.
#[derive(Debug, PartialEq)]
pub struct OpenList {
    /// Its path, as in `Comparison::added`; empty for the schema itself.
    pub at: String,
    /// The values that its description names.
    pub known: Vec<String>,
    /// Why it is not written as an open list is.
    pub wrong: Option<&'static str>,
}

/// Every schema in `schema` whose description says that it is an open list.
pub fn open_lists(schema: &Value) -> Vec<OpenList> {
    let mut found = Vec::new();
    find_open_lists(schema, "", &mut found);
    found
}

fn find_open_lists(schema: &Value, at: &str, found: &mut Vec<OpenList>) {
    let Some(map) = schema.as_object() else {
        return;
    };
    let text = map.get("description").and_then(Value::as_str);
    if let Some((_, rest)) = text.and_then(|t| t.split_once(OPEN)) {
        let named = rest.split_once(OTHER).map(|(named, _)| named);
        let known: Vec<String> = named
            .unwrap_or_default()
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect();
        let wrong = if literals(map).is_some() {
            Some("it has an enum or a const, which close it")
        } else if map.get("type").and_then(Value::as_str) != Some("string")
            || !map.contains_key("pattern")
        {
            Some("it is no string with a pattern")
        } else if known.is_empty() {
            Some(
                "its description does not read: Open list: `a`, `b`; a reader takes any other as \"other\".",
            )
        } else {
            None
        };
        found.push(OpenList {
            at: at.to_owned(),
            known,
            wrong,
        });
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        for (name, child) in props {
            find_open_lists(child, &join(&join(at, "properties"), name), found);
        }
    }
    for word in ["items", "additionalProperties"] {
        if let Some(child) = map.get(word) {
            find_open_lists(child, &join(at, word), found);
        }
    }
    let branches = map.get("oneOf").and_then(Value::as_array);
    for (i, branch) in branches.into_iter().flatten().enumerate() {
        find_open_lists(branch, &join(at, &format!("oneOf[{i}]")), found);
    }
}

const LEVEL_TAG: &str = "Level:";
const LEVEL_MSG: &str =
    "top description Level: must read `Level: the task's.` or `Level: the model's.`";

/// The two state levels a contract may declare (`design/v3/3-contracts.md`, point 6;
/// `contracts/README.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Task,
    Model,
}

/// What a schema's top-level `description` declares about its state level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateLevel {
    Absent,
    Valid(Level),
    Invalid(&'static str),
}

/// Reads the `Level:` declaration in a schema's top-level `description`, if present.
pub fn state_level(schema: &Value) -> StateLevel {
    let Some(text) = schema.get("description").and_then(Value::as_str) else {
        return StateLevel::Absent;
    };
    let mut found = Vec::new();
    let mut offset = 0;
    while let Some(pos) = text[offset..].find(LEVEL_TAG) {
        let next = offset + pos + LEVEL_TAG.len();
        found.push(&text[next..]);
        offset = next;
    }
    let &[rest] = found.as_slice() else {
        return if found.is_empty() {
            StateLevel::Absent
        } else {
            StateLevel::Invalid("top description declares Level: more than once")
        };
    };
    let (level, tail) = if let Some(tail) = rest.strip_prefix(" the task's") {
        (Level::Task, tail)
    } else if let Some(tail) = rest.strip_prefix(" the model's") {
        (Level::Model, tail)
    } else {
        return StateLevel::Invalid(LEVEL_MSG);
    };
    if valid_level_tail(tail) {
        StateLevel::Valid(level)
    } else {
        StateLevel::Invalid(LEVEL_MSG)
    }
}

fn valid_level_tail(tail: &str) -> bool {
    if valid_level_separator(tail) {
        return true;
    }
    tail.strip_prefix(" (").is_some_and(valid_parenthetical)
}

fn valid_level_separator(tail: &str) -> bool {
    if tail.is_empty() {
        return true;
    }
    if let Some(after) = tail.strip_prefix('.') {
        return after.is_empty() || after.starts_with(char::is_whitespace);
    }
    if let Some(after) = tail.strip_prefix([',', ';']) {
        return after.starts_with(char::is_whitespace) && !after.trim().is_empty();
    }
    false
}

fn valid_parenthetical(inner: &str) -> bool {
    let mut depth = 1usize;
    let mut end = None;
    for (i, ch) in inner.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = end else {
        return false;
    };
    if inner[..close].trim().is_empty() {
        return false;
    }
    valid_level_separator(&inner[close + 1..])
}

fn is_doc_state_kind(kind: &str) -> bool {
    matches!(
        kind,
        "task" | "worker" | "seat" | "handoff" | "bundle" | "pr" | "timeline" | "blocked"
    )
}

fn is_state_prop(name: &str) -> bool {
    matches!(
        name,
        "task" | "worker" | "workers" | "seat" | "seat_parts" | "binding" | "bindings"
    ) || matches!(name, "session" | "session_id" | "handoff")
}

/// Whether a newly added contract schema holds state of a task or of a worker and must
/// declare `Level: the task's.` or `Level: the model's.` in its top `description`.
/// `schemas` holds the head schemas (and resolved aliases) so `$ref` targets are followed.
pub fn requires_level(path: &str, schema: &Value, schemas: &BTreeMap<&str, &Value>) -> bool {
    requires_level_with(path, schema, schemas, &|caller, file| {
        Some(target_path(caller, file))
    })
}

pub(crate) fn requires_level_with(
    path: &str,
    schema: &Value,
    schemas: &BTreeMap<&str, &Value>,
    resolve: &dyn Fn(&str, &str) -> Option<String>,
) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let bare = file.strip_suffix(".schema.json").unwrap_or(file);
    let exempt = ["override.", "doc.rules."];
    if exempt.iter().any(|p| bare.starts_with(p)) {
        return false;
    }
    if bare.starts_with("handoff.") || bare.starts_with("cmd.tree.") {
        return true;
    }
    if let Some(rest) = bare.strip_prefix("doc.") {
        let parts: Vec<&str> = rest.split('.').collect();
        if parts.len() >= 3 && is_doc_state_kind(parts[1]) {
            return true;
        }
    }
    let lookup = StateLookup {
        root_path: path,
        root: schema,
        schemas,
        resolve,
    };
    let mut visited = BTreeSet::from([(path.to_owned(), String::new())]);
    lookup.carries_state(path, schema, &mut visited)
}

fn is_state_ref(name: &str) -> bool {
    let prefixes = ["handoff.", "binding.", "seat-parts."];
    prefixes.iter().any(|p| name.starts_with(p))
}

fn pointer_selects_state_prop(pointer: &str) -> bool {
    let mut segments = pointer.strip_prefix('/').unwrap_or(pointer).split('/');
    let mut selected = None;
    while let Some(seg) = segments.next() {
        if seg == "properties" {
            selected = segments.next();
        } else {
            selected = None;
        }
    }
    selected.is_some_and(|prop| {
        let decoded = prop.replace("~1", "/").replace("~0", "~");
        is_state_prop(&decoded)
    })
}

fn has_state_key(map: &Map<String, Value>) -> bool {
    let props = map.get("properties").and_then(Value::as_object);
    let req = str_list(map, "required");
    if props.is_some_and(|p| p.keys().any(|k| is_state_prop(k))) {
        return true;
    }
    if req.iter().any(|k| is_state_prop(k)) {
        return true;
    }
    req.contains(&"repo") && (req.contains(&"issue") || req.contains(&"pr"))
}

struct StateLookup<'a> {
    root_path: &'a str,
    root: &'a Value,
    schemas: &'a BTreeMap<&'a str, &'a Value>,
    resolve: &'a dyn Fn(&str, &str) -> Option<String>,
}

impl StateLookup<'_> {
    fn carries_state(
        &self,
        path: &str,
        node: &Value,
        visited: &mut BTreeSet<(String, String)>,
    ) -> bool {
        let Some(map) = node.as_object() else {
            return false;
        };
        if let Some(reference) = map.get("$ref").and_then(Value::as_str)
            && self.ref_carries_state(path, reference, visited)
        {
            return true;
        }
        if has_state_key(map) {
            return true;
        }
        if let Some(props) = map.get("properties").and_then(Value::as_object)
            && props.values().any(|c| self.carries_state(path, c, visited))
        {
            return true;
        }
        for word in ["items", "additionalProperties"] {
            if let Some(child) = map.get(word)
                && self.carries_state(path, child, visited)
            {
                return true;
            }
        }
        let branches = map.get("oneOf").and_then(Value::as_array);
        branches.is_some_and(|list| list.iter().any(|b| self.carries_state(path, b, visited)))
    }

    fn ref_carries_state(
        &self,
        path: &str,
        reference: &str,
        visited: &mut BTreeSet<(String, String)>,
    ) -> bool {
        let (file, pointer) = reference.split_once('#').unwrap_or((reference, ""));
        let Some(resolved) = (self.resolve)(path, file) else {
            return false;
        };
        let name = resolved.rsplit('/').next().unwrap_or(&resolved);
        if name == "envelope.v1.schema.json" {
            return false;
        }
        if !visited.insert((resolved.clone(), pointer.to_owned())) {
            return false;
        }
        if pointer.is_empty() && is_state_ref(name) {
            return true;
        }
        let target = match self.schemas.get(resolved.as_str()).copied() {
            Some(target) => target,
            None if resolved == self.root_path => self.root,
            None => return !pointer.is_empty() && pointer_selects_state_prop(pointer),
        };
        if pointer.is_empty() {
            if state_level(target) != StateLevel::Absent {
                return true;
            }
            return self.carries_state(&resolved, target, visited);
        }
        let Some(sub) = target.pointer(pointer) else {
            return false;
        };
        pointer_selects_state_prop(pointer) || self.carries_state(&resolved, sub, visited)
    }
}

/// Whether `value`, an example, holds the property that `compare` listed in `added` by
/// its path (`properties.a.properties.x`, through `items`, `additionalProperties` and
/// the branches of `oneOf`), at that place and not elsewhere. An example that is a whole
/// message (exactly `env` and `body`) is read by its `body`, as the schema describes it.
/// A property name with a `.` in it cannot be told from a path: it is not found.
pub fn carries_at(value: &Value, path: &str) -> bool {
    !values_at(value, path).is_empty()
}

/// What `value`, an example, holds at a path, as `carries_at` reads both.
pub fn values_at<'a>(value: &'a Value, path: &str) -> Vec<&'a Value> {
    let value = match value {
        Value::Object(map) if map.len() == 2 && map.contains_key("env") => {
            map.get("body").unwrap_or(value)
        }
        _ => value,
    };
    let tokens: Vec<&str> = path.split('.').filter(|t| !t.is_empty()).collect();
    let mut found = Vec::new();
    reach(value, &tokens, &mut found);
    found
}

fn reach<'a>(value: &'a Value, tokens: &[&str], found: &mut Vec<&'a Value>) {
    let Some((&token, rest)) = tokens.split_first() else {
        found.push(value);
        return;
    };
    match (token, value) {
        ("properties", Value::Object(map)) => {
            if let Some((name, rest)) = rest.split_first()
                && let Some(value) = map.get(*name)
            {
                reach(value, rest, found);
            }
        }
        ("items", Value::Array(items)) => items.iter().for_each(|v| reach(v, rest, found)),
        ("additionalProperties", Value::Object(map)) => {
            map.values().for_each(|v| reach(v, rest, found));
        }
        (branch, _) if branch.starts_with("oneOf[") => reach(value, rest, found),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kinds(old: Value, new: Value) -> Vec<(Kind, String)> {
        compare(&old, &new)
            .refused
            .into_iter()
            .map(|c| (c.kind, c.at))
            .collect()
    }

    /// The places where a closed list takes more.
    fn grown(old: &Value, new: &Value) -> Vec<String> {
        let refused = compare(old, new).refused.into_iter();
        refused
            .filter(|c| c.kind == Kind::ClosedList)
            .map(|c| c.at)
            .collect()
    }

    fn props(p: Value) -> Value {
        json!({"type": "object", "properties": p})
    }

    #[test]
    fn a_property_that_is_gone_is_found_where_it_was() {
        let old = props(json!({"a": {"type": "string"}, "b": props(json!({"c": {}}))}));
        let new = props(json!({"a": {"type": "string"}, "b": props(json!({}))}));
        assert_eq!(
            kinds(old, new),
            [(Kind::FieldRemoved, "properties.b.properties.c".to_owned())]
        );
    }

    #[test]
    fn a_name_that_joins_required_is_found() {
        let old = json!({"required": ["a"]});
        assert_eq!(
            kinds(old.clone(), json!({"required": ["a", "b"]})),
            [(Kind::RequiredAdded, "required".to_owned())]
        );
        // A name that leaves `required` loosens the schema.
        assert!(kinds(old, json!({})).is_empty());
    }

    #[test]
    fn each_word_that_makes_a_schema_accept_less_is_stricter() {
        let table = [
            (json!({"type": "integer"}), json!({"type": "string"}), true),
            (json!({}), json!({"type": "string"}), true),
            (json!({"type": "string"}), json!({}), false),
            (json!({"enum": ["a", "b"]}), json!({"enum": ["a"]}), true),
            (json!({"enum": ["a"]}), json!({"enum": ["a", "b"]}), false),
            (json!({}), json!({"enum": ["a"]}), true),
            (json!({"enum": ["a"]}), json!({}), false),
            (json!({"const": 1}), json!({"const": 2}), true),
            (json!({}), json!({"const": 2}), true),
            (json!({"const": 2}), json!({}), false),
            (json!({"pattern": "^a"}), json!({"pattern": "^b"}), true),
            (json!({}), json!({"pattern": "^b"}), true),
            (json!({"pattern": "^a"}), json!({}), false),
            (json!({"minimum": 0}), json!({"minimum": 1}), true),
            (json!({"minimum": 1}), json!({"minimum": 0}), false),
            (json!({}), json!({"minimum": 0}), true),
            (json!({"minLength": 1}), json!({"minLength": 2}), true),
            (json!({"minLength": 2}), json!({"minLength": 1}), false),
            (json!({"maximum": 5}), json!({"maximum": 4}), true),
            (json!({"maximum": 4}), json!({"maximum": 5}), false),
            (json!({}), json!({"maxLength": 5}), true),
            (json!({"maxLength": 5}), json!({"maxLength": 4}), true),
            (json!({"maxLength": 5}), json!({"maxLength": 6}), false),
            (json!({"$ref": "a.json"}), json!({"$ref": "b.json"}), true),
            (json!({}), json!({"items": {}}), true),
            (json!({"items": {}}), json!({}), false),
            (
                json!({"items": {"minimum": 0}}),
                json!({"items": {"minimum": 1}}),
                true,
            ),
            (json!({}), json!({"additionalProperties": {}}), true),
            (
                json!({"additionalProperties": {"type": "string"}}),
                json!({"additionalProperties": {"type": "integer"}}),
                true,
            ),
            (json!({"additionalProperties": {}}), json!({}), false),
            (json!({"oneOf": [{}, {}]}), json!({"oneOf": [{}]}), true),
            (json!({"oneOf": [{}]}), json!({"oneOf": [{}, {}]}), true),
            (json!({"oneOf": [{}]}), json!({}), true),
            (
                json!({"oneOf": [{"type": "string"}]}),
                json!({"type": "string"}),
                true,
            ),
            (
                json!({"$ref": "a.json", "type": "object"}),
                json!({"type": "object"}),
                true,
            ),
            (json!({"$ref": "a.json"}), json!({}), true),
            (
                json!({"oneOf": [{"minimum": 0}]}),
                json!({"oneOf": [{"minimum": 3}]}),
                true,
            ),
            (
                json!({"description": "a"}),
                json!({"description": "b"}),
                false,
            ),
            (json!({"default": 1}), json!({"default": 2}), false),
            (json!({}), json!({"default": {"a": 1}}), false),
            (json!({"default": "a"}), json!({}), false),
        ];
        for (old, new, refused) in table {
            let found = kinds(old.clone(), new.clone());
            assert_eq!(
                found.iter().any(|(k, _)| *k == Kind::Stricter),
                refused,
                "{old} -> {new}: {found:?}"
            );
        }
    }

    #[test]
    fn envelope_exclusions_only_match_with_new_fields() {
        let old = props(json!({"to": {}, "seat": {}, "kind": {}, "role": {}}));
        let mut new = old.clone();
        for name in ["to_parts", "seat_parts", "account", "model"] {
            new["properties"][name] = json!({});
        }
        new["oneOf"] = json!([
            {"description": "Every envelope matches this branch."},
            {"required": ["to", "to_parts"]},
            {"required": ["to_parts"], "properties": {"kind": {"pattern": "^(evt|req|reply)\\."}}},
            {"required": ["seat", "seat_parts"]},
            {"required": ["seat_parts"], "properties": {"role": {"enum": []}}},
            {"required": ["seat_parts", "account", "model"], "properties": {
                "seat_parts": {"required": ["role"], "properties": {"role": {"const": "pin"}}}
            }},
            {"oneOf": [{"required": ["account"]}, {"required": ["model"]}]}
        ]);
        let found = compare(&old, &new);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(
            found.added,
            [
                "properties.account",
                "properties.model",
                "properties.seat_parts",
                "properties.to_parts",
            ]
        );
    }

    #[test]
    fn a_new_one_of_must_match_old_objects_exactly_once() {
        let old = props(json!({"a": {}}));
        let mut new = props(json!({"a": {}, "b": {}}));
        for branches in [
            json!([{"required": ["b"]}]),
            json!([{}, {"description": "also matches"}, {"required": ["b"]}]),
            json!([{}, {"default": 1}, {"required": ["b"]}]),
            json!([{}, {"required": ["a"]}]),
            json!([{}, {"required": ["undeclared"]}]),
            json!([{}, {"properties": {"a": {"const": 1}}}]),
            json!([{}, {"$ref": "other.json"}]),
            json!([{}, {"required": ["b"], "not": {}}]),
            json!([{}, {"oneOf": [{"required": ["b"]}, {"required": ["a"]}]}]),
            json!([{}, {"oneOf": []}]),
        ] {
            new["oneOf"] = branches;
            assert_eq!(
                kinds(old.clone(), new.clone()),
                [(Kind::Stricter, "oneOf".to_owned())],
                "{new}"
            );
        }
    }

    #[test]
    fn an_existing_field_can_be_known_outside_properties() {
        for constraints in [
            json!({"required": ["b"]}),
            json!({"enum": [{"a": "x", "b": "y"}, {"b": "y"}]}),
            json!({"const": {"a": "x", "b": "y"}}),
            json!({"additionalProperties": {"type": "string"}}),
            json!({"$ref": "other.schema.json"}),
        ] {
            let mut old = constraints;
            old["type"] = json!("object");
            old["properties"] = json!({"a": {}});
            let mut new = old.clone();
            new["properties"]["b"] = json!({"type": "string"});
            new["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
            assert_eq!(
                kinds(old.clone(), new),
                [(Kind::Stricter, "oneOf".to_owned())],
                "{old}"
            );
        }
    }

    #[test]
    fn default_is_a_note_in_choices_and_references() {
        // New oneOf with `default` on both the unconditional branch and the exclusion branch.
        let mut old = props(json!({"a": {}}));
        old["default"] = json!({"b": 1});
        let mut new = old.clone();
        new["properties"]["b"] = json!({"type": "integer", "default": 1});
        new["oneOf"] = json!([
            {"default": {"a": 1}},
            {"required": ["b"], "default": {"b": 2}},
        ]);
        let found = compare(&old, &new);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(found.added, ["properties.b"]);

        // Existing oneOf whose unconditional branch holds `default` allows appending an exclusion.
        let mut existing = props(json!({"a": {}}));
        existing["oneOf"] = json!([{"default": {"a": 1}}, {"required": ["a"]}]);
        let mut appended = existing.clone();
        appended["properties"]["b"] = json!({});
        appended["oneOf"]
            .as_array_mut()
            .unwrap()
            .push(json!({"required": ["b"], "default": 0}));
        let found = compare(&existing, &appended);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(found.added, ["properties.b"]);

        // `default` beside `$ref` does not make the target shared, and beside another
        // constraint does not mark the caller unread in `callers.rs`.
        let bare_caller = props(json!({
            "target": props(json!({"a": {}})),
            "caller": {"$ref": "#/properties/target", "default": {"b": 1, "$ref": "#/properties/target"}}
        }));
        assert!(shared_targets(&BTreeMap::from([("", &bare_caller)])).is_empty());

        for caller in [
            json!({"$ref": "#/properties/target", "default": {"b": 1}}),
            json!({"$ref": "#/properties/target", "required": ["a"], "default": {"b": 1}}),
        ] {
            let old = props(json!({
                "target": props(json!({"a": {}})),
                "caller": caller
            }));
            let mut new = old.clone();
            new["properties"]["target"]["properties"]["b"] = json!({});
            new["properties"]["target"]["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
            assert!(kinds(old, new).is_empty(), "{caller}");
        }
    }

    #[test]
    fn a_local_reference_can_supply_fields_to_its_target() {
        let mut old = props(json!({
            "target": props(json!({"a": {}})),
            "caller": {"$ref": "#/properties/target", "properties": {"b": {}}}
        }));
        let mut new = old.clone();
        new["properties"]["target"]["properties"]["b"] = json!({});
        new["properties"]["target"]["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
        assert_eq!(
            kinds(old.clone(), new.clone()),
            [(Kind::Stricter, "properties.target.oneOf".to_owned())]
        );
        let naming = new.clone();
        for schema in [&mut old, &mut new] {
            schema["properties"]["caller"] = json!({"$ref": "#/properties/target"});
        }
        assert!(kinds(old.clone(), new).is_empty());
        // The caller names it first in this change: only then is the target shared.
        assert_eq!(
            kinds(old, naming),
            [(Kind::Stricter, "properties.target.oneOf".to_owned())]
        );
    }

    #[test]
    fn a_schema_that_refers_to_itself_is_judged_with_what_stands_there() {
        let next =
            |beside: Value| props(json!({"a": {}, "next": {"$ref": "#", "properties": beside}}));
        let grown = |beside: Value| {
            let mut new = next(beside);
            new["properties"]["b"] = json!({});
            new["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
            new
        };
        let refused = [(Kind::Stricter, "oneOf".to_owned())];
        let (bare, naming) = (json!({"a": {}}), json!({"a": {}, "b": {}}));
        assert!(kinds(next(bare.clone()), grown(bare.clone())).is_empty());
        assert_eq!(kinds(next(naming.clone()), grown(naming.clone())), refused);
        // One that starts to name it in the same change.
        assert_eq!(kinds(next(bare), grown(naming)), refused);
    }

    #[test]
    fn an_existing_branch_shares_the_parents_fields() {
        let mut old = props(json!({"a": {}, "b": {}}));
        old["oneOf"] = json!([{"type": "object"}, {"type": "string"}]);
        let mut new = old.clone();
        new["oneOf"][0]["properties"] = json!({"b": {}});
        new["oneOf"][0]["oneOf"] = json!([{}, {"required": ["a", "b"]}]);
        assert_eq!(
            kinds(old, new),
            [(Kind::Stricter, "oneOf[0].oneOf".to_owned())]
        );
    }

    /// A list below a choice, as in `file.release.release.v1`, whose items gain `b` and an
    /// exclusion that requires it; `branch` is a branch of the outer choice. The items have
    /// a choice of their own before the change where `choice` gives one.
    fn below_a_choice(branch: &Value, choice: Option<Value>) -> [Value; 2] {
        let mut item = props(json!({"a": {}}));
        let mut grown = props(json!({"a": {}, "b": {}}));
        let exclusion = json!({"required": ["b"], "properties": {"b": {"maximum": 0}}});
        grown["oneOf"] = json!([{}, exclusion]);
        if let Some(choice) = choice {
            grown["oneOf"] = json!([choice, exclusion]);
            item["oneOf"] = json!([choice]);
        }
        [item, grown].map(|item| {
            let mut outer = props(json!({"kind": {}, "target": {"items": item}}));
            outer["oneOf"] = json!([{"required": ["kind"]}, branch]);
            props(json!({"release": {"items": outer}}))
        })
    }

    #[test]
    fn an_exclusion_for_a_new_field_passes_below_an_existing_choice() {
        for branch in [
            json!({"required": ["target"]}),
            json!({"properties": {"target": {"items": {"required": ["a"]}}}}),
            json!({"properties": {"target": {"items": {"default": {"b": 0}}}}}),
            // It names the field of another object.
            json!({"required": ["b"]}),
            json!({"properties": {"kind": {"required": ["b"]}}}),
        ] {
            let [old, new] = below_a_choice(&branch, None);
            let found = compare(&old, &new);
            assert!(found.refused.is_empty(), "{branch}: {found:?}");
            assert_eq!(
                found.added,
                ["properties.release.items.properties.target.items.properties.b"]
            );
            let [old, new] = below_a_choice(&branch, Some(json!({"required": ["a"]})));
            let found = kinds(old, new);
            assert!(
                found.iter().all(|(kind, _)| *kind == Kind::ClosedList),
                "{branch}: {found:?}"
            );
        }
    }

    #[test]
    fn an_exclusion_is_refused_where_an_outer_branch_can_name_the_field() {
        for item in [
            json!({"properties": {"b": {}}}),
            json!({"required": ["b"]}),
            json!({"const": {"a": 1, "b": 0}}),
            json!({"additionalProperties": {"minimum": 0}}),
            json!({"oneOf": [{"required": ["b"]}]}),
            // What it refers to is not known.
            json!({"$ref": "gone.json"}),
        ] {
            let branch = json!({"properties": {"target": {"items": item}}});
            for choice in [None, Some(json!({"required": ["a"]}))] {
                let [old, new] = below_a_choice(&branch, choice);
                let at = "properties.release.items.properties.target.items.oneOf";
                let found = kinds(old, new);
                assert!(
                    found.contains(&(Kind::Stricter, at.to_owned())),
                    "{branch}: {found:?}"
                );
            }
        }
    }

    #[test]
    fn an_appended_exclusion_is_judged_through_an_outer_branchs_reference() {
        let appended = |target: Value, referred: Value| {
            let [old, new] = [json!([{}]), json!([{}, {"required": ["b"]}])].map(|branches| {
                let mut inner = props(json!({"a": {}}));
                if branches.as_array().unwrap().len() > 1 {
                    inner["properties"]["b"] = json!({});
                }
                inner["oneOf"] = branches;
                let mut root = props(json!({"target": inner, "referred": referred}));
                root["oneOf"] = json!([{"properties": {"target": target}}]);
                root
            });
            kinds(old, new)
        };
        let refused = [(Kind::Stricter, "properties.target.oneOf".to_owned())];
        let here = json!({"$ref": "#/properties/referred"});
        let nested = json!({"oneOf": [here]});
        for target in [here, nested] {
            assert_eq!(appended(target.clone(), json!({})), []);
            assert_eq!(appended(target, json!({"properties": {"b": {}}})), refused);
        }
        // Nothing tells what it refers to.
        let gone = json!({"$ref": "gone.json"});
        assert_eq!(appended(gone, json!({})), refused);
    }

    #[test]
    fn an_exclusion_below_a_choice_needs_the_tree_to_be_known() {
        let [old, new] = below_a_choice(&json!({"required": ["target"]}), None);
        let found = compare_in_context(&old, &new, true, None);
        assert_eq!(found.refused.len(), 1, "{found:?}");
    }

    #[test]
    fn nested_branches_require_an_object_and_record_no_exclusion_properties() {
        let mut old = props(json!({"a": {}}));
        let mut new = props(json!({"a": {}, "b": {}}));
        new["oneOf"] = json!([
            {"oneOf": [{"required": ["b"], "properties": {"a": {"const": 1}}}]},
            {}
        ]);
        let found = compare(&old, &new);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(found.added, ["properties.b"]);

        // Without the object type, a scalar would match both branches.
        old.as_object_mut().unwrap().remove("type");
        new.as_object_mut().unwrap().remove("type");
        assert_eq!(kinds(old, new), [(Kind::Stricter, "oneOf".to_owned())]);
    }

    #[test]
    fn exclusion_branches_record_nothing_but_a_new_top_level_property_does() {
        let old = props(json!({"a": {}, "opt": {}}));
        let mut new = props(json!({"a": {}, "opt": {}, "b": {}}));
        new["oneOf"] = json!([
            {},
            {"required": ["b", "opt"], "properties": {"opt": {"minimum": 1}}},
            {"required": ["b", "a"], "properties": {"a": {}}},
        ]);
        let found = compare(&old, &new);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(found.added, ["properties.b"]);
    }

    #[test]
    fn a_closed_list_takes_no_new_value() {
        for (old, new, at) in [
            (json!({"enum": ["a"]}), json!({"enum": ["b", "a"]}), "enum"),
            (json!({"enum": ["a"]}), json!({"type": "string"}), "enum"),
            (
                json!({"enum": ["a"]}),
                json!({"type": "string", "pattern": "^[a-z]+$"}),
                "enum",
            ),
            (json!({"const": "a"}), json!({}), "const"),
            (json!({"const": "a"}), json!({"enum": ["a", "b"]}), "const"),
            (
                json!({"oneOf": [{"const": 1}]}),
                json!({"oneOf": [{"const": 1}, {"const": 2}]}),
                "oneOf",
            ),
            (
                json!({"items": {"enum": ["a"]}}),
                json!({"items": {"enum": ["a", "b"]}}),
                "items.enum",
            ),
            // A name that a map took with a value of its list.
            (
                json!({"additionalProperties": {"enum": ["a"]}}),
                json!({"additionalProperties": {"enum": ["a"]},
                    "properties": {"n": {"enum": ["a", "b"]}}}),
                "properties.n.enum",
            ),
        ] {
            assert_eq!(grown(&old, &new), [at], "{old} -> {new}");
        }
        for (old, new) in [
            // One value, however it is written, and the same values in another order.
            (json!({"enum": [1, 2]}), json!({"enum": [2.0, 1]})),
            (json!({"enum": ["a", "b"]}), json!({"enum": ["a"]})),
            (json!({"enum": ["a", "b"]}), json!({"const": "a"})),
            // Told as stricter.
            (json!({"const": "a"}), json!({"const": "b"})),
            // A new property may have a list.
            (props(json!({})), props(json!({"n": {"enum": ["a"]}}))),
        ] {
            assert!(grown(&old, &new).is_empty(), "{old} -> {new}");
        }
    }

    /// `envelope.v1` grew so with `host`: its first branch matches every envelope.
    #[test]
    fn a_branch_that_only_rules_out_may_be_appended() {
        let mut old = props(json!({"kind": {}, "a": {}}));
        old["oneOf"] = json!([{"description": "Every one."}, {"required": ["a"]}]);
        let mut new = old.clone();
        new["properties"]["host"] = json!({});
        let rule = json!({"required": ["host"], "properties": {"kind": {"pattern": "^evt"}}});
        new["oneOf"].as_array_mut().unwrap().push(rule);
        let found = compare(&old, &new);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(found.added, ["properties.host"]);
        // One that rules out what the old schema took is stricter.
        new["oneOf"][2] = json!({"required": ["kind"]});
        assert_eq!(kinds(old, new), [(Kind::Stricter, "oneOf".to_owned())]);
    }

    #[test]
    fn an_open_list_is_found_with_its_known_values() {
        let text = "Why. Open list: `a`, `b-c`; a reader takes any other as \"other\". `d` too.";
        let open = json!({"type": "string", "pattern": "^[a-z-]+$", "description": text});
        let list = |at: &str| OpenList {
            at: at.into(),
            known: vec!["a".into(), "b-c".into()],
            wrong: None,
        };
        assert_eq!(open_lists(&open), [list("")]);
        let mut all = props(json!({"n": open}));
        all["additionalProperties"] = json!({"items": open});
        all["oneOf"] = json!([{}, props(json!({"m": open}))]);
        assert_eq!(
            open_lists(&all),
            [
                list("properties.n"),
                list("additionalProperties.items"),
                list("oneOf[1].properties.m")
            ]
        );
        assert!(open_lists(&props(json!({"n": {"description": "No list."}}))).is_empty());
        for (word, value) in [
            ("enum", json!(["a"])),
            ("const", json!("a")),
            ("type", json!("integer")),
            ("pattern", Value::Null),
            ("description", json!("Open list: `a`, `b`.")),
            (
                "description",
                json!("Open list: a; a reader takes any other as \"other\"."),
            ),
        ] {
            let mut bad = with(open.clone(), word, value);
            bad.as_object_mut().unwrap().retain(|_, v| !v.is_null());
            assert!(open_lists(&bad)[0].wrong.is_some(), "{bad}");
        }
    }

    fn with(mut schema: Value, word: &str, value: Value) -> Value {
        schema[word] = value;
        schema
    }

    /// `old` with `oneOf` as `before` and then as `after`: whether an old value can match
    /// twice. That a list grew is told apart from it.
    fn second_match(old: &Value, before: Value, after: Value) -> bool {
        let mut found = kinds(
            with(old.clone(), "oneOf", before),
            with(old.clone(), "oneOf", after),
        );
        found.retain(|(kind, _)| *kind != Kind::ClosedList);
        assert!(
            found.iter().all(|f| *f == (Kind::Stricter, "oneOf".into())),
            "{found:?}"
        );
        !found.is_empty()
    }

    #[test]
    fn an_appended_branch_that_an_old_value_can_match_is_a_second_match() {
        let ab = props(json!({"a": {}, "b": {}}));
        let k = |values: Value| json!({"required": ["k"], "properties": {"k": {"enum": values}}});
        for (old, before, after) in [
            (
                &ab,
                json!([{"required": ["a"]}]),
                json!([{"required": ["a"]}, {"required": ["b"]}]),
            ),
            (&json!({}), json!([{}]), json!([{}, {}])),
            // The value that both name, and a number that is written in two ways.
            (
                &props(json!({"k": {}})),
                json!([k(json!(["x", "y"]))]),
                json!([k(json!(["x", "y"])), k(json!(["y", "z"]))]),
            ),
            (
                &json!({}),
                json!([{"const": 1}]),
                json!([{"const": 1}, {"const": 1.0}]),
            ),
            (
                &json!({}),
                json!([{"type": "integer"}]),
                json!([{"type": "integer"}, {"type": "number"}]),
            ),
            // The discriminator need not be there.
            (
                &props(json!({"k": {}})),
                json!([{"properties": {"k": {"const": "x"}}}]),
                json!([{"properties": {"k": {"const": "x"}}}, {"properties": {"k": {"const": "y"}}}]),
            ),
            // A value that is no object has no property to miss.
            (
                &json!({"properties": {"k": {}}}),
                json!([k(json!(["x"]))]),
                json!([k(json!(["x"])), k(json!(["y"]))]),
            ),
            // A new property that is not declared.
            (
                &ab,
                json!([{"required": ["a"]}]),
                json!([{"required": ["a"]}, {"required": ["c"]}]),
            ),
        ] {
            assert!(second_match(old, before, after.clone()), "{after}");
        }
    }

    #[test]
    fn a_branch_that_accepts_more_is_judged_against_the_others() {
        let old = props(json!({"k": {"type": "string"}}));
        let k = |values: Value| json!({"required": ["k"], "properties": {"k": {"enum": values}}});
        let before = json!([k(json!(["x"])), k(json!(["y"]))]);
        for (first, refused) in [
            (k(json!(["x", "y"])), true),
            (k(json!(["x", "z"])), false),
            (json!({"properties": {"k": {"enum": ["x"]}}}), false),
            (json!({"required": ["k"], "properties": {"k": {}}}), true),
        ] {
            let after = json!([first, k(json!(["y"]))]);
            assert_eq!(
                second_match(&old, before.clone(), after),
                refused,
                "{first}"
            );
        }
        // Branches that overlapped before and accept no more are as they were.
        let before = json!([{"required": ["k"]}, {"properties": {"k": {"maxLength": 3}}}]);
        let after = json!([
            {"required": ["k"], "description": "told", "default": {"k": "x"}},
            {"properties": {"k": {"maxLength": 3}, "new": {}}}
        ]);
        assert!(!second_match(&old, before, after));
    }

    #[test]
    fn an_appended_branch_that_no_old_value_matches_is_no_second_match() {
        let k = |value: &str| json!({"required": ["k"], "properties": {"k": {"const": value}}});
        let body = |kind: &str| json!({"properties": {"body": k(kind)}});
        let mut nested = props(json!({"body": props(json!({"k": {}}))}));
        nested["required"] = json!(["body"]);
        for (old, before, after) in [
            (props(json!({"k": {}})), k("x"), k("y")),
            (
                json!({}),
                json!({"type": "string"}),
                json!({"type": "object"}),
            ),
            (json!({}), json!({"const": "x"}), json!({"type": "null"})),
            (nested, body("x"), body("y")),
            (
                props(json!({"k": {}})),
                k("x"),
                json!({"oneOf": [k("y"), k("z")]}),
            ),
        ] {
            let both = json!([before, after]);
            assert!(!second_match(&old, json!([before]), both.clone()), "{both}");
        }
    }

    /// `doc.state.task.v1` grew so before hgl-ai#4095: a value that joins an `enum` gets a
    /// branch of its own. No old value matches twice, and an old reader refuses the new one.
    #[test]
    fn a_branch_for_a_value_that_joins_an_enum_is_no_second_match() {
        let state = |values: Value, branches: Value| {
            let mut state = props(json!({"name": {}, "for": {"enum": values}}));
            state["required"] = json!(["name"]);
            state["oneOf"] = branches;
            state
        };
        let waits = json!({"required": ["for"], "properties": {"name": {"const": "WAITING"}}});
        let turn = with(
            waits.clone(),
            "properties",
            json!({"for": {"const": "turn"}}),
        );
        let old = state(json!(["room"]), json!([waits]));
        let new = state(json!(["room", "turn"]), json!([waits, turn]));
        let closed = |at: &str| (Kind::ClosedList, at.to_owned());
        assert_eq!(
            kinds(old, new.clone()),
            [closed("oneOf"), closed("properties.for.enum")]
        );
        let old = state(json!(["room", "turn"]), json!([waits]));
        assert_eq!(
            kinds(old, new),
            [(Kind::Stricter, "oneOf".to_owned()), closed("oneOf")]
        );
    }

    /// `cmd.bridge.relay.v2` tells its requests apart by the property that each one has.
    #[test]
    fn a_branch_that_requires_an_unknown_property_is_no_second_match() {
        let twice = |found: Comparison| -> Vec<String> {
            let refused = found.refused.into_iter();
            refused
                .filter(|c| c.kind != Kind::ClosedList)
                .map(|c| c.at)
                .collect()
        };
        let old = json!({
            "type": "object",
            "required": ["request"],
            "properties": {"request": {
                "type": "object",
                "properties": {"draft": {}},
                "oneOf": [{"required": ["draft"]}]
            }},
            "oneOf": [{"properties": {"request": {"required": ["draft"]}}}]
        });
        let mut new = old.clone();
        new["properties"]["request"]["properties"]["send"] = json!({});
        new["properties"]["request"]["oneOf"] =
            json!([{"required": ["draft"]}, {"required": ["send"]}]);
        new["oneOf"] = json!([
            {"properties": {"request": {"required": ["draft"]}}},
            {"properties": {"request": {"required": ["send"]}}}
        ]);
        assert!(twice(compare(&old, &new)).is_empty());
        assert_eq!(grown(&old, &new), ["oneOf", "properties.request.oneOf"]);
        // A branch of the message's choice speaks of `request` too.
        let mut pair = [old.clone(), new.clone()];
        for schema in &mut pair {
            schema["oneOf"][0]["properties"]["request"]["properties"] = json!({"send": {}});
        }
        assert_eq!(twice(compare(&pair[0], &pair[1])).len(), 2);
        // Where the old schema can know `send`, both of its choices are refused.
        for known in [
            json!({"required": ["send"]}),
            json!({"additionalProperties": {}}),
            json!({"$ref": "other.schema.json"}),
            json!({"const": {"draft": 1, "send": 1}}),
            json!({"enum": [{"send": 1}]}),
        ] {
            let mut pair = [old.clone(), new.clone()];
            for schema in &mut pair {
                let request = schema["properties"]["request"].as_object_mut().unwrap();
                request.extend(known.as_object().unwrap().clone());
            }
            let [old, new] = pair;
            let found = kinds(old, new);
            assert!(
                found.contains(&(Kind::Stricter, "oneOf".into()))
                    && found.contains(&(Kind::Stricter, "properties.request.oneOf".into())),
                "{known}: {found:?}"
            );
        }
        // A caller of a shared target can know it too.
        let request = |schema: &Value| schema["properties"]["request"].clone();
        for (shared, n) in [(false, 0), (true, 1)] {
            let found = compare_in_context(&request(&old), &request(&new), shared, None);
            assert_eq!(twice(found).len(), n, "{shared}");
        }
    }

    #[test]
    fn a_reference_that_is_dropped_is_found_where_it_was() {
        let old = props(json!({"a": {"$ref": "x.json"}}));
        let new = props(json!({"a": {"type": "string"}}));
        let found = kinds(old, new);
        assert!(
            found.contains(&(Kind::Stricter, "properties.a.$ref".to_owned())),
            "{found:?}"
        );
    }

    #[test]
    fn what_is_added_is_listed_by_its_path() {
        let old = props(json!({"a": {"type": "object"}}));
        let new = props(json!({"a": props(json!({"x": {}})), "b": {}}));
        let found = compare(&old, &new);
        assert!(found.refused.is_empty(), "{found:?}");
        assert_eq!(found.added, ["properties.a.properties.x", "properties.b"]);
    }

    #[test]
    fn a_property_of_a_map_takes_what_the_map_took() {
        let map = json!({"type": "object", "additionalProperties": {"type": "string"}});
        for (value, refused) in [
            (json!({"type": "integer"}), vec!["properties.n.type"]),
            (
                json!({"type": "string", "maxLength": 3}),
                vec!["properties.n.maxLength"],
            ),
            (json!({"type": "string", "description": "n"}), vec![]),
            (json!({"type": "string", "default": "x"}), vec![]),
        ] {
            let found = compare(&map, &with(map.clone(), "properties", json!({"n": value})));
            let at: Vec<&str> = found.refused.iter().map(|c| c.at.as_str()).collect();
            assert_eq!(at, refused, "{value}");
            assert!(found.refused.iter().all(|c| c.kind == Kind::Stricter));
            assert_eq!(found.added, ["properties.n"], "{value}");
        }
        // The name alone is added, not what it holds.
        let map = with(map, "additionalProperties", props(json!({"a": {}})));
        let n = json!({"n": props(json!({"a": {}, "b": {}}))});
        let found = compare(&map, &with(map.clone(), "properties", n));
        assert_eq!(found.added, ["properties.n"]);
        assert!(found.refused.is_empty(), "{found:?}");
    }

    #[test]
    fn an_example_carries_a_property_at_its_path_only() {
        let v = json!({"a": [{"b": {"note": 1}}], "env": {"id": "x"}});
        assert!(carries_at(
            &v,
            "properties.a.items.properties.b.properties.note"
        ));
        assert!(!carries_at(&v, "properties.note"));
        assert!(!carries_at(&v, "properties.b.properties.note"));
        // A key of the envelope is no mask for a new field of the body.
        let message = json!({"env": {"id": "x", "kind": "k"}, "body": {"n": 1}});
        assert!(carries_at(&message, "properties.n"));
        assert!(!carries_at(&message, "properties.id"));
        assert!(!carries_at(&message, "properties.env"));
        // A map's values, and a branch of oneOf, stand for the same place.
        let map = json!({"m": {"k": {"x": 1}}});
        assert!(carries_at(
            &map,
            "properties.m.additionalProperties.properties.x"
        ));
        assert!(carries_at(
            &map,
            "properties.m.oneOf[0].additionalProperties.properties.x"
        ));
    }

    #[test]
    fn state_level_parses_valid_and_rejects_malformed_declarations() {
        for absent in [json!({}), json!({"description": "A plain contract."})] {
            assert_eq!(state_level(&absent), StateLevel::Absent, "{absent}");
        }
        for task in [
            "Level: the task's.",
            "doc.state.task: row. Level: the task's.",
            "doc.state.task: row. Level: the task's",
            "doc.forge.risk: row. Level: the task's.\n\nWriting.",
            "evt.tester.run: row. Level: the task's, where it names a task.",
            "doc.bridge.seat: row. Level: the task's (page 2, the two levels of state).",
            "doc.bridge.seat: row. Level: the task's (note (nested)); more.",
        ] {
            let schema = json!({"description": task});
            assert_eq!(
                state_level(&schema),
                StateLevel::Valid(Level::Task),
                "{task}"
            );
        }
        for model in [
            "Level: the model's.",
            "doc.bridge.bundle: row. Level: the model's, for `session`; task by ref.",
            "cmd.seat.run: row. Level: the model's (the session it continues).",
        ] {
            let schema = json!({"description": model});
            assert_eq!(
                state_level(&schema),
                StateLevel::Valid(Level::Model),
                "{model}"
            );
        }
        for bad in [
            "Level: task.",
            "Level: model.",
            "Level: the fleet's.",
            "Level: ",
            "Level:the task's.",
            "Level: the task's or the model's.",
            "Level: the task's,",
            "Level: the task's. Level: the model's.",
            "Row. (Level: unknown.)",
            "Level: the task's. (Level: unknown.)",
            "Mentions `Level:` in prose.",
            "Level: the model's (",
            "Level: the model's ()",
            "Level: the model's (   )",
            "Level: the model's (unclosed",
            "Level: the model's (note)extra",
            "Level: the model's (session),",
            "Level: the model's (session).extra",
            "Level: the model's (session) extra",
        ] {
            let schema = json!({"description": bad});
            assert!(
                matches!(state_level(&schema), StateLevel::Invalid(_)),
                "{bad}"
            );
        }
    }

    #[test]
    fn requires_level_identifies_task_and_worker_state_contracts() {
        let task_doc = json!({"description": "Task row. Level: the task's."});
        let seat_run = json!({
            "description": "Run turn. Level: the model's.",
            "properties": {"result": {"properties": {"session_id": {"type": "string"}}}}
        });
        let seat_parts = json!({"properties": {"name": {"type": "string"}}});
        let usage_cost = json!({
            "description": "Cost. Level: the task's.",
            "properties": {
                "workers": {
                    "items": {
                        "properties": {
                            "worker": {"properties": {"kind": {"const": "worker"}}}
                        }
                    }
                }
            }
        });
        let envelope = json!({"properties": {"seat": {"type": "string"}}});
        let schemas = BTreeMap::from([
            ("contracts/state/doc.state.task.v3.schema.json", &task_doc),
            ("contracts/seat/cmd.seat.run.v1.schema.json", &seat_run),
            ("contracts/bridge/seat-parts.v1.schema.json", &seat_parts),
            ("contracts/usage/evt.usage.cost.v1.schema.json", &usage_cost),
            ("contracts/common/envelope.v1.schema.json", &envelope),
        ]);
        for (path, schema) in [
            ("contracts/roles/handoff.v2.schema.json", json!({})),
            (
                "contracts/roles/file.roles.checkpoint.v1.schema.json",
                json!({"$ref": "./handoff.v1.schema.json"}),
            ),
            ("contracts/tree/cmd.tree.prune.v1.schema.json", json!({})),
            (
                "contracts/seat/cmd.seat.export.v2.schema.json",
                json!({"properties": {"request": {"properties": {"binding": {}}}}}),
            ),
            (
                "contracts/seat/cmd.seat.resume.v1.schema.json",
                json!({"$ref": "./cmd.seat.run.v1.schema.json"}),
            ),
            (
                "contracts/seat/cmd.seat.resume.v1.schema.json",
                json!({"$ref": "./cmd.seat.run.v1.schema.json#/properties/result/properties/session_id"}),
            ),
            (
                "contracts/seat/cmd.seat.run.v2.schema.json",
                json!({"oneOf": [{"$ref": "../bridge/seat-parts.v1.schema.json"}]}),
            ),
            (
                "contracts/demo/doc.demo.task.v1.schema.json",
                json!({"type": "object"}),
            ),
            (
                "contracts/state/doc.state.snapshot.v1.schema.json",
                json!({"$ref": "./doc.state.task.v3.schema.json"}),
            ),
            (
                "contracts/bridge/doc.bridge.checkpoint.v1.schema.json",
                json!({"properties": {"record": {"$ref": "../roles/handoff.v1.schema.json"}}}),
            ),
            (
                "contracts/bridge/doc.bridge.checkpoint.v1.schema.json",
                json!({"oneOf": [{"properties": {"session": {"type": "string"}}}]}),
            ),
            (
                "contracts/demo/doc.demo.note.v1.schema.json",
                json!({"properties": {"seat": {"type": "string"}}}),
            ),
            (
                "contracts/demo/doc.demo.state.v1.schema.json",
                json!({"required": ["repo", "issue"]}),
            ),
            (
                "contracts/usage/evt.usage.snapshot.v1.schema.json",
                json!({"required": ["cost", "task", "workers"], "properties": {"task": {}}}),
            ),
        ] {
            assert!(requires_level(path, &schema, &schemas), "{path}");
        }
        for (path, schema) in [
            (
                "contracts/demo/evt.demo.done.v1.schema.json",
                json!({"properties": {"id": {"type": "string"}}}),
            ),
            (
                "contracts/demo/evt.demo.control.v1.schema.json",
                json!({"properties": {"control": {"$ref": "../bridge/seat-parts.v1.schema.json#/properties/name"}}}),
            ),
            (
                "contracts/demo/evt.demo.kind.v1.schema.json",
                json!({"properties": {"label": {"$ref": "../usage/evt.usage.cost.v1.schema.json#/properties/workers/items/properties/worker/properties/kind"}}}),
            ),
            (
                "contracts/demo/doc.demo.host.v1.schema.json",
                json!({"required": ["host"], "properties": {"host": {"type": "string"}}}),
            ),
            (
                "contracts/rules/doc.rules.v3.schema.json",
                json!({"properties": {"seat": {"type": "object"}}}),
            ),
            (
                "contracts/seat/cmd.seat.describe.v2.schema.json",
                json!({"properties": {"args": {"type": "array"}, "exit": {"type": "integer"}}}),
            ),
            (
                "contracts/demo/doc.demo.release.v1.schema.json",
                json!({"required": ["repo"], "properties": {"repo": {}, "issue": {}}}),
            ),
            (
                "contracts/demo/evt.demo.wrapped.v1.schema.json",
                json!({"properties": {"env": {"$ref": "../common/envelope.v1.schema.json"}}}),
            ),
        ] {
            assert!(!requires_level(path, &schema, &schemas), "{path}");
        }
    }
}
