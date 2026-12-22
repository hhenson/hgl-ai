//! The contracts' restricted schema vocabulary (kit testing::schema),
//! evaluated against the compiled-in files. Never echo a rejected body.
use regex::Regex;
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

static FILES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/schemas.json"))).unwrap()
});
static PATTERNS: LazyLock<HashMap<String, Regex>> = LazyLock::new(|| {
    fn collect(v: &Value, out: &mut HashMap<String, Regex>) {
        match v {
            Value::Object(m) => {
                if let Some(p) = v["pattern"].as_str() {
                    out.entry(p.into())
                        .or_insert_with(|| Regex::new(p).unwrap());
                }
                for field in m.values() {
                    collect(field, out)
                }
            }
            Value::Array(a) => {
                for field in a {
                    collect(field, out)
                }
            }
            _ => {}
        }
    }
    let mut out = HashMap::new();
    collect(&FILES, &mut out);
    out
});

const MAX_DEPTH: usize = 64; // Match the kit's schema checker.

/// Return both the enclosing document for further references and the selected schema.
fn resolve<'a>(root: &'a Value, r: &str) -> Option<(&'a Value, &'a Value)> {
    let (file, pointer) = r.split_once('#').unwrap_or((r, ""));
    let root = if file.is_empty() {
        root
    } else {
        FILES.get(file.rsplit('/').next()?.strip_suffix(".schema.json")?)?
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

pub fn accepts(id: &str, v: &Value) -> bool {
    FILES.get(id).is_some_and(|s| check(s, s, v, 0))
}
pub fn events() -> Vec<&'static str> {
    let mut events: Vec<_> = FILES
        .as_object()
        .unwrap()
        .keys()
        .filter(|id| id.starts_with("evt."))
        .map(|id| id.rsplit_once(".v").unwrap().0)
        .chain(["evt.*.up", "evt.*.override"])
        .collect();
    // Different body majors share the same EVT subject.
    events.sort_unstable();
    events.dedup();
    events
}
pub fn declares(id: &str, field: &str, body: &Value) -> bool {
    FILES
        .get(id)
        .is_some_and(|s| declares_in(s, s, field, body, 0))
}
fn declares_in(root: &Value, schema: &Value, field: &str, body: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    schema["properties"].get(field).is_some()
        || schema["$ref"]
            .as_str()
            .and_then(|r| resolve(root, r))
            .is_some_and(|(doc, target)| declares_in(doc, target, field, body, depth + 1))
        || super::rows(&schema["oneOf"])
            .iter()
            .any(|arm| check(root, arm, body, depth) && declares_in(root, arm, field, body, depth))
}
pub fn field(id: &str, k: &str, v: &Value) -> bool {
    let root = &FILES[id];
    check(root, &root["properties"][k], v, 0)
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
                .is_none_or(|p| PATTERNS[p].is_match(text))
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

    #[test]
    fn seat_parts_resolves_in_the_envelope_inside_an_aside() {
        let mut doc: Value = serde_json::from_str(include_str!(
            "../../../contracts/state/doc.state.unit.v1.examples/ok/one-aside.json"
        ))
        .unwrap();
        let env = &mut doc["aside"][0]["message"]["env"];
        env["role"] = json!("implementor");
        env["seat_parts"] = json!({"kind":"worker", "repo":"r", "issue":1, "role":"impl"});
        assert!(accepts("doc.state.unit.v1", &doc));
        doc["aside"][0]["message"]["env"]["seat_parts"]["issue"] = json!(0);
        assert!(!accepts("doc.state.unit.v1", &doc));
    }

    #[test]
    fn only_matching_referenced_arms_declare_fields() {
        let schema = json!({
            "properties": {
                "variant": {"properties": {"repo": {"type": "string"}}, "required": ["repo"]}
            },
            "oneOf": [{"$ref": "#/properties/variant"}, {"required": ["other"]}]
        });
        for (body, declared) in [(json!({"repo":"r"}), true), (json!({"other":1}), false)] {
            assert!(check(&schema, &schema, &body, 0));
            assert_eq!(declares_in(&schema, &schema, "repo", &body, 0), declared);
        }
    }

    #[test]
    fn a_property_map_is_not_a_schema_target() {
        let schema = json!({"properties": {"role": {"type":"string"}}, "$ref": "#/properties"});
        assert!(!check(&schema, &schema, &json!(1), 0));
    }

    #[test]
    fn references_follow_fragments_and_reject_missing_or_cyclic_targets() {
        let schema = json!({"$ref": "../common/envelope.v1.schema.json#/properties/seat_parts"});
        let topic = json!({"kind":"topic", "repo":"r", "issue":1, "name":"build"});
        assert!(check(&schema, &schema, &topic, 0));
        assert!(declares_in(&schema, &schema, "name", &topic, 0));
        for r in ["#/missing", "#"] {
            let schema = json!({"$ref": r});
            assert!(!check(&schema, &schema, &topic, 0));
            assert!(!declares_in(&schema, &schema, "name", &topic, 0));
        }
    }
}
