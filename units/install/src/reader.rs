//! The kit's schema checks for self-contained inputs. These schemas ship
//! in the executable so manifest and login validation work before staging.
//! Use the kit's file validator as the reference in tests/contracts.rs.
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const TRAIN: &str = include_str!("../../../contracts/lander/landing-attempt.v2.schema.json");
const LANDED: &str = include_str!("../../../contracts/lander/evt.lander.landed.v1.schema.json");

pub fn accepts(id: &str, value: &Value) -> bool {
    let schema = match id {
        "file.unit.v1" => include_str!("../../../contracts/common/file.unit.v1.schema.json"),
        "file.release.release.v1" => {
            include_str!("../../../contracts/release/file.release.release.v1.schema.json")
        }
        "cmd.cli.help.v1" => include_str!("../../../contracts/cli/cmd.cli.help.v1.schema.json"),
        "file.lander.landing.v1" => {
            include_str!("../../../contracts/lander/file.lander.landing.v1.schema.json")
        }
        "doc.lander.queue.v1" => {
            include_str!("../../../contracts/lander/doc.lander.queue.v1.schema.json")
        }
        "receiver-answer.v1" => {
            include_str!("../../../contracts/forge/receiver-answer.v1.schema.json")
        }
        "evt.lander.landed.v1" => LANDED,
        "landing-attempt.v1" => {
            include_str!("../../../contracts/lander/landing-attempt.v1.schema.json")
        }
        "landing-attempt.v2" => TRAIN,
        "landing-attempt.v4" => {
            include_str!("../../../contracts/lander/landing-attempt.v4.schema.json")
        }
        "alive.v1" => include_str!("../../../contracts/common/alive.v1.schema.json"),
        "health.v1" => include_str!("../../../contracts/common/health.v1.schema.json"),
        "cmd.seat.describe.v1" => {
            include_str!("../../../contracts/seat/cmd.seat.describe.v1.schema.json")
        }
        "cmd.seat.usage.v1" => {
            include_str!("../../../contracts/seat/cmd.seat.usage.v1.schema.json")
        }
        "cmd.seat.login.v1" => {
            include_str!("../../../contracts/seat/cmd.seat.login.v1.schema.json")
        }
        _ => return false,
    };
    matches(
        &serde_json::from_str(schema).expect("embedded schema"),
        value,
    )
}

pub fn success(id: &str, value: &Value) -> bool {
    accepts(id, &json!({"args":[],"exit":0,"result":value}))
}

/// Resolve only references in the embedded schemas. The unit train mark
/// shares its merge chain with v2 and its target names with landed events.
fn referenced(name: &str) -> Option<&'static Value> {
    static PARTS: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/bridge/seat-parts.v1.schema.json"
        ))
        .expect("embedded seat parts")
    });
    static ATTEMPT: LazyLock<Value> =
        LazyLock::new(|| serde_json::from_str(TRAIN).expect("embedded train"));
    static EVENT: LazyLock<Value> =
        LazyLock::new(|| serde_json::from_str(LANDED).expect("embedded event"));
    let (file, pointer) = name.split_once('#').unwrap_or((name, ""));
    let schema = match file {
        "../bridge/seat-parts.v1.schema.json" => &PARTS,
        "landing-attempt.v2.schema.json" => &ATTEMPT,
        "evt.lander.landed.v1.schema.json" => &EVENT,
        _ => return None,
    };
    schema.pointer(pointer)
}

fn matches(s: &Value, v: &Value) -> bool {
    let Some(words) = s.as_object() else {
        return false;
    };
    words.iter().all(|(key, rule)| match key.as_str() {
        "$schema" | "description" => true,
        "$ref" => rule
            .as_str()
            .and_then(referenced)
            .is_some_and(|sub| matches(sub, v)),
        "type" => match rule.as_str() {
            Some("object") => v.is_object(),
            Some("array") => v.is_array(),
            Some("string") => v.is_string(),
            Some("integer") => v.is_i64() || v.is_u64(),
            Some("number") => v.is_number(),
            Some("boolean") => v.is_boolean(),
            Some("null") => v.is_null(),
            _ => false,
        },
        "required" => rule
            .as_array()
            .unwrap()
            .iter()
            .all(|k| v.get(k.as_str().unwrap()).is_some()),
        "properties" => rule
            .as_object()
            .unwrap()
            .iter()
            .all(|(k, sub)| v.get(k).is_none_or(|field| matches(sub, field))),
        // A schema for the names that `properties` leaves out.
        "additionalProperties" => {
            let known = words.get("properties");
            v.as_object().is_none_or(|fields| {
                fields.iter().all(|(k, field)| {
                    known.is_some_and(|p| p.get(k).is_some())
                        || rule.as_bool().unwrap_or_else(|| matches(rule, field))
                })
            })
        }
        "items" => v
            .as_array()
            .is_some_and(|items| items.iter().all(|item| matches(rule, item))),
        "enum" => rule.as_array().unwrap().contains(v),
        "const" => rule == v,
        "oneOf" => {
            rule.as_array()
                .unwrap()
                .iter()
                .filter(|sub| matches(sub, v))
                .count()
                == 1
        }
        "pattern" => v
            .as_str()
            .is_some_and(|t| Regex::new(rule.as_str().unwrap()).is_ok_and(|re| re.is_match(t))),
        "minLength" => v
            .as_str()
            .is_some_and(|t| t.chars().count() as u64 >= rule.as_u64().unwrap()),
        "maxLength" => v
            .as_str()
            .is_some_and(|t| t.chars().count() as u64 <= rule.as_u64().unwrap()),
        "minimum" => compare(v, rule).is_some_and(|o| o.is_ge()),
        "maximum" => compare(v, rule).is_some_and(|o| o.is_le()),
        _ => false,
    })
}

/// Exact for integers, which a float would round above 2^53.
fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    let whole = |v: &Value| {
        let signed = v.as_i64().map(i128::from);
        signed.or_else(|| v.as_u64().map(i128::from))
    };
    match (whole(a), whole(b)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}
