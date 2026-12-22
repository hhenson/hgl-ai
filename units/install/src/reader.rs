//! The kit's schema checks for self-contained inputs. These schemas ship
//! in the executable so manifest and login validation work before staging.
//! Use the kit's file validator as the reference in tests/contracts.rs.
use regex::Regex;
use serde_json::{Value, json};

pub fn accepts(id: &str, value: &Value) -> bool {
    let schema = match id {
        "file.unit.v1" => include_str!("../../../contracts/common/file.unit.v1.schema.json"),
        "file.release.release.v1" => {
            include_str!("../../../contracts/release/file.release.release.v1.schema.json")
        }
        "cmd.cli.help.v1" => include_str!("../../../contracts/cli/cmd.cli.help.v1.schema.json"),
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

fn matches(s: &Value, v: &Value) -> bool {
    let Some(words) = s.as_object() else {
        return false;
    };
    words.iter().all(|(key, rule)| match key.as_str() {
        "$schema" | "description" => true,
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
        "minimum" => v.as_f64().is_some_and(|n| n >= rule.as_f64().unwrap()),
        "maximum" => v.as_f64().is_some_and(|n| n <= rule.as_f64().unwrap()),
        _ => false,
    })
}
