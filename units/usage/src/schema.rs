//! The contracts' restricted schema vocabulary (kit testing::schema),
//! evaluated against the compiled-in files. Never echo a rejected body.
use regex::Regex;
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

const SCHEMAS_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/schemas.json"));
const SINGLE_SUBSCHEMAS: &[&str] = &[
    "items",
    "additionalProperties",
    "not",
    "if",
    "then",
    "else",
    "contains",
    "propertyNames",
];
const MAP_SUBSCHEMAS: &[&str] = &["properties", "$defs", "definitions", "patternProperties"];
const LIST_SUBSCHEMAS: &[&str] = &["oneOf", "anyOf", "allOf", "prefixItems"];

struct Compiled {
    files: Value,
    patterns: HashMap<String, Regex>,
}

static COMPILED: LazyLock<Result<Compiled, String>> = LazyLock::new(|| compile(SCHEMAS_JSON));

fn valid_type_name(s: &str) -> bool {
    matches!(
        s,
        "object" | "array" | "integer" | "number" | "boolean" | "string" | "null"
    )
}

fn valid_type(t: &Value) -> bool {
    match t {
        Value::String(s) => valid_type_name(s),
        Value::Array(a) => {
            !a.is_empty() && a.iter().all(|v| v.as_str().is_some_and(valid_type_name))
        }
        _ => false,
    }
}

fn check_ref(files: &Value, root: &Value, r: &str) -> Result<(), String> {
    let mut cur_doc = root;
    let mut cur_ref = r;
    for _ in 0..=MAX_DEPTH {
        let (next_doc, target) = resolve_in(files, cur_doc, cur_ref)
            .ok_or_else(|| format!("unresolved $ref {cur_ref:?}"))?;
        match target.get("$ref") {
            Some(Value::String(next_ref)) => {
                cur_doc = next_doc;
                cur_ref = next_ref;
            }
            Some(_) => return Err(format!("non-string $ref in target of {cur_ref:?}")),
            None => return Ok(()),
        }
    }
    Err(format!("cyclic $ref {r:?}"))
}

struct Validator<'a> {
    id: &'a str,
    files: &'a Value,
    root: &'a Value,
    patterns: &'a mut HashMap<String, Regex>,
}

impl Validator<'_> {
    fn schema(&mut self, s: &Value, depth: usize) -> Result<(), String> {
        let id = self.id;
        if depth > MAX_DEPTH {
            return Err(format!("schema {id:?} exceeds nesting depth {MAX_DEPTH}"));
        }
        if s.is_boolean() {
            return Ok(());
        }
        let Some(m) = s.as_object() else {
            return Err(format!("schema {id:?} has non-object subschema"));
        };
        if let Some(r) = m.get("$ref") {
            let Some(r) = r.as_str() else {
                return Err(format!("schema {id:?} has non-string $ref"));
            };
            check_ref(self.files, self.root, r).map_err(|e| format!("schema {id:?}: {e}"))?;
        }
        if let Some(p) = m.get("pattern") {
            let Some(p) = p.as_str() else {
                return Err(format!("schema {id:?} has non-string pattern"));
            };
            if !self.patterns.contains_key(p) {
                let re = Regex::new(p)
                    .map_err(|e| format!("schema {id:?} has invalid regex pattern {p:?}: {e}"))?;
                self.patterns.insert(p.to_owned(), re);
            }
        }
        if let Some(t) = m.get("type")
            && !valid_type(t)
        {
            return Err(format!("schema {id:?} has invalid type"));
        }
        if let Some(req) = m.get("required")
            && !req.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        {
            return Err(format!("schema {id:?} has invalid required list"));
        }
        if let Some(e) = m.get("enum")
            && !e.is_array()
        {
            return Err(format!("schema {id:?} has non-array enum"));
        }
        for key in ["minLength", "maxLength"] {
            if let Some(v) = m.get(key)
                && !v.is_u64()
            {
                return Err(format!("schema {id:?} has invalid {key}"));
            }
        }
        for key in ["minimum", "maximum"] {
            if let Some(v) = m.get(key)
                && !v.is_number()
            {
                return Err(format!("schema {id:?} has invalid {key}"));
            }
        }
        for key in SINGLE_SUBSCHEMAS {
            if let Some(sub) = m.get(*key) {
                self.schema(sub, depth + 1)?;
            }
        }
        for key in MAP_SUBSCHEMAS {
            if let Some(sub) = m.get(*key) {
                let Some(entries) = sub.as_object() else {
                    return Err(format!("schema {id:?} has non-object {key}"));
                };
                for (name, child) in entries {
                    if *key == "patternProperties" && !self.patterns.contains_key(name) {
                        let re = Regex::new(name).map_err(|e| {
                            format!("schema {id:?} has invalid pattern {name:?}: {e}")
                        })?;
                        self.patterns.insert(name.clone(), re);
                    }
                    self.schema(child, depth + 1)?;
                }
            }
        }
        for key in LIST_SUBSCHEMAS {
            if let Some(sub) = m.get(*key) {
                let Some(entries) = sub.as_array() else {
                    return Err(format!("schema {id:?} has non-array {key}"));
                };
                for child in entries {
                    self.schema(child, depth + 1)?;
                }
            }
        }
        Ok(())
    }
}

fn compile(raw: &str) -> Result<Compiled, String> {
    let files: Value =
        serde_json::from_str(raw).map_err(|e| format!("built-in schemas JSON invalid: {e}"))?;
    let Some(map) = files.as_object() else {
        return Err("built-in schemas JSON is not an object".into());
    };
    if map.is_empty() {
        return Err("built-in schemas set is empty".into());
    }
    let mut patterns = HashMap::new();
    for (id, doc) in map {
        if !doc.is_object() {
            return Err(format!("schema {id:?} is not an object"));
        }
        let mut validator = Validator {
            id,
            files: &files,
            root: doc,
            patterns: &mut patterns,
        };
        validator.schema(doc, 0)?;
    }
    Ok(Compiled { files, patterns })
}

/// Verify that the built-in contract schemas parse and every regex pattern compiles.
/// Returns `(schema_count, pattern_count)`.
pub fn verify() -> Result<(usize, usize), String> {
    match &*COMPILED {
        Ok(compiled) => Ok((
            compiled.files.as_object().map_or(0, serde_json::Map::len),
            compiled.patterns.len(),
        )),
        Err(why) => Err(why.clone()),
    }
}

fn matches_pattern(p: &str, text: &str) -> bool {
    COMPILED
        .as_ref()
        .ok()
        .and_then(|c| c.patterns.get(p))
        .is_some_and(|re| re.is_match(text))
}

const MAX_DEPTH: usize = 64; // Match the kit's schema checker.

/// Return both the enclosing document for further references and the selected schema.
fn resolve_in<'a>(files: &'a Value, root: &'a Value, r: &str) -> Option<(&'a Value, &'a Value)> {
    let (file, pointer) = r.split_once('#').unwrap_or((r, ""));
    let root = if file.is_empty() {
        root
    } else {
        files.get(file.rsplit('/').next()?.strip_suffix(".schema.json")?)?
    };
    // As in the kit's schema_at, a schema collection needs a name or index.
    let mut steps = pointer.split('/').skip(1);
    while let Some(step) = steps.next() {
        match step {
            "items"
            | "additionalProperties"
            | "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "propertyNames" => {}
            "properties" | "$defs" | "definitions" | "patternProperties" | "anyOf" | "oneOf"
            | "allOf" | "prefixItems" => {
                steps.next()?;
            }
            _ => return None,
        }
    }
    let target = root.pointer(pointer)?;
    (target.is_object() || target.is_boolean()).then_some((root, target))
}

fn resolve<'a>(root: &'a Value, r: &str) -> Option<(&'a Value, &'a Value)> {
    let compiled = COMPILED.as_ref().ok()?;
    resolve_in(&compiled.files, root, r)
}

pub fn accepts(id: &str, v: &Value) -> bool {
    COMPILED
        .as_ref()
        .ok()
        .and_then(|c| c.files.get(id))
        .is_some_and(|s| check(s, s, v, 0))
}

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

fn check(root: &Value, s: &Value, v: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH || s.as_bool() == Some(false) {
        return false;
    }
    if let Some(r) = s["$ref"].as_str()
        && !resolve(root, r).is_some_and(|(doc, target)| check(doc, target, v, depth + 1))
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
            s["required"]
                .as_array()
                .is_none_or(|a| a.iter().all(|k| m.contains_key(k.as_str().unwrap())))
                && m.iter().all(|(k, x)| {
                    s["properties"]
                        .get(k)
                        .or_else(|| s.get("additionalProperties"))
                        .is_none_or(|field| check(root, field, x, depth))
                })
        }
        Value::Array(a) => s
            .get("items")
            .is_none_or(|item| a.iter().all(|x| check(root, item, x, depth))),
        Value::String(text) => {
            s["pattern"]
                .as_str()
                .is_none_or(|p| matches_pattern(p, text))
                && s["maxLength"]
                    .as_u64()
                    .is_none_or(|n| text.chars().count() <= n as usize)
                && s["minLength"]
                    .as_u64()
                    .is_none_or(|n| text.chars().count() >= n as usize)
        }
        Value::Number(_) => {
            compare(v, &s["minimum"]) != Some(std::cmp::Ordering::Less)
                && compare(v, &s["maximum"]) != Some(std::cmp::Ordering::Greater)
        }
        _ => true,
    };
    ok && s["oneOf"].as_array().is_none_or(|a| {
        a.iter()
            .filter(|sub| check(root, sub, v, depth))
            .take(2)
            .count()
            == 1
    })
}

/// Two JSON numbers in order, exactly: an integer against a float too.
fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let int = |v: &Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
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
        (None, Some(y)) => against(y, a.as_f64()?).map(std::cmp::Ordering::reverse),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// JSON equality, with numbers equal by value: `1` is `1.0`.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => compare(a, b) == Some(std::cmp::Ordering::Equal),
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
    use super::*;
    use serde_json::json;

    /// hgl-ai#4164: a reference is to a file, to a part of one, or to a part of its own file.
    #[test]
    fn a_reference_of_each_form_is_followed() {
        let of = |r: &str, v: Value| {
            let schema = json!({ "$ref": r, "$defs": { "count": { "type": "integer" } } });
            check(&schema, &schema, &v, 0)
        };
        let seat = "../bridge/seat-parts.v1.schema.json";
        let topic = json!({ "kind": "topic", "name": "build", "repo": "r", "issue": 1 });
        assert!(of(seat, topic));
        assert!(!of(seat, json!({ "kind": "topic" })));
        let issue = format!("{seat}#/properties/issue");
        assert!(of(&issue, json!(1)));
        assert!(!of(&issue, json!(0)));
        assert!(of("#/$defs/count", json!(1)));
        assert!(!of("#/$defs/count", json!("1")));
    }

    /// One that leads to no schema, or back to itself, refuses the body and does not panic.
    #[test]
    fn a_reference_to_no_schema_accepts_nothing() {
        for r in [
            "#",
            "#/missing",
            "#/properties",
            "../bridge/missing.v1.schema.json",
            "../bridge/seat-parts.v1.schema.json#/properties/missing",
            "../bridge/seat-parts.v1.json",
        ] {
            let schema = json!({ "$ref": r, "properties": { "a": {} } });
            assert!(!check(&schema, &schema, &json!(1), 0), "{r}");
        }
    }

    #[test]
    fn built_in_schemas_verify_and_bad_inputs_fail() {
        let (schemas, patterns) = verify().unwrap();
        assert!(schemas > 0);
        assert!(patterns > 0);
        for bad in [
            "{",
            "[]",
            "{}",
            r#"{"bad":1}"#,
            r#"{"bad":{"$ref":"#/properties/missing"}}"#,
            r#"{"bad":{"$ref":"../bridge/missing.v1.schema.json"}}"#,
            r#"{"bad":{"$ref":"#"}}"#,
            r#"{"bad":{"$ref":123}}"#,
            r#"{"bad":{"pattern":123}}"#,
            r#"{"bad":{"pattern":"[unclosed"}}"#,
            r#"{"bad":{"type":"bogus"}}"#,
            r#"{"bad":{"required":[1]}}"#,
            r#"{"bad":{"properties":{"x":1}}}"#,
        ] {
            assert!(compile(bad).is_err(), "{bad}");
        }
        let ok = json!({
            "ok": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "pattern": "^[a-z]+$" },
                    "alias": { "$ref": "#/properties/pattern" }
                }
            }
        });
        let compiled = compile(&ok.to_string()).unwrap();
        assert_eq!(compiled.patterns.len(), 1);
    }
}
