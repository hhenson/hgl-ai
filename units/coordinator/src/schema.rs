//! The contracts' restricted schema vocabulary (kit testing::schema),
//! evaluated against the compiled-in files. Never echo a rejected body.
use regex::Regex;
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

static FILES: LazyLock<Value> = LazyLock::new(|| {
    macro_rules! schemas {
        ($($dir:literal / $id:literal),*) => {
            // Not by `json!`, which recurses for each entry and has a limit.
            Value::from_iter([$(($id, serde_json::from_str::<Value>(include_str!(
                concat!("../../../contracts/", $dir, "/", $id, ".schema.json")
            )).unwrap())),*])
        };
    }
    schemas!(
        "rules" / "doc.rules.v2",
        "rules" / "evt.rules.changed.v1",
        "lander" / "evt.lander.status.v1",
        "lander" / "evt.lander.refused.v1",
        "lander" / "doc.lander.queue.v1",
        "forge" / "evt.forge.refused.v1",
        "builder" / "summary.v1",
        "builder" / "evt.builder.not_run.v1",
        "builder" / "evt.builder.built.v5",
        "builder" / "evt.builder.not_run.v2",
        "builder" / "main-build.v1",
        "builder" / "main-scope.v1",
        "builder" / "packing.v1",
        "builder" / "evt.builder.built.v2",
        "builder" / "doc.builder.build.v2",
        "builder" / "req.builder.run.v2",
        "common" / "envelope.v1",
        "builder" / "ready-row.v1",
        "builder" / "ready-summary.v1",
        "tester" / "evt.tester.not_run.v1",
        "tester" / "evt.tester.verdict.v1",
        "tester" / "evt.tester.verdict.v2",
        "tester" / "evt.tester.verdict.v3",
        "tester" / "evt.tester.not_run.v2",
        "tester" / "main-test.v1",
        "common" / "work-pass.v1",
        "coordinator" / "doc.coordinator.work.v1",
        "common" / "override-record.v1",
        "common" / "override.v2",
        "lander" / "evt.lander.landed.v1",
        "roles" / "evt.roles.ready.v1",
        "roles" / "evt.roles.receipt.v2",
        "roles" / "evt.roles.signoff.v2",
        "roles" / "evt.roles.blocked.v1",
        "roles" / "evt.roles.asked.v1",
        "roles" / "evt.roles.refilled.v1",
        "bridge" / "seat-ref.v1",
        "bridge" / "seat-parts.v1",
        "bridge" / "evt.bridge.seat.v1",
        "bridge" / "evt.bridge.account.v1",
        "bridge" / "evt.bridge.turn.v2",
        "bridge" / "evt.bridge.turn.v3",
        "bridge" / "doc.bridge.turn-message.v1",
        "bridge" / "evt.bridge.note.v1",
        "scheduler" / "evt.scheduler.tick.v1",
        "common" / "binding.v1",
        "coordinator" / "evt.coordinator.decision.v2",
        "coordinator" / "doc.coordinator.waiting.v1",
        "coordinator" / "override.coordinator.v2",
        "coordinator" / "override.coordinator.v3",
        "coordinator" / "override.coordinator.v4",
        "coordinator" / "req.coordinator.move.v1",
        "coordinator" / "req.coordinator.again.v1",
        "coordinator" / "req.coordinator.ready-placement.v1",
        "coordinator" / "ready-placement-answer.v1",
        "coordinator" / "req.coordinator.review.v1"
    )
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
/// Whether a part of a body holds, by its place in the schema.
pub fn accepts_at(id: &str, place: &str, v: &Value) -> bool {
    let root = FILES.get(id).and_then(|s| resolve(s, place));
    root.is_some_and(|(root, s)| check(root, s, v, 0))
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
    use super::accepts_at;
    use serde_json::{Value, json};

    #[test]
    fn landed_schema_can_validate_ready_rule_rows() {
        let accepts_rule = |rule: &Value| {
            accepts_at(
                "evt.lander.landed.v1",
                "../roles/evt.roles.ready.v1.schema.json#/properties/rule",
                rule,
            )
        };
        let mut rule = json!({"id": "normal", "rev": 0, "needs": ["tested-alone"]});
        assert!(accepts_rule(&rule));
        rule["needs"] = json!([]);
        assert!(accepts_rule(&rule));

        for (field, value) in [
            ("id", json!("")),
            ("rev", json!(-1)),
            ("needs", json!(["Invalid proof"])),
        ] {
            let mut invalid = rule.clone();
            invalid[field] = value;
            assert!(!accepts_rule(&invalid), "accepted invalid {field}");
        }
        rule.as_object_mut().unwrap().remove("needs");
        assert!(!accepts_rule(&rule));
    }
}
