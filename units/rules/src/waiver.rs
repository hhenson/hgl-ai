//! Task waiver decisions and expiry for the rules writer.
use crate::{ATTEMPTS, edit, redact::single_line, schema, store, validate::map};
use anyhow::{Context, Result, bail, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Hub, Message, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{is_head, is_repo, key_token},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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
    retain(doc, |_, waiver| end(waiver).is_none_or(|until| until > now))
}

fn retain(doc: &mut Value, mut keep: impl FnMut(&str, &Value) -> bool) -> bool {
    let Some(waivers) = doc.get_mut("waivers").and_then(Value::as_object_mut) else {
        return false;
    };
    let before = waivers.len();
    waivers.retain(|id, waiver| keep(id, waiver));
    let removed = waivers.len() != before;
    if removed && waivers.is_empty() {
        doc.as_object_mut().unwrap().remove("waivers");
    }
    removed
}

fn task(waiver: &Value) -> Option<(&str, u64)> {
    Some((waiver["repo"].as_str()?, waiver["issue"].as_u64()?))
}

fn push_key(token: &str, pr: u64) -> String {
    format!("doc.rules.waiver-push.{token}.{pr}")
}

fn head_key(token: &str, head: &str) -> String {
    format!("doc.rules.waiver-head-link.{token}.{head}")
}

type Bindings = BTreeMap<u64, (Time, u64)>;

async fn remember_head(
    h: &dyn Hub,
    token: &str,
    pr: u64,
    head: &str,
    at: Time,
    place: u64,
) -> Result<()> {
    let key = head_key(token, head);
    for _ in 0..ATTEMPTS {
        let old = h.doc_get(&key).await?;
        let mut bindings = old
            .as_ref()
            .map_or_else(Bindings::new, |doc| head_bindings(&doc.value));
        let observed = (at, place);
        if bindings.get(&pr).is_some_and(|first| *first <= observed) {
            return Ok(());
        }
        bindings.insert(pr, observed);
        let value = json!({"bindings":bindings});
        if store::cas(h, &key, value, old.as_ref()).await?.is_some() {
            return Ok(());
        }
    }
    bail!("waiver head link kept changing")
}

fn head_bindings(value: &Value) -> Bindings {
    if let Some(bindings) = value.get("bindings") {
        return serde_json::from_value(bindings.clone()).unwrap_or_default();
    }
    let mut bindings = Bindings::new();
    if let (Some(pr), Some(at)) = (
        value["pr"].as_u64(),
        value["at"].as_str().and_then(parse_stamp),
    ) {
        bindings.insert(pr, (at, 0));
    }
    bindings
}

fn include_binding(bindings: &mut Bindings, pr: u64, observed: (Time, u64)) {
    bindings
        .entry(pr)
        .and_modify(|first| *first = (*first).min(observed))
        .or_insert(observed);
}

async fn bindings_at(h: &dyn Hub, token: &str, head: &str, at: Time) -> Result<Option<u64>> {
    let mut bindings = h
        .doc_get(&head_key(token, head))
        .await?
        .map_or_else(Bindings::new, |doc| head_bindings(&doc.value));
    // Prior releases stored open observations under each PR and could
    // also have a push visit without a corresponding head record.
    let prefix = format!("doc.rules.waiver-head.{token}.");
    for key in h.doc_keys(&prefix).await? {
        let Some((pr, sha)) = key
            .strip_prefix(&prefix)
            .and_then(|key| key.split_once('.'))
        else {
            continue;
        };
        if sha == head
            && let Ok(pr) = pr.parse()
            && let Some(doc) = h.doc_get(&key).await?
            && let Some(when) = doc.value["at"].as_str().and_then(parse_stamp)
        {
            include_binding(&mut bindings, pr, (when, 0));
        }
    }
    let prefix = format!("doc.rules.waiver-push.{token}.");
    for key in h.doc_keys(&prefix).await? {
        let Some(pr) = key.strip_prefix(&prefix).and_then(|pr| pr.parse().ok()) else {
            continue;
        };
        if bindings.contains_key(&pr) {
            continue;
        }
        if let Some(doc) = h.doc_get(&key).await? {
            for visit in push_visits(&doc.value) {
                if visit["head"] == head
                    && let Some(when) = visit["at"].as_str().and_then(parse_stamp)
                {
                    include_binding(
                        &mut bindings,
                        pr,
                        (when, visit["place"].as_u64().unwrap_or(0)),
                    );
                }
            }
        }
    }
    let mut candidates: Vec<_> = bindings
        .into_iter()
        .filter(|(_, (when, _))| *when <= at)
        .collect();
    candidates.sort_by_key(|(_, observed)| std::cmp::Reverse(*observed));
    let Some(&(pr, (when, place))) = candidates.first() else {
        return Ok(None);
    };
    if candidates[1..]
        .iter()
        .any(|(_, (other_when, other_place))| {
            *other_when == when && (*other_place == place || *other_place == 0 || place == 0)
        })
    {
        return Ok(None);
    }
    Ok(Some(pr))
}

fn push_visits(value: &Value) -> &[Value] {
    if let Some(visits) = value.get("visits").and_then(Value::as_array) {
        visits
    } else if let Some(visits) = value.as_array() {
        visits
    } else {
        std::slice::from_ref(value)
    }
}

/// Record that this PR carried the head and keep the two highest distinct
/// push heads. Keeping both preserves the evidence across a return push.
pub async fn record_head(h: &dyn Hub, event: &Message) -> Result<()> {
    let Some(about) = &event.env.about else {
        return Ok(());
    };
    let (Some(repo), Some(pr), Some(head)) = (
        about.repo.as_deref().filter(|repo| is_repo(repo)),
        about.pr.filter(|pr| *pr > 0),
        about.head.as_deref().filter(|head| is_head(head)),
    ) else {
        return Ok(());
    };
    let token = key_token(repo).map_err(anyhow::Error::msg)?;
    let at = utc_stamp(event.env.time);
    remember_head(h, &token, pr, head, event.env.time, event.place.seq).await?;
    let Some(push) = event.body["push"].as_u64().filter(|push| *push > 0) else {
        return Ok(());
    };
    let key = push_key(&token, pr);
    let incoming = json!({"push":push,"head":head,"at":at,"place":event.place.seq});
    for _ in 0..ATTEMPTS {
        let old = h.doc_get(&key).await?;
        // Read both older formats during upgrade.
        let prior = old.as_ref().map(|doc| &doc.value);
        let mut visits = prior.map_or_else(Vec::new, |value| push_visits(value).to_vec());
        // Migrate older push evidence before a newer push can evict it.
        for visit in &visits {
            if let (Some(head), Some(at)) = (
                visit["head"].as_str().filter(|head| is_head(head)),
                visit["at"].as_str().and_then(parse_stamp),
            ) {
                remember_head(
                    h,
                    &token,
                    pr,
                    head,
                    at,
                    visit["place"].as_u64().unwrap_or(0),
                )
                .await?;
            }
        }
        if visits.iter().any(|visit| visit["push"] == push) {
            return Ok(());
        }
        visits.push(incoming.clone());
        visits.sort_by_key(|visit| std::cmp::Reverse(visit["push"].as_u64()));
        let latest = visits[0]["head"].clone();
        let other = visits.iter().skip(1).find(|visit| visit["head"] != latest);
        let mut kept = vec![&visits[0]];
        kept.extend(other);
        let value = json!({"visits":kept});
        if prior == Some(&value) || store::cas(h, &key, value, old.as_ref()).await?.is_some() {
            return Ok(());
        }
    }
    bail!("waiver push kept changing")
}

pub async fn prune_superseded(h: &dyn Hub, doc: &mut Value) -> Result<bool> {
    let mut ended = BTreeSet::new();
    for (id, waiver) in map(&doc["waivers"]) {
        if superseded(h, waiver).await? {
            ended.insert(id.clone());
        }
    }
    Ok(retain(doc, |id, _| !ended.contains(id)))
}

async fn superseded(h: &dyn Hub, waiver: &Value) -> Result<bool> {
    let (Some((repo, issue)), Some(head), Some(at)) = (
        task(waiver),
        waiver["head"].as_str().filter(|head| is_head(head)),
        waiver["set"]["at"].as_str().and_then(parse_stamp),
    ) else {
        return Ok(false);
    };
    let Ok(token) = key_token(repo) else {
        return Ok(false);
    };
    let Some(task) = h
        .doc_get(&format!("doc.state.task.{token}.{issue}"))
        .await?
    else {
        return Ok(false);
    };
    let Some(pr) = task.value["pr"]["number"].as_u64() else {
        return Ok(false);
    };
    if task.value["repo"] != repo || task.value["issue"] != issue {
        return Ok(false);
    }
    let Some(doc) = h.doc_get(&push_key(&token, pr)).await? else {
        return Ok(false);
    };
    let changed = push_visits(&doc.value).iter().any(|visit| {
        visit["head"].as_str().is_some_and(|other| other != head)
            && visit["at"]
                .as_str()
                .and_then(parse_stamp)
                .is_some_and(|observed| observed >= at + Duration::seconds(1))
    });
    if !changed {
        return Ok(false);
    }
    // Compare the task link with the most recent PR association known
    // when the waiver was set, rather than a later projection alone.
    Ok(bindings_at(h, &token, head, at).await? == Some(pr))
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
