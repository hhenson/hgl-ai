//! `hgl-ai usage show|seats|task|label|forget`, and `override`, which is v3's.
//! `collect` belongs to the bridge and seat adaptors.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
use hgl_ai_kit::command::{Done, Usage, WithValue};
use hgl_ai_kit::hub::{is_host, is_repo, is_seat};
use hgl_ai_kit::{Hub, Seat, key_token, read_key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::display::{self, SeatSummary, TaskStatementView};
use crate::record::{Runtime, check_account, check_label};
use crate::schema;
use crate::store;
use crate::task::{Task, TaskUsage, Tokens};
use crate::way;

const SEAT_PREFIX: &str = "doc.usage.seat.";
const SEAT_CONTROL_PREFIX: &str = "doc.usage.seat.control.";
const USAGE_TEXT: &str = "usage: hgl-ai usage <serve|show [--all] [--runtime RUNTIME] \
[--host HOST]|seats [SEAT]|task REPO#N|label ACCOUNT LABEL|forget ACCOUNT|override ...>";

fn usage_err(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{USAGE_TEXT}")).into()
}

fn bad_seat(seat: &str, err: impl std::fmt::Display) -> anyhow::Error {
    usage_err(format!("invalid seat {seat:?}: {err}"))
}

fn fail_with(why: String, value: Value, text: String) -> anyhow::Error {
    WithValue::new(anyhow!("{why}"), value).text(text).into()
}

/// Whether `args` start the service: no words at all, or `serve`. The front passes its
/// group word on, and that word alone is a usage error.
pub fn serves(args: &[String]) -> Result<bool> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["serve"] | ["usage", "serve"] => Ok(true),
        ["usage"] => Err(Usage(USAGE_TEXT.into()).into()),
        _ => Ok(false),
    }
}

pub async fn run(hub: &dyn Hub, args: &[String]) -> Result<Done> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let args = args.strip_prefix(&["usage"]).unwrap_or(&args);
    match args {
        ["show", rest @ ..] => show(hub, parse_show_filter(rest)?).await,
        ["seats", rest @ ..] => seats(hub, parse_seat_arg(rest)?).await,
        ["task", rest @ ..] => task(hub, parse_task_arg(rest)?).await,
        ["label", account, label] => set_label(hub, account, label).await,
        ["forget", account] => forget(hub, account).await,
        ["override"] => Ok(way::list()),
        ["override", rest @ ..] => way::parse(rest)?.send(hub).await,
        _ => Err(Usage(USAGE_TEXT.into()).into()),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ShowFilter {
    all: bool,
    runtime: Option<Runtime>,
    host: Option<String>,
}

fn take_option_value<'a, 'b>(
    flag: &str,
    inline: Option<&'b str>,
    tail: &'a [&'b str],
) -> Result<(&'b str, &'a [&'b str])> {
    if let Some(value) = inline {
        Ok((value, tail))
    } else if let [value, next @ ..] = tail {
        Ok((*value, next))
    } else {
        Err(usage_err(format!("{flag} needs a value")))
    }
}

fn parse_show_filter(args: &[&str]) -> Result<ShowFilter> {
    let mut filter = ShowFilter::default();
    let mut rest = args;
    while let [arg, tail @ ..] = rest {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (*arg, None),
        };
        match flag {
            "--all" if inline.is_none() => {
                if filter.all {
                    return Err(usage_err("--all is given twice"));
                }
                filter.all = true;
                rest = tail;
            }
            "--runtime" => {
                let (value, next) = take_option_value(flag, inline, tail)?;
                if filter.runtime.is_some() {
                    return Err(usage_err("--runtime is given twice"));
                }
                filter.runtime = Some(value.parse::<Runtime>().map_err(usage_err)?);
                rest = next;
            }
            "--host" => {
                let (value, next) = take_option_value(flag, inline, tail)?;
                if filter.host.is_some() {
                    return Err(usage_err("--host is given twice"));
                }
                if !is_host(value) {
                    return Err(usage_err(format!("invalid host {value:?}")));
                }
                filter.host = Some(value.to_owned());
                rest = next;
            }
            _ => return Err(usage_err(format!("unexpected argument {arg:?}"))),
        }
    }
    Ok(filter)
}

fn parse_seat_arg<'a>(args: &[&'a str]) -> Result<Option<&'a str>> {
    match args {
        [] => Ok(None),
        [seat] if is_seat(seat) => Ok(Some(*seat)),
        [seat] => Err(usage_err(format!("invalid seat {seat:?}"))),
        _ => Err(usage_err("seats takes at most one SEAT")),
    }
}

fn parse_task_arg(args: &[&str]) -> Result<Task> {
    let [raw] = args else {
        return Err(usage_err("task needs one issue, REPO#N"));
    };
    raw.split_once('#')
        .filter(|(repo, n)| {
            is_repo(repo)
                && !n.is_empty()
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
        .and_then(|(repo, n)| {
            let issue = n.parse::<u64>().ok().filter(|&i| i > 0)?;
            Some(Task {
                repo: repo.to_owned(),
                issue,
            })
        })
        .ok_or_else(|| usage_err(format!("{raw:?} is not a task, expected REPO#N")))
}

async fn show(hub: &dyn Hub, filter: ShowFilter) -> Result<Done> {
    let (mut records, mut unreadable) = store::read_all(hub).await?;
    let now = hub.clock().now();
    let filtered = filter.runtime.is_some() || filter.host.is_some();
    if let Some(runtime) = filter.runtime {
        records.retain(|r| r.runtime == runtime);
        let prefix = format!("{runtime}.");
        unreadable.retain(|key| key.starts_with(&prefix));
    }
    if let Some(host) = &filter.host {
        records.retain(|r| r.host == *host);
    }
    let total = records.len();
    if !filter.all {
        records.retain(|r| display::stale(r, now).is_none());
    }
    let mut text = if total == 0 {
        if filtered {
            "no matching usage records\n".to_owned()
        } else {
            "no usage records\n".to_owned()
        }
    } else if records.is_empty() {
        let subject = if filtered {
            "every matching usage record"
        } else {
            "every usage record"
        };
        format!("{subject} is replaced or not seen; `hgl-ai usage show --all` lists them\n")
    } else {
        display::table(&records, now)
    };
    for key in &unreadable {
        text.push_str(&format!(
            "{key}: its record cannot be read: {}\n",
            way::past_unreadable(key)
        ));
    }
    let mut items = Vec::with_capacity(records.len());
    for r in &records {
        let mut v = serde_json::to_value(r)?;
        if let Some(state) = display::stale(r, now) {
            v["state"] = json!(state.word());
        }
        if let Some(bs) = v["buckets"].as_array_mut() {
            for (b, rb) in bs.iter_mut().zip(&r.buckets) {
                b["hours_to_reset"] = json!(display::hours_to(rb.resets_at.as_deref(), now));
            }
        }
        items.push(v);
    }
    let mut value = json!({ "records": items });
    if !unreadable.is_empty() {
        value["unreadable"] = json!(unreadable);
    }
    Ok(Done::new(value, text))
}

fn seat_doc_matches(name: &str, seat: &str) -> bool {
    let Ok(token) = key_token(seat) else {
        return false;
    };
    name == format!("{SEAT_CONTROL_PREFIX}{token}") || name == format!("{SEAT_PREFIX}{token}")
}

fn parse_seat_doc(name: &str, value: Value) -> Result<(SeatSummary, Value)> {
    if !schema::accepts("doc.usage.seat.v1", &value) {
        bail!("{name} does not match doc.usage.seat.v1");
    }
    let summary: SeatSummary = serde_json::from_value(value.clone())?;
    if !seat_doc_matches(name, &summary.seat) {
        bail!("{name} holds the record of {}", summary.seat);
    }
    if let Some(last) = &summary.last
        && last.seat != summary.seat
    {
        bail!("{name} has last.seat {} for {}", last.seat, summary.seat);
    }
    if let Err(why) = summary.total_turns() {
        bail!("{name}: {why}");
    }
    Ok((summary, value))
}

async fn seats(hub: &dyn Hub, named: Option<&str>) -> Result<Done> {
    let now = hub.clock().now();
    if let Some(seat) = named {
        let parts = Seat::Control {
            name: seat.to_owned(),
        };
        let control_key = parts.key().map_err(|e| bad_seat(seat, e))?;
        let primary = format!("{SEAT_PREFIX}{control_key}");
        let doc = match hub.doc_get(&primary).await? {
            Some(doc) => Some((primary, doc)),
            None => {
                let token = key_token(seat).map_err(|e| bad_seat(seat, e))?;
                let fallback = format!("{SEAT_PREFIX}{token}");
                hub.doc_get(&fallback).await?.map(|doc| (fallback, doc))
            }
        };
        let Some((name, doc)) = doc else {
            let why = format!("no seat usage record for {seat}");
            let text = format!("{why}\n");
            let value = json!({ "seat": seat });
            return Err(fail_with(why, value, text));
        };
        let Ok((summary, raw)) = parse_seat_doc(&name, doc.value) else {
            let key = name.strip_prefix(SEAT_PREFIX).unwrap_or(&name);
            let why = format!("{name} cannot be read");
            let text = format!("{key}: its record cannot be read\n");
            let value = json!({ "seat": seat, "unreadable": [key] });
            return Err(fail_with(why, value, text));
        };
        let text = display::seats_table(std::slice::from_ref(&summary), now, true);
        return Ok(Done::new(json!({ "seats": [raw] }), text));
    }

    let mut by_seat: BTreeMap<String, (bool, SeatSummary, Value)> = BTreeMap::new();
    let mut broken_control: BTreeSet<String> = BTreeSet::new();
    let mut unreadable = Vec::new();
    for name in hub.doc_keys(SEAT_PREFIX).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let is_control = name.starts_with(SEAT_CONTROL_PREFIX);
        match parse_seat_doc(&name, doc.value) {
            Ok((summary, raw)) => {
                let seat_name = summary.seat.clone();
                if is_control || !by_seat.contains_key(&seat_name) {
                    by_seat.insert(seat_name, (is_control, summary, raw));
                }
            }
            Err(_) => {
                let key = name.strip_prefix(SEAT_PREFIX).unwrap_or(&name);
                unreadable.push(key.to_owned());
                if let Some(token) = name.strip_prefix(SEAT_CONTROL_PREFIX)
                    && let Ok(seat_name) = read_key_token(token)
                {
                    broken_control.insert(seat_name);
                }
            }
        }
    }
    for seat_name in &broken_control {
        by_seat.remove(seat_name);
    }
    unreadable.sort();

    let summaries: Vec<SeatSummary> = by_seat.values().map(|(_, s, _)| s.clone()).collect();
    let items: Vec<Value> = by_seat.into_values().map(|(_, _, raw)| raw).collect();
    let mut text = if summaries.is_empty() {
        "no seat usage records\n".to_owned()
    } else {
        display::seats_table(&summaries, now, false)
    };
    for key in &unreadable {
        text.push_str(&format!("{key}: its record cannot be read\n"));
    }
    let mut value = json!({ "seats": items });
    if !unreadable.is_empty() {
        value["unreadable"] = json!(unreadable);
    }
    Ok(Done::new(value, text))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictBound {
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictWork {
    #[serde(default)]
    bound: Option<StrictBound>,
    #[serde(default)]
    runs: BTreeMap<String, Tokens>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictTaskUsage {
    #[serde(default)]
    workers: BTreeMap<String, BTreeMap<u64, StrictWork>>,
    #[serde(default)]
    control: BTreeMap<String, BTreeMap<String, Tokens>>,
}

fn validate_task_doc(task: &Task, value: &Value) -> Result<()> {
    let has_known_shape = value
        .as_object()
        .is_some_and(|m| m.contains_key("workers") || m.contains_key("control"));
    if !has_known_shape {
        bail!("missing task usage fields");
    }
    let strict: StrictTaskUsage = serde_json::from_value(value.clone())?;
    for (role, bindings) in &strict.workers {
        let worker = Seat::Worker {
            role: role.clone(),
            repo: task.repo.clone(),
            issue: task.issue,
        };
        if worker.check().is_err() {
            bail!("invalid worker role {role:?}");
        }
        for (&number, work) in bindings {
            if number == 0 {
                bail!("binding number must be 1 or more");
            }
            if let Some(bound) = &work.bound {
                let mut bound_val = serde_json::to_value(bound)?;
                bound_val["number"] = json!(number);
                if !schema::accepts("binding.v1", &bound_val)
                    || (role == "pin") != bound.account.is_none()
                {
                    bail!("invalid binding {number} for {role}");
                }
            }
            for event in work.runs.keys() {
                if event.is_empty() {
                    bail!("empty run id");
                }
            }
        }
    }
    for (name, runs) in &strict.control {
        let topic = Seat::Topic {
            name: name.clone(),
            repo: task.repo.clone(),
            issue: task.issue,
        };
        if topic.check().is_err() {
            bail!("invalid control seat {name:?}");
        }
        for event in runs.keys() {
            if event.is_empty() {
                bail!("empty run id");
            }
        }
    }
    Ok(())
}

async fn task(hub: &dyn Hub, task: Task) -> Result<Done> {
    let label = format!("{}#{}", task.repo, task.issue);
    let name = task.doc_name()?;
    let Some(doc) = hub.doc_get(&name).await? else {
        let why = format!("no usage record for task {label}");
        let text = format!("{why}\n");
        let value = json!({ "task": task });
        return Err(fail_with(why, value, text));
    };
    let unreadable_err = || {
        let why = format!("{name} cannot be read");
        let text = format!("{name}: its record cannot be read\n");
        let value = json!({ "task": task, "unreadable": [name] });
        fail_with(why, value, text)
    };
    if validate_task_doc(&task, &doc.value).is_err() {
        return Err(unreadable_err());
    }
    let Ok(usage) = serde_json::from_value::<TaskUsage>(doc.value) else {
        return Err(unreadable_err());
    };
    let statement = match usage.statement(&task) {
        Ok(Some(statement)) => statement,
        Ok(None) => {
            let text = format!("no counted usage for task {label}\n");
            let value = json!({ "task": task, "cost": null, "workers": [] });
            return Ok(Done::new(value, text));
        }
        Err(_) => return Err(unreadable_err()),
    };
    if !schema::accepts("evt.usage.cost.v1", &statement) {
        return Err(unreadable_err());
    }
    let Ok(view) = serde_json::from_value::<TaskStatementView>(statement.clone()) else {
        return Err(unreadable_err());
    };
    let text = display::task_table(&view);
    Ok(Done::new(statement, text))
}

async fn set_label(hub: &dyn Hub, account: &str, raw_label: &str) -> Result<Done> {
    check_account(account)?;
    let label = Some(raw_label.trim()).filter(|l| !l.is_empty());
    if let Some(l) = label {
        check_label(l)?;
    }
    store::write_label(hub, account, label).await?;
    let text = match label {
        Some(l) => format!("{account} labelled {l}\n"),
        None => format!("{account} unlabelled\n"),
    };
    Ok(Done::new(
        json!({ "account": account, "label": label }),
        text,
    ))
}

async fn forget(hub: &dyn Hub, account: &str) -> Result<Done> {
    check_account(account)?;
    let gone = store::forget_account(hub, account).await?;
    if gone.is_empty() {
        let why = format!("no usage record of {account}");
        let text = format!("{why}\n");
        let value = json!({ "account": account, "forgotten": [] });
        return Err(fail_with(why, value, text));
    }
    let text = format!("{account} forgotten: {}\n", gone.join(", "));
    Ok(Done::new(
        json!({ "account": account, "forgotten": gone }),
        text,
    ))
}
