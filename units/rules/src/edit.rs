//! Apply a key to a copy. Validate the resulting document, including a revert,
//! before the store can claim a revision.
use crate::{
    dispatch_hold::{Hold, Holds, KEY, MAX_BY, MAX_HOLDS},
    operating,
    redact::single_line,
    schema,
    screen::ScreenRule,
    waiver,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Message, Time, hub};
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

pub fn attribution(event: &Value, base: u64, stamp: &str) -> Value {
    let mut set = json!({"rev":base,"at":stamp,"by":event["by"],"reason":event["reason"]});
    if let Some(thread) = event.get("thread") {
        set["thread"] = thread.clone();
    }
    set
}

/// Record a change in content, keeping the original attribution on a no-op.
pub fn attribute(value: &mut Value, prior: Option<&Value>, set: &Value) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    fields.remove("set");
    if let Some(prior) = prior
        && prior.get("set").is_some()
    {
        let mut content = prior.clone();
        content.as_object_mut().unwrap().remove("set");
        if *value == content {
            *value = prior.clone();
            return;
        }
    }
    value["set"] = set.clone();
}

/// Who may ask for a change of a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asker {
    /// Unit owner, for a change that the owner tapped for.
    Owner,
    /// The operator's command line.
    Operator,
    /// The controller, and unit owner without a tap.
    Controller,
}
use Asker::{Controller, Operator, Owner};

/// Who may set which key. The first row that names a key counts, and a key without a row
/// is set by [`ANYONE`]. To let another asker set a key, add it to the key's row.
/// In a row `*` is one name of a map. Its key holds more than that field, so such a row
/// limits only the field.
const SETTERS: [(&str, &[Asker]); 22] = [
    ("runbook", &[Owner, Operator]),
    ("seat", &[Owner, Operator]),
    ("context", &[Owner, Operator]),
    ("screen_rules", &[Owner, Operator]),
    ("review", &[Owner, Operator]),
    ("flow", &[Owner, Operator]),
    ("waivers", &[Owner, Operator]),
    ("lander", &[Owner, Operator]),
    // Its menu, and its limits for a day (hgl-ai#3954).
    ("deputy", &[Owner, Operator]),
    // What the deputy may have done (hgl-ai#3965).
    ("powers", &[Owner, Operator]),
    // What every later turn loads, and what wakes the deputy (design page 9).
    ("ways", &[Owner, Operator]),
    ("wakes", &[Owner, Operator]),
    // The controller reads the builder's figures and asks for a change (hgl-ai#3211).
    ("builder", &[Owner, Operator]),
    // The same figures for the tester (hgl-ai#3117).
    ("tester", &[Owner, Operator]),
    ("roles", &[Owner, Operator]),
    // What a turn may run (hgl-ai#7877).
    ("turn_programs", &[Owner, Operator]),
    // Places, closures and order (design/v3/hosts.md, hgl-ai#8599).
    ("hosts", &[Owner, Operator]),
    ("accounts.*.host", &[Owner, Operator]),
    ("accounts.*.user", &[Owner, Operator]),
    ("accounts.*.runtime", &[Owner, Operator]),
    ("fleet.bridge_hosts", &[Owner, Operator]),
    ("fleet.owner_only", &[Owner, Operator]),
];
const ANYONE: &[Asker] = &[Owner, Operator, Controller];

/// The rows of [`SETTERS`], for the tests to try each.
#[cfg(test)]
pub fn rows() -> impl Iterator<Item = &'static str> {
    SETTERS.iter().map(|(row, _)| *row)
}

/// Unit owner asked without a tap for what needs one.
#[derive(Debug, thiserror::Error)]
#[error("{0} needs a tap by the owner")]
pub struct NeedsTap(String);

/// Whose rights a request has. This alone judges by `tapped`, which only unit owner may
/// send: [`plan`] just records it.
fn asker(m: &Message) -> Result<Option<Asker>> {
    let tapped = m.body.get("tapped");
    ensure!(
        tapped.is_none() || m.env.sender == "owner",
        "tapped is taken from unit owner only"
    );
    Ok(match m.env.sender.as_str() {
        "owner" if tapped == Some(&Value::Bool(true)) => Some(Owner),
        "owner" => Some(Controller),
        "operator" => Some(Operator),
        sender
            if sender.strip_prefix("bridge.").is_some_and(hub::is_host)
                && m.env.role.as_deref() == Some("controller")
                && matches!(
                    m.env.from_seat(),
                    Some(hub::Seat::Control { .. } | hub::Seat::Topic { .. })
                ) =>
        {
            Some(Controller)
        }
        _ => None,
    })
}

/// The name a controller's change is recorded under: its seat's, whatever its body says.
/// Any other sender's `by` is its body's, unit owner's too.
fn controller_name(m: &Message) -> Option<String> {
    if m.env.sender == "owner" || !matches!(asker(m), Ok(Some(Controller))) {
        return None;
    }
    let seat = m.env.from_seat()?;
    Some(single_line(&seat.written(), MAX_BY))
}

/// The owner, by a tap, and the operator's command line.
pub fn owner(m: &Message) -> bool {
    matches!(asker(m), Ok(Some(Owner | Operator)))
}

/// Who may set `key`, a request's key.
fn setters(key: &str) -> &'static [Asker] {
    SETTERS
        .iter()
        .find(|(row, _)| {
            key.strip_prefix(row)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
        .map_or_else(
            || {
                let section = key.split('.').next().unwrap_or_default();
                if operating::SECTIONS.contains(&section) {
                    &[Owner, Operator]
                } else {
                    ANYONE
                }
            },
            |(_, who)| who,
        )
}

/// Why `m` may not set `key`, which only `who` may. The owner may set every key, so unit
/// owner is refused only for want of a tap.
fn refusal(m: &Message, key: &str, who: &[Asker]) -> anyhow::Error {
    if m.env.sender == "owner" {
        return NeedsTap(key.into()).into();
    }
    let who: Vec<_> = who
        .iter()
        .map(|a| match a {
            Owner => "the owner",
            Operator => "the operator",
            Controller => "the controller",
        })
        .collect();
    anyhow::anyhow!("only {} may set {key}", who.join(" and "))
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
    let who = asker(m)?;
    let key = b["key"].as_str().unwrap_or_default();
    if m.env.sender == "deploy" {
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
        return Ok(());
    }
    let who = who.context("sender may not change rules")?;
    let may = setters(key);
    if !may.contains(&who) {
        return Err(refusal(m, key, may));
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

fn one_hold(
    doc: &mut Value,
    id: &str,
    value: &Value,
    deploy: bool,
    name: Option<&str>,
) -> Result<()> {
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
        let mut h: Hold = serde_json::from_value(value.clone()).context("invalid hold")?;
        if let Some(name) = name {
            h.by = name.into();
        }
        ensure!(
            h.id == n && hs.add(h).map_err(anyhow::Error::msg)? == n,
            "hold id must be next"
        );
    }
    doc[KEY] = json!(hs);
    Ok(())
}

// Whole-section writes and reverts must never make a stale clear effective. With `name`,
// no incoming `by` counts: a hold in force keeps its own and an added one gets the name.
fn restore(old: &Value, doc: &mut Value, name: Option<&str>) -> Result<Vec<Value>> {
    if old.get(KEY) == doc.get(KEY) {
        return Ok(vec![]);
    }
    if let Some(v) = doc.get(KEY) {
        ensure!(schema::section(KEY, v), "invalid dispatch_hold")
    }
    let mut current = holds(old)?;
    current.holds.sort_by_key(|h| h.id);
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
    for mut h in incoming.holds {
        if let Some(name) = name {
            if let Some(held) = current.holds.iter().find(|c| c.id == h.id) {
                h.by = held.by.clone();
            }
            if !current.holds.contains(&h) {
                h.by = name.into();
            }
        }
        if current.holds.contains(&h) {
            out.holds.push(h);
        } else {
            let was = h.id;
            let id = out.add(h).map_err(anyhow::Error::msg)?;
            renumbered.push(json!({"was":was,"id":id}));
        }
    }
    out.holds.sort_by_key(|h| h.id);
    // Order means nothing. Earlier versions stored holds out of id order: the same
    // holds keep the stored form, so they are no change.
    doc[KEY] = match old.get(KEY) {
        Some(stored) if out == current => stored.clone(),
        _ => json!(out),
    };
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

struct HostRepoField {
    expected: &'static str,
    allow_host_row: bool,
}

/// Only these fields take HOST.REPO. Keep the existing whole-host writes
/// for author_cargo, including clearing a row with null.
fn host_repo_field(section: &str, field: &str) -> Option<HostRepoField> {
    Some(match (section, field) {
        ("builder", "test_slots") => HostRepoField {
            expected: "an integer from 0 to 4294967295",
            allow_host_row: false,
        },
        ("roles", "author_cargo") => HostRepoField {
            expected: "true or false",
            allow_host_row: true,
        },
        _ => return None,
    })
}

/// Both v1 messages limit the entire map key, including the dot.
pub fn check_pair_length(body: &Value) -> Result<()> {
    const LIMIT: usize = 100;
    let Some(key) = body["key"].as_str() else {
        return Ok(());
    };
    let mut parts = key.splitn(3, '.');
    if let (Some(section), Some(field), Some(pair)) = (parts.next(), parts.next(), parts.next())
        && host_repo_field(section, field).is_some()
        && pair.contains('.')
    {
        let length = pair.chars().count();
        ensure!(
            length <= LIMIT,
            "{} has {length} characters in HOST.REPO, limit {LIMIT}",
            single_line(key, 200)
        );
    }
    Ok(())
}

fn host_repo_key<'a>(
    section: &str,
    field: &str,
    key: &str,
    names: &'a str,
    value: &Value,
) -> Result<Option<(&'a str, &'a str)>> {
    let Some(spec) = host_repo_field(section, field) else {
        return Ok(None);
    };
    let Some((host, repo)) = names.split_once('.') else {
        ensure!(
            spec.allow_host_row && (value.is_object() || value.is_null()),
            "{key} expects {section}.{field}.HOST.REPO with {}",
            spec.expected
        );
        ensure!(
            value.is_null() || schema::host_repo_value(section, field, true, value),
            "{key} expects a map of repository names to {}",
            spec.expected
        );
        return Ok(None);
    };
    ensure!(
        hub::is_host(host),
        "{key} needs a host name before the repository"
    );
    ensure!(
        hub::is_repo(repo),
        "{key} needs a repository name after the host"
    );
    ensure!(
        value.is_null() || schema::host_repo_value(section, field, false, value),
        "{key} expects {}",
        spec.expected
    );
    Ok(Some((host, repo)))
}

/// One figure of the lander's service, within the limits of the schema.
fn lander_figure(doc: &mut Value, name: &str, value: &Value) -> Result<()> {
    let figure = schema::sections()["lander"]["properties"]["figures"]["properties"]
        .get(name)
        .with_context(|| format!("unknown field in lander.figures: {name}"))?;
    if value.is_null() {
        if let Some(figures) = doc.pointer_mut("/lander/figures") {
            replace(figures, name, value);
        }
        return Ok(());
    }
    ensure!(
        schema::section("lander", &json!({"figures":{(name):value}})),
        "lander.figures.{name} takes an integer from {} to {}",
        figure["minimum"],
        figure["maximum"]
    );
    replace(&mut doc["lander"]["figures"], name, value);
    Ok(())
}
fn write(
    doc: &mut Value,
    key: &str,
    value: &Value,
    deploy: bool,
    name: Option<&str>,
) -> Result<()> {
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
    ensure!(
        section != "flow" || sub.is_none(),
        "set flow as a whole list"
    );
    ensure!(
        section != "waivers" || sub.is_some() || value.is_null(),
        "use waivers.ID"
    );
    if section == "lander" {
        let Some(sub) = sub else {
            operating::check_fields(shape, value, key)?;
            replace(doc, section, value);
            return Ok(());
        };
        let (field, name) = sub
            .split_once('.')
            .filter(|(field, _)| {
                matches!(
                    *field,
                    "batch" | "group_conflict" | "review_wait" | "compile_ahead" | "figures"
                )
            })
            .context("use lander.batch.REPO or lander.group_conflict.REPO, lander.review_wait.REPO or lander.compile_ahead.REPO; figures use lander.figures.FIELD")?;
        if field == "figures" {
            return lander_figure(doc, name, value);
        }
        ensure!(hub::is_repo(name), "invalid repository in lander.{field}");
        if field == "compile_ahead" && !value.is_null() {
            operating::check_fields(
                &shape["properties"]["compile_ahead"]["additionalProperties"],
                value,
                key,
            )?;
            ensure!(
                schema::section("lander", &json!({"compile_ahead":{(name):value}})),
                "invalid lander.compile_ahead.{name}: expected \"off\" or a complete compile_ahead entry"
            );
        }
    }
    let operating = operating::SECTIONS.contains(&section);
    let Some(sub) = sub else {
        // With no hold to clear, the section stays as it is, also in form.
        if section == KEY && value.is_null() && holds(doc)?.holds.is_empty() {
            return Ok(());
        }
        if operating {
            operating::check_fields(shape, value, key)?;
        }
        replace(doc, section, value);
        return Ok(());
    };
    if section == KEY {
        return one_hold(doc, sub, value, deploy, name);
    }
    if operating
        && shape["properties"].get(sub).is_some()
        && shape["properties"][sub]
            .get("additionalProperties")
            .is_none()
    {
        operating::check_fields(&shape["properties"][sub], value, key)?;
        if !value.is_null() || doc.get(section).is_some() {
            replace(&mut doc[section], sub, value);
        }
        return Ok(());
    }
    let (field, k) = if shape.get("additionalProperties").is_some() {
        (None, sub)
    } else {
        let (f, k) = sub.split_once('.').with_context(|| {
            if host_repo_field(section, sub).is_some() {
                format!("{key} expects {key}.HOST.REPO")
            } else {
                "expected a map field and key".into()
            }
        })?;
        ensure!(
            shape["properties"][f].get("additionalProperties").is_some(),
            "not a map field"
        );
        (Some(f), k)
    };
    let pair = match field {
        Some(f) => host_repo_key(section, f, key, k, value)?,
        None => None,
    };
    if value.is_null()
        && (doc.get(section).is_none() || field.is_some_and(|f| doc[section].get(f).is_none()))
    {
        return Ok(());
    }
    if operating && let Some(field) = field {
        operating::check_fields(
            &shape["properties"][field]["additionalProperties"],
            value,
            key,
        )?;
    }
    let mut map = &mut doc[section];
    if let Some(f) = field {
        map = &mut map[f];
    }
    if let Some((host, repo)) = pair {
        if value.is_null() && map.get(host).is_none() {
            return Ok(());
        }
        replace(&mut map[host], repo, value);
        if map[host].as_object().is_none_or(|v| v.is_empty()) {
            replace(map, host, &Value::Null);
        }
        return Ok(());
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

/// What a row of [`SETTERS`] limits, as its readers see it: screen rules typed, with
/// their defaults, the bridge hosts with their seats as sets, and the owner-only actions
/// with their default.
fn view(row: &str, doc: &Value, now: Time) -> Value {
    match row {
        // An empty reviewer group is a valid named selector. Never prune it.
        "review" => doc[row].clone(),
        // An absent section has other defaults than an empty one (design/v3/hosts.md).
        "hosts" => prune(&doc[row]),
        "waivers" => waiver::unexpired(&doc[row], now),
        "screen_rules" => effective(screen_rules(doc.get(row)).as_ref().or(doc.get(row))),
        "fleet.bridge_hosts" => {
            let hosts = &doc["fleet"]["bridge_hosts"];
            let sets = serde_json::from_value::<BTreeMap<String, BTreeSet<String>>>(hosts.clone());
            effective(Some(&sets.map_or_else(|_| hosts.clone(), |m| json!(m))))
        }
        "fleet.owner_only" => match &doc["fleet"]["owner_only"] {
            Value::Null => json!(crate::fleet::default_owner_only()),
            v => v.clone(),
        },
        // An empty list may switch off an operating feature.
        _ if operating::SECTIONS.contains(&row) => prune(&doc[row]),
        _ => effective(Some(&field(doc, row))),
    }
}

/// The value at a row's path: for `*`, of each name of the map.
fn field(v: &Value, path: &str) -> Value {
    let (name, rest) = path
        .split_once('.')
        .map_or((path, None), |(n, r)| (n, Some(r)));
    let within = |v: &Value| rest.map_or_else(|| v.clone(), |rest| field(v, rest));
    match v.as_object() {
        Some(map) if name == "*" => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), within(v))).collect())
        }
        _ => within(&v[name]),
    }
}

/// Field edits, whole-section replacements and reverts must leave what their asker may
/// not set as it was, as its readers see it.
pub fn authorize_change(m: &Message, old: &Value, doc: &Value, now: Time) -> Result<()> {
    let asker = asker(m)?;
    let operating = operating::SECTIONS.iter().map(|&row| (row, setters(row)));
    for (row, may) in SETTERS.into_iter().chain(operating) {
        let allowed = asker.is_some_and(|a| may.contains(&a));
        if !allowed && view(row, old, now) != view(row, doc, now) {
            return Err(refusal(m, row, may));
        }
    }
    if asker == Some(Controller) && old.get(KEY) != doc.get(KEY) {
        // Deploy reboots the host for a restart hold, whoever wrote it, and may clear only
        // its own: one under another name would hold the host for good.
        let current = holds(old)?.holds;
        let added = |h: &Hold| h.restart == Some(true) && !current.contains(h);
        if holds(doc)?.holds.iter().any(added) {
            return Err(refusal(m, "a restart hold", &[Owner, Operator]));
        }
    }
    Ok(())
}

/// Explicit `"off"` stops compile ahead without needing a lander answer (contracts/README.md).
/// Enabling, changing to an entry, or removing an override exposes a service default and does.
fn compile_ahead_needs_lander(old: &Value, new: &Value) -> bool {
    if old == new {
        return false;
    }
    if (!old.is_null() && !old.is_object()) || (!new.is_null() && !new.is_object()) {
        return true;
    }
    let old_map = old.as_object();
    let new_map = new.as_object();
    let repos: BTreeSet<&str> = old_map
        .into_iter()
        .flatten()
        .chain(new_map.into_iter().flatten())
        .map(|(k, _)| k.as_str())
        .collect();
    repos.into_iter().any(|repo| {
        let before = old_map.and_then(|m| m.get(repo));
        let after = new_map.and_then(|m| m.get(repo));
        before != after && after != Some(&Value::String("off".into()))
    })
}

/// The event lacks only the revision, which is assigned by the bucket.
pub fn plan(old: &Value, m: &Message, reverted: Option<Value>) -> Result<(Value, Value)> {
    let b = &m.body;
    let key = b["key"].as_str();
    let name = controller_name(m);
    let name = name.as_deref();
    let mut doc = reverted.unwrap_or_else(|| old.clone());
    if let Some(k) = key {
        write(&mut doc, k, &b["value"], m.env.sender == "deploy", name)?;
    }
    ensure!(
        ["train_repositories", "group_proof"]
            .iter()
            .all(|field| old["lander"][field] == doc["lander"][field])
            && !compile_ahead_needs_lander(
                &old["lander"]["compile_ahead"],
                &doc["lander"]["compile_ahead"],
            ),
        "changes to lander train membership or compile modes need the active lander's answer"
    );
    let mut event = json!({"request":m.env.id,"by":b["by"],"reason":b["reason"]});
    if let Some(name) = name {
        event["by"] = json!(name);
    }
    if let Some(t) = b.get("thread") {
        event["thread"] = t.clone();
    }
    if b["tapped"] == true {
        event["tapped"] = json!(true);
    }
    if key.is_none() || key == Some(KEY) {
        let changes = restore(old, &mut doc, name)?;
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
