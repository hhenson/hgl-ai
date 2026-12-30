//! Task waiver decisions and expiry for the rules writer.
use crate::{edit, redact::single_line, schema, validate::map};
use anyhow::{Context, Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Hub, Place, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{is_head, key_token},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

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

/// A projection can be rewritten without observing a head. Use the event
/// cited by the PR projection only if it records that very push.
pub async fn prune_superseded(h: &dyn Hub, doc: &mut Value) -> Result<bool> {
    let mut tasks = BTreeMap::new();
    for (_, waiver) in map(&doc["waivers"]) {
        if let Some((repo, issue)) = task(waiver)
            && !tasks.contains_key(&(repo.to_owned(), issue))
        {
            let head = observed_head(h, repo, issue).await?;
            tasks.insert((repo.to_owned(), issue), head);
        }
    }
    Ok(retain(doc, |waiver| {
        let Some((repo, issue)) = task(waiver) else {
            return true;
        };
        let Some(Some((head, observed))) = tasks.get(&(repo.to_owned(), issue)) else {
            return true;
        };
        let Some(at) = waiver["set"]["at"].as_str().and_then(parse_stamp) else {
            return true;
        };
        *observed < at + Duration::seconds(1) || waiver["head"] == head.as_str()
    }))
}

async fn observed_head(h: &dyn Hub, repo: &str, issue: u64) -> Result<Option<(String, Time)>> {
    let Ok(token) = key_token(repo) else {
        return Ok(None);
    };
    let Some(task) = h
        .doc_get(&format!("doc.state.task.{token}.{issue}"))
        .await?
    else {
        return Ok(None);
    };
    let Some(pr) = task.value["pr"]["number"].as_u64() else {
        return Ok(None);
    };
    if task.value["repo"] != repo || task.value["issue"] != issue {
        return Ok(None);
    }
    let Some(doc) = h.doc_get(&format!("doc.state.pr.{token}.{pr}")).await? else {
        return Ok(None);
    };
    let Some(head) = doc.value["head"].as_str().filter(|head| is_head(head)) else {
        return Ok(None);
    };
    let Some(place) = doc.value["folded"]["place"].as_u64() else {
        return Ok(None);
    };
    let Some(event) = h.read_at(&Place::new("EVT", place)).await? else {
        return Ok(None);
    };
    let Some(about) = &event.env.about else {
        return Ok(None);
    };
    if doc.value["folded"]["id"] != event.env.id
        || event.env.kind != "evt.forge.pr"
        || event.env.sender != "forge"
        || event.body["kind"] != "pull-request-synchronized"
        || about.repo.as_deref() != Some(repo)
        || about.pr != Some(pr)
        || about.head.as_deref() != Some(head)
    {
        return Ok(None);
    }
    Ok(Some((head.to_owned(), event.env.time)))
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
