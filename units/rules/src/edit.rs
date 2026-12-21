//! Apply a key to a copy. Validate the resulting document, including a revert,
//! before the store can claim a revision.
use crate::{
    dispatch_hold::{Hold, Holds, KEY, MAX_HOLDS},
    schema,
    screen::ScreenRule,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{Message, hub};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub fn line(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}
pub fn check_reason(reason: &str) -> Result<()> {
    ensure!(
        line(reason, 200),
        "reason must be one line of 1 to 200 bytes"
    );
    Ok(())
}

/// The owner channels: console, slack and the operator's command line.
pub fn owner(m: &Message) -> bool {
    matches!(m.env.sender.as_str(), "operator" | "console" | "slack")
}

/// Whole sections only an owner channel changes: runbook policy, control
/// seats, role context, screen policy and review policy.
const OWNER_SECTIONS: [&str; 5] = ["runbook", "seat", "context", "screen_rules", "review"];

/// A request key the controller may not name at all.
fn owner_key(key: &str) -> bool {
    let section = key.split_once('.').map_or(key, |(s, _)| s);
    OWNER_SECTIONS.contains(&section)
        || ["fleet.bridge_hosts", "fleet.owner_only"]
            .iter()
            .any(|f| key == *f || key.strip_prefix(f).is_some_and(|r| r.starts_with('.')))
}

pub fn check_attribution(b: &Value) -> Result<()> {
    check_reason(b["reason"].as_str().unwrap_or_default())?;
    ensure!(line(b["by"].as_str().unwrap_or_default(), 64), "invalid by");
    if let Some(t) = b.get("thread") {
        ensure!(line(t.as_str().unwrap_or_default(), 128), "invalid thread")
    }
    Ok(())
}

pub fn authorize(m: &Message) -> Result<()> {
    let b = &m.body;
    check_attribution(b)?;
    let key = b["key"].as_str().unwrap_or_default();
    if owner(m) {
        return Ok(());
    }
    match m.env.sender.as_str() {
        "deploy" => {
            let v = &b["value"];
            ensure!(
                b["by"] == "deploy"
                    && (key.starts_with("dispatch_hold.")
                        && (v.is_null() || v["restart"] == true && v["by"] == "deploy")
                        || key.starts_with("pins.")
                            && v["by"] == "deploy"
                            && v["build"].is_string()
                            && v.get("until").is_none()),
                "deploy may only change its restart hold or set a roll-back pin"
            );
        }
        sender
            if sender.strip_prefix("bridge.").is_some_and(hub::is_host)
                && m.env.role.as_deref() == Some("controller")
                && matches!(
                    m.env.from_seat(),
                    Some(hub::Seat::Control { .. } | hub::Seat::Topic { .. })
                ) =>
        {
            ensure!(
                !owner_key(key),
                "only the owner can set runbook, seat, context, screen_rules, review, fleet.bridge_hosts or fleet.owner_only"
            );
        }
        _ => bail!("sender may not change rules"),
    }
    Ok(())
}

pub fn holds(doc: &Value) -> Result<Holds> {
    doc.get(KEY)
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("invalid dispatch_hold")
        .map(Option::unwrap_or_default)
}

fn one_hold(doc: &mut Value, id: &str, value: &Value, deploy: bool) -> Result<()> {
    let mut hs = holds(doc)?;
    let n = id.parse::<u64>().context("invalid hold id")?;
    ensure!(id == n.to_string(), "invalid hold id");
    if value.is_null() {
        let gone = hs.remove(|h| h.id == n);
        if gone.is_empty() {
            return Ok(());
        }
        ensure!(
            !deploy || gone[0].restart == Some(true) && gone[0].by == "deploy",
            "not deploy's restart hold"
        );
    } else {
        ensure!(
            schema::section(KEY, &json!({"holds":[value]})),
            "invalid hold"
        );
        let h: Hold = serde_json::from_value(value.clone()).context("invalid hold")?;
        ensure!(
            h.id == n && hs.add(h).map_err(anyhow::Error::msg)? == n,
            "hold id must be next"
        );
    }
    doc[KEY] = json!(hs);
    Ok(())
}

// Whole-section writes and reverts must never make a stale clear effective.
fn restore(old: &Value, doc: &mut Value) -> Result<Vec<Value>> {
    if old.get(KEY).is_none() && doc.get(KEY).is_none() {
        return Ok(vec![]);
    }
    if let Some(v) = doc.get(KEY) {
        ensure!(schema::section(KEY, v), "invalid dispatch_hold")
    }
    let current = holds(old)?;
    let mut incoming = holds(doc)?;
    ensure!(incoming.holds.len() <= MAX_HOLDS, "too many holds");
    incoming.holds.sort_by_key(|h| h.id);
    ensure!(
        incoming.holds.windows(2).all(|p| p[0].id != p[1].id),
        "duplicate hold id"
    );
    let mut out = Holds {
        next: incoming.next.max(current.next).max(1),
        ..Default::default()
    };
    let mut renumbered = Vec::new();
    for h in incoming.holds {
        if current.holds.contains(&h) {
            out.holds.push(h);
        } else {
            let was = h.id;
            let id = out.add(h).map_err(anyhow::Error::msg)?;
            renumbered.push(json!({"was":was,"id":id}));
        }
    }
    doc[KEY] = json!(out);
    Ok(renumbered)
}

fn replace(map: &mut Value, key: &str, v: &Value) {
    if v.is_null() {
        if let Some(obj) = map.as_object_mut() {
            obj.remove(key);
        }
    } else {
        map[key] = v.clone();
    }
}

fn write(doc: &mut Value, key: &str, value: &Value, deploy: bool) -> Result<()> {
    let (section, sub) = key
        .split_once('.')
        .map_or((key, None), |(s, k)| (s, Some(k)));
    let shape = schema::sections()
        .get(section)
        .context("unknown rules section")?;
    ensure!(
        !matches!(section, "caps" | "implementor_pool" | "review_pools"),
        "use mix for worker assignments"
    );
    let Some(sub) = sub else {
        replace(doc, section, value);
        return Ok(());
    };
    if section == KEY {
        return one_hold(doc, sub, value, deploy);
    }
    let (field, k) = if shape.get("additionalProperties").is_some() {
        (None, sub)
    } else {
        let (f, k) = sub
            .split_once('.')
            .context("expected a map field and key")?;
        ensure!(
            shape["properties"][f].get("additionalProperties").is_some(),
            "not a map field"
        );
        (Some(f), k)
    };
    if value.is_null()
        && (doc.get(section).is_none() || field.is_some_and(|f| doc[section].get(f).is_none()))
    {
        return Ok(());
    }
    let mut map = &mut doc[section];
    if let Some(f) = field {
        map = &mut map[f];
    }
    replace(map, k, value);
    Ok(())
}

// Drop null members and empty maps at every depth: a reader sees no
// difference. Array elements and empty lists are kept.
fn prune(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), prune(v)))
                .filter(|(_, v)| !v.is_null() && v.as_object().is_none_or(|o| !o.is_empty()))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(prune).collect()),
        v => v.clone(),
    }
}

// Absent, null and empty are one effective value.
fn effective(v: Option<&Value>) -> Value {
    match v.map(prune) {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Array(a)) if a.is_empty() => Value::Null,
        Some(Value::Object(o)) if o.is_empty() => Value::Null,
        Some(v) => v,
    }
}

// A screen rule as its reader parses it, with its defaults filled in.
fn screen_rules(v: Option<&Value>) -> Option<Value> {
    let rules = v?.as_object()?;
    Some(Value::Object(
        rules
            .iter()
            .map(|(id, rule)| {
                let typed = serde_json::from_value::<ScreenRule>(rule.clone())
                    .ok()
                    .and_then(|r| serde_json::to_value(r).ok());
                (id.clone(), typed.unwrap_or_else(|| rule.clone()))
            })
            .collect(),
    ))
}

/// The owner-only configuration as its readers see it: each owner section
/// (screen rules typed, with their defaults), each account's placement (host, user and runtime), the bridge hosts with
/// their seats as sets, and the owner-only actions with their default.
fn owner_view(doc: &Value) -> Vec<(&'static str, Value)> {
    let mut out: Vec<_> = OWNER_SECTIONS
        .iter()
        .map(|s| {
            // An empty reviewer group is a valid named selector. Never prune it.
            if *s == "review" {
                return (*s, doc[*s].clone());
            }
            let typed = (*s == "screen_rules")
                .then(|| screen_rules(doc.get(*s)))
                .flatten();
            (*s, effective(typed.as_ref().or(doc.get(*s))))
        })
        .collect();
    let accounts = match doc.get("accounts").and_then(Value::as_object) {
        Some(rows) => Value::Object(
            rows.iter()
                .map(|(name, row)| {
                    let place = ["host", "user", "runtime"].map(|f| row.get(f).cloned());
                    (name.clone(), json!(place))
                })
                .collect(),
        ),
        None => doc.get("accounts").cloned().unwrap_or_default(),
    };
    out.push(("accounts", effective(Some(&accounts))));
    let fleet = doc.get("fleet");
    let hosts = fleet.and_then(|f| f.get("bridge_hosts"));
    let hosts = hosts
        .cloned()
        .and_then(|v| serde_json::from_value::<BTreeMap<String, BTreeSet<String>>>(v).ok())
        .map_or_else(|| hosts.cloned().unwrap_or_default(), |m| json!(m));
    out.push(("fleet.bridge_hosts", effective(Some(&hosts))));
    let actions = match fleet.and_then(|f| f.get("owner_only")) {
        None | Some(Value::Null) => json!(crate::fleet::default_owner_only()),
        Some(v) => v.clone(),
    };
    out.push(("fleet.owner_only", actions));
    out
}

/// Field edits, whole-section replacements and reverts from any sender other
/// than an owner channel must leave the effective owner configuration as it was.
pub fn authorize_change(m: &Message, old: &Value, doc: &Value) -> Result<()> {
    if owner(m) {
        return Ok(());
    }
    let changed: Vec<_> = owner_view(old)
        .into_iter()
        .zip(owner_view(doc))
        .filter(|((_, a), (_, b))| a != b)
        .map(|((name, _), _)| name)
        .collect();
    ensure!(
        changed.is_empty(),
        "only the owner can change {}",
        changed.join(", ")
    );
    Ok(())
}

/// The event lacks only the revision, which is assigned by the bucket.
pub fn plan(old: &Value, m: &Message, reverted: Option<Value>) -> Result<(Value, Value)> {
    let b = &m.body;
    let key = b["key"].as_str();
    let mut doc = reverted.unwrap_or_else(|| old.clone());
    if let Some(k) = key {
        write(&mut doc, k, &b["value"], m.env.sender == "deploy")?;
    }
    let mut event = json!({"request":m.env.id,"by":b["by"],"reason":b["reason"]});
    if let Some(t) = b.get("thread") {
        event["thread"] = t.clone();
    }
    if key.is_none() || key == Some(KEY) {
        let changes = restore(old, &mut doc)?;
        if !changes.is_empty() {
            event["renumbered"] = json!(changes);
        }
    }
    if let Some(k) = key {
        event["keys"] = json!([k]);
        event["verb"] = json!(if b["value"].is_null() { "unset" } else { "set" });
    } else {
        event["verb"] = json!("revert");
        event["reverted_to"] = b["revert"].clone();
        event["keys"] = json!(
            schema::sections()
                .as_object()
                .unwrap()
                .keys()
                .filter(|k| old.get(*k) != doc.get(*k))
                .collect::<Vec<_>>()
        );
    }
    Ok((doc, event))
}
