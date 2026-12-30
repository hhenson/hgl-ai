//! Task waiver decisions and expiry for the rules writer.
use crate::{edit, redact::single_line, schema, validate::map};
use anyhow::{Context, Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Hub, Time,
    clock::{parse_stamp, utc_stamp},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt::Write};

// Add a proof once every service enforcing it reads task waivers.
pub(crate) const READABLE_PROOFS: &[&str] = &[];

fn end(waiver: &Value) -> Option<Time> {
    parse_stamp(waiver["until"].as_str()?)
}

fn check(id: &str, waiver: &Value, now: Time, readable: &[&str]) -> Result<()> {
    let until = end(waiver).context("waiver until must be a UTC expiry (YYYYMMDDTHHMMSSZ)")?;
    ensure!(until > now, "waiver until must be in the future");
    let proof = waiver["proof"].as_str().context("waiver needs a proof")?;
    ensure!(
        schema::section("waivers", &json!({(id):waiver})),
        "invalid waiver for proof {}: check repo, issue, exact head and proof",
        single_line(proof, 64)
    );
    ensure!(
        readable.contains(&proof),
        "no running service can honor waiver of {proof}"
    );
    Ok(())
}

pub fn attribute(
    old: &Value,
    doc: &mut Value,
    event: &Value,
    base: u64,
    stamp: &str,
    now: Time,
    readable: &[&str],
) -> Result<()> {
    let Some(waivers) = doc.get_mut("waivers").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let set = edit::attribution(event, base, stamp);
    let request_id = event["keys"][0]
        .as_str()
        .and_then(|key| key.strip_prefix("waivers."));
    for (id, waiver) in waivers {
        let prior = &old["waivers"][id.as_str()];
        if request_id != Some(id.as_str()) && *waiver == *prior {
            continue;
        }
        ensure!(waiver.is_object(), "waiver must be an object");
        if waiver.get("until").is_none() {
            waiver["until"] = json!(utc_stamp(now + Duration::days(1)));
        }
        edit::attribute(waiver, Some(prior), &set);
        check(id, waiver, now, readable)?;
    }
    Ok(())
}

pub fn unexpired(waivers: &Value, now: Time) -> Value {
    Value::Object(
        map(waivers)
            .filter(|(_, waiver)| end(waiver).is_none_or(|until| until > now))
            .map(|(id, waiver)| (id.clone(), waiver.clone()))
            .collect(),
    )
}

pub fn prune(doc: &mut Value, now: Time) -> bool {
    retain(doc, |waiver| end(waiver).is_none_or(|until| until > now))
}

fn retain(doc: &mut Value, mut keep: impl FnMut(&Value) -> bool) -> bool {
    let Some(waivers) = doc.get_mut("waivers").and_then(Value::as_object_mut) else {
        return false;
    };
    let before = waivers.len();
    waivers.retain(|_, waiver| keep(waiver));
    let removed = waivers.len() != before;
    if removed && waivers.is_empty() {
        doc.as_object_mut().unwrap().remove("waivers");
    }
    removed
}

fn task(waiver: &Value) -> Option<(&str, u64)> {
    Some((waiver["repo"].as_str()?, waiver["issue"].as_u64()?))
}

fn task_key(repo: &str, issue: u64) -> String {
    let mut key = String::from("doc.state.task.");
    for byte in repo.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            key.push(char::from(byte));
        } else {
            write!(key, "_{byte:02x}").unwrap();
        }
    }
    write!(key, ".{issue}").unwrap();
    key
}

/// The state projection can lag a set. Only a task document written after
/// the waiver was set can provide evidence that its head was superseded.
pub async fn prune_superseded(h: &dyn Hub, doc: &mut Value) -> Result<bool> {
    let mut tasks = BTreeMap::new();
    for (_, waiver) in map(&doc["waivers"]) {
        if let Some((repo, issue)) = task(waiver)
            && !tasks.contains_key(&(repo.to_owned(), issue))
        {
            let state = h.doc_get(&task_key(repo, issue)).await?;
            tasks.insert((repo.to_owned(), issue), state);
        }
    }
    Ok(retain(doc, |waiver| {
        let Some((repo, issue)) = task(waiver) else {
            return true;
        };
        let Some(Some(state)) = tasks.get(&(repo.to_owned(), issue)) else {
            return true;
        };
        let Some(at) = waiver["set"]["at"].as_str().and_then(parse_stamp) else {
            return true;
        };
        let head = state.value["pr"]["head"].as_str().filter(|head| {
            head.len() == 40
                && head
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        });
        state.created < at + Duration::seconds(1)
            || state.value["repo"] != repo
            || state.value["issue"] != issue
            || head.is_none_or(|head| waiver["head"] == head)
    }))
}

fn describe(id: &str, waiver: &Value, status: &str) -> String {
    format!(
        "waiver {} {status} {} for {}#{} at {} until {}",
        single_line(id, 100),
        waiver["proof"].as_str().unwrap_or("?"),
        waiver["repo"].as_str().unwrap_or("?"),
        waiver["issue"],
        waiver["head"].as_str().unwrap_or("?"),
        waiver["until"].as_str().unwrap_or("?"),
    )
}

pub fn warnings(waivers: &Value, now: Time) -> Vec<String> {
    map(waivers)
        .filter_map(|(id, waiver)| {
            let status = match end(waiver) {
                Some(until) if until > now => return None,
                Some(_) => "expired and no longer waives",
                None => "has an invalid expiry and cannot waive",
            };
            Some(describe(id, waiver, status))
        })
        .collect()
}

pub fn consequence(doc: &Value, key: &str) -> Option<String> {
    let id = key.strip_prefix("waivers.")?;
    let waiver = doc["waivers"].get(id)?;
    Some(describe(id, waiver, "leaves out"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_supported_proof_can_be_waived_for_one_exact_change_for_a_day() {
        let doc: Value = serde_json::from_str(include_str!(
            "../../../contracts/rules/doc.rules.v2.examples/ok/waiver.json"
        ))
        .unwrap();
        let waiver = &doc["waivers"]["restore"];
        let now = parse_stamp(waiver["set"]["at"].as_str().unwrap()).unwrap();
        assert!(check("restore", waiver, now, &["reviewed"]).is_ok());
        assert!(check("restore", waiver, now, &["signed"]).is_err());
        let mut invalid = waiver.clone();
        invalid["head"] = json!("main");
        assert!(check("restore", &invalid, now, &["reviewed"]).is_err());
        assert_eq!(
            consequence(&doc, "waivers.restore").unwrap(),
            format!(
                "waiver restore leaves out reviewed for demo#691 at {} until 20261230T120000Z",
                waiver["head"].as_str().unwrap()
            )
        );
    }
}
