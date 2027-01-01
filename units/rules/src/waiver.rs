//! Task waiver decisions and expiry for the rules writer.
use crate::{edit, operating, redact::single_line, schema, store, validate::map};
use anyhow::{Context, Result, bail, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Hub, Message, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{is_head, is_repo, key_token},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

// Before enabling the first proof, define retention for push receipts and
// bindings. Only enable a proof once every service enforcing it reads waivers.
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

fn legacy_head_key(token: &str, pr: u64, head: &str) -> String {
    format!("doc.rules.waiver-head.{token}.{pr}.{head}")
}

fn binding_prefix(token: &str, issue: u64, head: &str) -> String {
    format!("doc.rules.waiver-binding.{token}.{issue}.{head}.")
}

enum Binding {
    Known(u64),
    Unobserved,
    Unordered,
}

type ObservationOrder = (Time, u64);
type Attribution = (Time, u64, u64);

struct BindingObservation {
    order: ObservationOrder,
    pr: u64,
    attributions: Option<Vec<Attribution>>,
}

async fn binding_at(h: &dyn Hub, token: &str, issue: u64, head: &str, at: Time) -> Result<Binding> {
    let prefix = binding_prefix(token, issue, head);
    let mut observations = Vec::new();
    let mut boundaries = BTreeSet::from([(at - Duration::nanoseconds(1), u64::MAX)]);
    for key in h.doc_keys(&prefix).await? {
        let Some(doc) = h.doc_get(&key).await? else {
            continue;
        };
        let (Some(pr), Some(when), Some(place)) = (
            doc.value["pr"].as_u64(),
            doc.value["at"].as_str().and_then(parse_stamp),
            doc.value["place"].as_u64(),
        ) else {
            continue;
        };
        if when > at {
            continue;
        }
        if when == at {
            boundaries.insert((at, place));
        }
        let attributions = if let Some(push) = doc.value["push"].as_u64()
            && let Some(receipt) = h.doc_get(&receipt_key(token, pr, push)).await?
        {
            let history: Vec<_> = attributions(&receipt.value).collect();
            boundaries.extend(
                history
                    .iter()
                    .filter(|(when, _, _)| *when == at)
                    .map(|(when, place, _)| (*when, *place)),
            );
            Some(history)
        } else {
            None
        };
        observations.push(BindingObservation {
            order: (when, place),
            pr,
            attributions,
        });
    }

    observations.sort_by_key(|observation| std::cmp::Reverse(observation.order));
    let resolve = |cutoff| {
        observations
            .iter()
            .find(|observation| {
                observation.order <= cutoff
                    && observation.attributions.as_ref().is_none_or(|history| {
                        history
                            .iter()
                            .filter(|(when, place, _)| (*when, *place) <= cutoff)
                            .max_by_key(|(when, place, _)| (*when, *place))
                            .is_some_and(|(_, place, owner)| {
                                *owner == issue && *place == observation.order.1
                            })
                    })
            })
            .map(|observation| observation.pr)
    };
    let mut outcomes = boundaries.into_iter().map(resolve);
    let first = outcomes.next().unwrap_or(None);
    // A waiver's UTC second has no event position. Only use a PR
    // when the observable outcome agrees at every possible boundary.
    if outcomes.any(|pr| pr != first) {
        return Ok(Binding::Unordered);
    }
    Ok(first.map_or(Binding::Unobserved, Binding::Known))
}

fn attribution(visit: &Value) -> Option<(Time, u64, u64)> {
    let (at, place) = match visit["issue_place"].as_u64() {
        Some(place) => (&visit["issue_at"], place),
        None => (&visit["at"], visit["place"].as_u64()?),
    };
    Some((parse_stamp(at.as_str()?)?, place, visit["issue"].as_u64()?))
}

fn attributions(visit: &Value) -> impl Iterator<Item = Attribution> + '_ {
    let current = attribution(visit);
    let history = visit["attributions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some((
                parse_stamp(entry["at"].as_str()?)?,
                entry["place"].as_u64()?,
                entry["issue"].as_u64()?,
            ))
        });
    history.chain(current)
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

fn merge_push(visits: &mut Vec<Value>, incoming: &Value) {
    if let Some(visit) = visits
        .iter_mut()
        .find(|visit| visit["push"] == incoming["push"])
    {
        merge_attribution(visit, incoming);
    } else {
        visits.push(incoming.clone());
    }

    visits.sort_by_key(|visit| std::cmp::Reverse(visit["push"].as_u64()));
    let mut heads = BTreeMap::<Option<u64>, BTreeSet<String>>::new();
    visits.retain(|visit| {
        let seen = heads.entry(visit["issue"].as_u64()).or_default();
        seen.len() < 2 && seen.insert(visit["head"].as_str().unwrap_or_default().to_owned())
    });
}

fn merge_attribution(visit: &mut Value, incoming: &Value) {
    let attribution_place = visit["issue_seen_place"]
        .as_u64()
        .or(visit["issue_place"].as_u64())
        .or(visit["place"].as_u64());
    let incoming_place = incoming["issue_place"]
        .as_u64()
        .or(incoming["place"].as_u64());
    if !incoming["issue"].is_u64() || visit["issue"].is_u64() && incoming_place <= attribution_place
    {
        return;
    }
    if visit["issue"] == incoming["issue"]
        && (visit.get("issue_place").is_none() || visit["issue_at"].is_string())
    {
        // An already attributed visit keeps the first observation of that binding.
        visit["issue_seen_place"] = json!(incoming_place);
    } else {
        visit["issue"] = incoming["issue"].clone();
        visit["issue_place"] = json!(incoming_place);
        visit["issue_at"] = incoming.get("issue_at").unwrap_or(&incoming["at"]).clone();
        if let Some(fields) = visit.as_object_mut() {
            fields.remove("issue_seen_place");
        }
    }
}

fn receipt_key(token: &str, pr: u64, push: u64) -> String {
    format!("doc.rules.waiver-push-receipt.{token}.{pr}.{push}")
}

async fn remember_binding(h: &dyn Hub, token: &str, pr: u64, visit: &Value) -> Result<()> {
    let Some(head) = visit["head"].as_str() else {
        return Ok(());
    };
    if let Some(issue) = visit["issue"].as_u64() {
        let (place, at) = if let Some(place) = visit["issue_place"].as_u64() {
            (place, &visit["issue_at"])
        } else {
            (visit["place"].as_u64().unwrap_or_default(), &visit["at"])
        };
        if !at.is_string() {
            return Ok(());
        }
        let prefix = binding_prefix(token, issue, head);
        let key = format!("{prefix}{place}");
        let value = json!({"pr":pr,"at":at,"place":place,"push":visit["push"]});
        store::cas(h, &key, value, None).await?;
    } else {
        let seen = legacy_head_key(token, pr, head);
        if h.doc_get(&seen).await?.is_none() {
            store::cas(h, &seen, json!({"at":visit["at"]}), None).await?;
        }
    }
    Ok(())
}

/// Compaction may forget a visit, but must never forget its original
/// observation or attribution when another delivery names that push.
async fn remember_push(
    h: &dyn Hub,
    token: &str,
    pr: u64,
    push: u64,
    incoming: &Value,
    visits: &[Value],
) -> Result<Option<Value>> {
    let key = receipt_key(token, pr, push);
    let previous = visits.iter().find(|visit| visit["push"] == push);
    for _ in 0..operating::attempts(h).await? {
        let old = h.doc_get(&key).await?;
        let original = old.as_ref().map(|doc| &doc.value).or(previous);
        if original.is_none()
            && visits
                .iter()
                .any(|visit| visit["push"].as_u64().is_some_and(|seen| seen > push))
        {
            // An older push from before receipts may already have been compacted.
            return Ok(None);
        }
        let mut value = original.unwrap_or(incoming).clone();
        let previous_attribution = attribution(&value);
        merge_attribution(&mut value, incoming);
        if let Some((at, place, issue)) = previous_attribution
            && previous_attribution != attribution(&value)
        {
            if !value["attributions"].is_array() {
                value["attributions"] = json!([]);
            }
            value["attributions"]
                .as_array_mut()
                .unwrap()
                .push(json!({"at":utc_stamp(at),"place":place,"issue":issue}));
        }
        if old.as_ref().is_some_and(|doc| doc.value == value)
            || store::cas(h, &key, value.clone(), old.as_ref())
                .await?
                .is_some()
        {
            return Ok(Some(value));
        }
    }
    bail!("waiver push receipt kept changing")
}

/// Keep the two highest distinct push heads for each issue, including a
/// separate group for pushes the forge has yet to link to an issue.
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
    let issue = about.issue.filter(|issue| *issue > 0);
    let push = event.body["push"].as_u64().filter(|push| *push > 0);
    let incoming = json!({"push":push,"head":head,"at":at,"place":event.place.seq,"issue":issue});
    let Some(push) = push else {
        return remember_binding(h, &token, pr, &incoming).await;
    };
    let key = push_key(&token, pr);
    for _ in 0..operating::attempts(h).await? {
        let old = h.doc_get(&key).await?;
        // Read both older formats during upgrade.
        let prior = old.as_ref().map(|doc| &doc.value);
        let mut visits = prior.map_or_else(Vec::new, |value| push_visits(value).to_vec());
        // Preserve head evidence from legacy push visits before compaction.
        for visit in &visits {
            if let (None, Some(head), Some(at)) = (
                visit["issue"].as_u64(),
                visit["head"].as_str().filter(|head| is_head(head)),
                visit["at"].as_str().filter(|at| parse_stamp(at).is_some()),
            ) {
                let seen = legacy_head_key(&token, pr, head);
                if h.doc_get(&seen).await?.is_none() {
                    store::cas(h, &seen, json!({"at":at}), None).await?;
                }
            }
        }
        let Some(recorded) = remember_push(h, &token, pr, push, &incoming, &visits).await? else {
            return Ok(());
        };
        remember_binding(h, &token, pr, &recorded).await?;
        merge_push(&mut visits, &recorded);
        let value = json!({"visits":visits});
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
    let visits = push_visits(&doc.value);
    let pr_is_task = issue == pr
        && visits
            .first()
            .is_some_and(|latest| task.value["pr"]["head"] == latest["head"]);
    let mut changed = false;
    for visit in visits {
        let Some(push) = visit["push"].as_u64() else {
            continue;
        };
        let receipt = h.doc_get(&receipt_key(&token, pr, push)).await?;
        let visit = receipt.as_ref().map_or(visit, |doc| &doc.value);
        if (visit["issue"].as_u64() == Some(issue) || pr_is_task && visit["issue"].is_null())
            && visit["head"].as_str().is_some_and(|other| other != head)
            && visit["at"]
                .as_str()
                .and_then(parse_stamp)
                .is_some_and(|observed| observed >= at + Duration::seconds(1))
        {
            changed = true;
            break;
        }
    }
    if !changed {
        return Ok(false);
    }
    match binding_at(h, &token, issue, head, at).await? {
        Binding::Known(bound) => return Ok(bound == pr),
        Binding::Unordered => return Ok(false),
        Binding::Unobserved => {}
    }
    // Old observations lack an issue. Only consult the marker for the
    // PR already confirmed by the task projection.
    if visits.first().is_none_or(|latest| {
        !latest["head"].is_string() || task.value["pr"]["head"] != latest["head"]
    }) {
        return Ok(false);
    }
    let seen = h.doc_get(&legacy_head_key(&token, pr, head)).await?;
    Ok(seen
        .and_then(|doc| parse_stamp(doc.value["at"].as_str()?))
        .is_some_and(|observed| observed <= at))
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
    fn duplicate_push_adds_issue_without_refreshing_observation_time() {
        let mut visits = vec![json!({"push":1,"head":"a","at":"20261229T120000Z","place":10})];
        merge_push(
            &mut visits,
            &json!({
                "push":1,"head":"a","at":"20261229T120001Z","place":20,"issue":692
            }),
        );
        merge_push(
            &mut visits,
            &json!({
                "push":1,"head":"a","at":"20261229T120002Z","place":30,"issue":null
            }),
        );
        assert_eq!(
            visits,
            vec![json!({
            "push":1,"head":"a","at":"20261229T120000Z","place":10,"issue":692,"issue_place":20,
            "issue_at":"20261229T120001Z"
            })]
        );
    }

    #[test]
    fn compaction_retains_intervening_heads_for_each_issue() {
        let mut visits = Vec::new();
        for (push, issue, head) in [
            (1, 691, "a"),
            (2, 691, "b"),
            (3, 691, "a"),
            (4, 692, "c"),
            (5, 692, "d"),
            (6, 692, "e"),
        ] {
            merge_push(&mut visits, &json!({"push":push,"issue":issue,"head":head}));
        }
        let pushes: Vec<_> = visits
            .iter()
            .map(|visit| visit["push"].as_u64().unwrap())
            .collect();
        assert_eq!(pushes, [6, 5, 3, 2]);
    }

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
