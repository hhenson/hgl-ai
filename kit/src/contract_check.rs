//! Checks a value against the contracts that a program was built with, in the restricted
//! schema words of `contracts/README.md`. It answers yes or no, never with the rejected
//! body. `testing::schema` gives reasons and reads a tree; both use [`compare`] and [`same`].

use std::cmp::Ordering;
use std::collections::HashMap;

use regex::Regex;
use serde_json::Value;

/// How many `$ref`s a check follows from one into the next, as in `testing::schema`.
pub const MAX_DEPTH: usize = 64;

/// The keywords that hold a schema, and those that hold several by name or index. All else
/// in a schema is data, such as what a `const` or an `enum` gives.
const HOLDS_ONE: [&str; 8] = [
    "items",
    "additionalProperties",
    "not",
    "if",
    "then",
    "else",
    "contains",
    "propertyNames",
];
const HOLDS_SEVERAL: [&str; 8] = [
    "properties",
    "$defs",
    "definitions",
    "patternProperties",
    "anyOf",
    "oneOf",
    "allOf",
    "prefixItems",
];

/// The schemas that a program was built with, by contract ID, and their patterns. A unit
/// keeps one in a `LazyLock`.
pub struct ContractCheck {
    files: Value,
    patterns: HashMap<String, Regex>,
}

impl ContractCheck {
    /// `files` is an object: each schema under its contract's ID, as `doc.rules.v2`. An
    /// error is that of a pattern that does not compile.
    pub fn new(files: Value) -> Result<Self, regex::Error> {
        let mut patterns = HashMap::new();
        for schema in files.as_object().into_iter().flat_map(|m| m.values()) {
            collect(schema, &mut patterns)?;
        }
        Ok(Self { files, patterns })
    }

    /// The whole schema of a contract.
    pub fn schema(&self, id: &str) -> Option<&Value> {
        self.files.get(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        let files = self.files.as_object();
        files.into_iter().flat_map(|m| m.keys().map(String::as_str))
    }

    /// Whether `value` holds against the contract `id`. Nothing holds against one that is
    /// not built in.
    pub fn accepts(&self, id: &str, value: &Value) -> bool {
        self.schema(id).is_some_and(|s| self.check(s, s, value, 0))
    }

    /// Whether a part of a body holds, by its `place` in the schema of `id`: a `$ref` as
    /// that schema would write it, such as `#/properties/rows/items`.
    pub fn accepts_at(&self, id: &str, place: &str, value: &Value) -> bool {
        self.schema(id)
            .and_then(|root| self.resolve(root, place))
            .is_some_and(|(root, target)| self.check(root, target, value, 0))
    }

    /// What the `$ref` `r` in the document `root` names: the document that encloses it, for
    /// further references, and the schema.
    pub fn resolve<'a>(&'a self, root: &'a Value, r: &str) -> Option<(&'a Value, &'a Value)> {
        let (file, pointer) = r.split_once('#').unwrap_or((r, ""));
        let root = if file.is_empty() {
            root
        } else {
            self.schema(file.rsplit('/').next()?.strip_suffix(".schema.json")?)?
        };
        Some((root, schema_at(root, pointer)?))
    }

    /// Whether `v` holds against the schema `s` of the document `root`, after `depth`
    /// references: 0 but in a walk that follows them itself. A pattern that is in no schema
    /// of this program matches nothing.
    // new-copy: exception: hgl-ai#7260 has each unit drop its own copy in a separate change.
    pub fn check(&self, root: &Value, s: &Value, v: &Value, depth: usize) -> bool {
        if depth > MAX_DEPTH || s.as_bool() == Some(false) {
            return false;
        }
        if let Some(r) = s["$ref"].as_str()
            && !self
                .resolve(root, r)
                .is_some_and(|(doc, target)| self.check(doc, target, v, depth + 1))
        {
            return false;
        }
        if let Some(t) = s.get("type")
            && !of_type(t, v)
            && !t
                .as_array()
                .is_some_and(|a| a.iter().any(|t| of_type(t, v)))
        {
            return false;
        }
        if s.get("const").is_some_and(|c| !same(c, v))
            || s["enum"]
                .as_array()
                .is_some_and(|e| !e.iter().any(|x| same(x, v)))
        {
            return false;
        }
        let ok = match v {
            Value::Object(m) => {
                s["required"].as_array().is_none_or(|a| {
                    a.iter()
                        .all(|k| k.as_str().is_some_and(|k| m.contains_key(k)))
                }) && m.iter().all(|(k, x)| {
                    s["properties"]
                        .get(k)
                        .or_else(|| s.get("additionalProperties"))
                        .is_none_or(|field| self.check(root, field, x, depth))
                })
            }
            Value::Array(a) => s
                .get("items")
                .is_none_or(|item| a.iter().all(|x| self.check(root, item, x, depth))),
            Value::String(text) => {
                s["pattern"]
                    .as_str()
                    .is_none_or(|p| self.patterns.get(p).is_some_and(|re| re.is_match(text)))
                    && s["maxLength"]
                        .as_u64()
                        .is_none_or(|n| text.chars().count() as u64 <= n)
                    && s["minLength"]
                        .as_u64()
                        .is_none_or(|n| text.chars().count() as u64 >= n)
            }
            Value::Number(_) => {
                compare(v, &s["minimum"]) != Some(Ordering::Less)
                    && compare(v, &s["maximum"]) != Some(Ordering::Greater)
            }
            _ => true,
        };
        ok && s["oneOf"].as_array().is_none_or(|a| {
            a.iter()
                .filter(|sub| self.check(root, sub, v, depth))
                .take(2)
                .count()
                == 1
        })
    }
}

/// The `pattern` of the schema `s` and of each schema in it that `schema_at` can name,
/// compiled once.
fn collect(s: &Value, out: &mut HashMap<String, Regex>) -> Result<(), regex::Error> {
    let Some(map) = s.as_object() else {
        return Ok(());
    };
    for (word, held) in map {
        match (word.as_str(), held) {
            ("pattern", Value::String(p)) => {
                if !out.contains_key(p) {
                    out.insert(p.clone(), Regex::new(p)?);
                }
            }
            (one, _) if HOLDS_ONE.contains(&one) => collect(held, out)?,
            (several, Value::Object(all)) if HOLDS_SEVERAL.contains(&several) => {
                all.values().try_for_each(|sub| collect(sub, out))?;
            }
            (several, Value::Array(all)) if HOLDS_SEVERAL.contains(&several) => {
                all.iter().try_for_each(|sub| collect(sub, out))?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// `1.0` is no `integer` here, though `testing::schema` takes it for one.
// new-copy: exception: hgl-ai#7260 has each unit drop its own copy in a separate change.
fn of_type(t: &Value, v: &Value) -> bool {
    match t.as_str() {
        Some("object") => v.is_object(),
        Some("array") => v.is_array(),
        Some("integer") => v.is_u64() || v.is_i64(),
        Some("number") => v.is_number(),
        Some("boolean") => v.is_boolean(),
        Some("string") => v.is_string(),
        Some("null") => v.is_null(),
        _ => false,
    }
}

/// The schema that `pointer` names in `whole`: each step a keyword that holds a schema,
/// or a name or an index under one that holds several; and there an object or a boolean.
pub(crate) fn schema_at<'a>(whole: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut steps = pointer.split('/').skip(1);
    while let Some(step) = steps.next() {
        if HOLDS_SEVERAL.contains(&step) {
            steps.next()?;
        } else if !HOLDS_ONE.contains(&step) {
            return None;
        }
    }
    whole
        .pointer(pointer)
        .filter(|n| n.is_object() || n.is_boolean())
}

/// Two JSON numbers in order, exactly: an integer against a float too.
pub(crate) fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    use Ordering::{Equal, Greater, Less};
    let int = |v: &Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    // An integer against a float, by the float's floor, which is exact in i128.
    let against = |x: i128, f: f64| match f {
        f if f.is_nan() => None,
        f if f >= 2f64.powi(126) => Some(Less),
        f if f < -(2f64.powi(126)) => Some(Greater),
        f => match x.cmp(&(f.floor() as i128)) {
            Equal if f > f.floor() => Some(Less),
            o => Some(o),
        },
    };
    match (int(a), int(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        (Some(x), None) => against(x, b.as_f64()?),
        (None, Some(y)) => against(y, a.as_f64()?).map(Ordering::reverse),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// JSON equality, with numbers equal by value: `1` is `1.0`.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => compare(a, b) == Some(Ordering::Equal),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, a)| y.get(k).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::LazyLock;

    use serde_json::json;

    use super::*;
    use crate::testing::data;
    use crate::testing::player::{Contracts, is_whole};

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// Every contract of the tree, as a unit has those that it was built with.
    static ALL: LazyLock<ContractCheck> = LazyLock::new(|| {
        let tree = Contracts::open(&[data::contracts()]).unwrap();
        let files = tree.ids().map(|id| (id, read(tree.schema(id).unwrap())));
        ContractCheck::new(Value::from_iter(files)).unwrap()
    });

    fn holds(schema: &Value, v: &Value) -> bool {
        ALL.check(schema, schema, v, 0)
    }

    /// On each example, `ok` or `bad`, the answer is the one of `testing::schema`.
    #[test]
    fn every_example_is_taken_or_refused_as_the_test_checker_does() {
        let mut tree = Contracts::open(&[data::contracts()]).unwrap();
        let ids: Vec<String> = tree.ids().map(str::to_owned).collect();
        assert!(ALL.ids().eq(ids.iter().map(String::as_str)));
        let (mut taken, mut refused) = (0, 0);
        for id in &ids {
            let (ok, bad) = tree.examples(id).unwrap();
            for example in ok.iter().chain(&bad) {
                let whole = &example.value;
                // Of a whole message the schema is that of its body.
                let v = is_whole(whole).map_or(whole, |(_, body)| body);
                let reasons = tree.check_value(id, v);
                let accepted = ALL.accepts(id, v);
                let file = example.file.display();
                assert_eq!(accepted, reasons.is_empty(), "{file}: {reasons:?}");
                *(if accepted { &mut taken } else { &mut refused }) += 1;
            }
        }
        assert!(taken > 0 && refused > 0, "{taken} taken, {refused} refused");
    }

    #[test]
    fn seat_parts_resolves_in_the_envelope_inside_an_aside() {
        let example = "state/doc.state.unit.v1.examples/ok/one-aside.json";
        let mut doc = read(&data::contracts().join(example));
        let env = &mut doc["aside"][0]["message"]["env"];
        env["role"] = json!("implementor");
        env["seat_parts"] = json!({"kind":"worker", "repo":"r", "issue":1, "role":"impl"});
        assert!(ALL.accepts("doc.state.unit.v1", &doc));
        doc["aside"][0]["message"]["env"]["seat_parts"]["issue"] = json!(0);
        assert!(!ALL.accepts("doc.state.unit.v1", &doc));
    }

    #[test]
    fn references_follow_fragments_and_reject_missing_or_cyclic_targets() {
        let topic = json!({"kind":"topic", "repo":"r", "issue":1, "name":"build"});
        for r in [
            "../bridge/seat-parts.v1.schema.json",
            "../common/envelope.v1.schema.json#/properties/seat_parts",
        ] {
            let schema = json!({ "$ref": r });
            assert!(holds(&schema, &topic), "{r}");
            assert!(!holds(&schema, &json!({"kind":"topic"})), "{r}");
        }
        for r in [
            "#",
            "#/missing",
            "#/properties",
            "../bridge/missing.v1.schema.json",
            "../bridge/seat-parts.v1.json",
        ] {
            let schema = json!({ "$ref": r, "properties": { "role": { "type": "string" } } });
            assert!(!holds(&schema, &topic), "{r}");
            assert!(!holds(&schema, &json!(1)), "{r}");
        }
    }

    #[test]
    fn a_part_is_checked_by_its_place() {
        let check = ContractCheck::new(json!({
            "a.v1": { "properties": {
                "n": { "type": "integer" },
                "word": { "$ref": "#/$defs/word" }
            }, "$defs": { "word": { "pattern": "^[a-z]+$" } } },
            "b.v1": { "$ref": "a.v1.schema.json" }
        }))
        .unwrap();
        assert!(check.accepts_at("a.v1", "#/properties/word", &json!("x")));
        assert!(!check.accepts_at("a.v1", "#/properties/word", &json!("X")));
        // The place may be in another contract, whose own references stay its own.
        let word = "../u/a.v1.schema.json#/properties/word";
        assert!(check.accepts_at("b.v1", word, &json!("x")));
        assert!(!check.accepts_at("b.v1", word, &json!("X")));
        assert!(!check.accepts_at("a.v1", "#/properties", &json!("x")));
        assert!(!check.accepts_at("c.v1", word, &json!("x")));
        assert!(!check.accepts("c.v1", &json!({})));
        // An integer is written as one.
        assert!(check.accepts("b.v1", &json!({ "n": 1 })));
        assert!(!check.accepts("b.v1", &json!({ "n": 1.0 })));
    }

    /// What a `const` or an `enum` gives is data, also a field of it that is named `pattern`.
    #[test]
    fn only_the_pattern_of_a_schema_is_compiled() {
        let data = json!({ "pattern": "[" });
        let check = ContractCheck::new(json!({
            "a.v1": { "const": data },
            "b.v1": { "enum": [data, { "items": data }] },
            // A property may have the name of a word.
            "c.v1": { "properties": { "pattern": { "pattern": "^x$" }, "const": { "const": data } } }
        }))
        .unwrap();
        assert!(check.accepts("a.v1", &data));
        assert!(!check.accepts("a.v1", &json!({ "pattern": "]" })));
        assert!(check.accepts("b.v1", &data));
        assert!(check.accepts("c.v1", &json!({ "pattern": "x", "const": data })));
        assert!(!check.accepts("c.v1", &json!({ "pattern": "y" })));
    }

    /// Wherever a `$ref` can lead, the pattern there is known.
    #[test]
    fn a_pattern_is_compiled_at_each_place_that_a_reference_can_name() {
        let word = json!({ "pattern": "^x$" });
        let bad = json!({ "pattern": "[" });
        let one = HOLDS_ONE.iter().map(|key| (*key, None));
        let several = HOLDS_SEVERAL.iter().map(|key| (*key, Some("0")));
        for (key, under) in one.chain(several) {
            let list = matches!(key, "anyOf" | "oneOf" | "allOf" | "prefixItems");
            let held = |schema: &Value| match under {
                None => schema.clone(),
                Some(_) if list => json!([schema]),
                Some(at) => json!({ (at): schema }),
            };
            let place = under.map_or(format!("#/{key}"), |at| format!("#/{key}/{at}"));
            let check = ContractCheck::new(json!({ "a.v1": { (key): held(&word) } })).unwrap();
            assert!(check.accepts_at("a.v1", &place, &json!("x")), "{place}");
            assert!(!check.accepts_at("a.v1", &place, &json!("y")), "{place}");
            let refused = ContractCheck::new(json!({ "a.v1": { (key): held(&bad) } }));
            assert!(refused.is_err(), "{place}");
        }
    }

    #[test]
    fn a_pattern_that_does_not_compile_is_an_error_and_an_unknown_one_matches_nothing() {
        assert!(ContractCheck::new(json!({ "a.v1": { "pattern": "[" } })).is_err());
        let check = ContractCheck::new(json!({})).unwrap();
        let schema = json!({ "pattern": "x" });
        assert!(!check.check(&schema, &schema, &json!("x"), 0));
    }
}
