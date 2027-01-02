//! A stall for each overdue `wait.v1` record, whichever unit holds it
//! (`contracts/README.md`, "One record for each wait").

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use futures::future::join_all;
use hgl_ai_kit::wait::{self, Debtor, Item, Limits, Overdue, Wait};
use hgl_ai_kit::{About, Hub, key_token};
use serde_json::json;

use crate::buckets::LAYOUT;
use crate::stall::{Stall, limit_secs, single_line};

/// How many records of one unit are read at once, where the hub gives no batch.
const READS: usize = 32;

/// The records by the unit that holds them.
pub(crate) type Records = BTreeMap<String, Vec<Wait>>;

pub(crate) fn prefix(unit: &str) -> String {
    format!("doc.{unit}.wait.")
}

/// The records of every unit that has a bucket. A unit whose records cannot be listed is a
/// fault under its prefix, and its incidents stay as they are.
pub(crate) async fn read(hub: &dyn Hub, faults: &mut BTreeMap<String, String>) -> Records {
    let units = LAYOUT.iter().filter(|(_, bucket)| **bucket);
    let lists = units.map(|(unit, _)| async move { (unit, wait::list(hub, unit, READS).await) });
    let mut records = Records::new();
    for (unit, list) in join_all(lists).await {
        match list {
            Ok(waits) => {
                records.insert(unit.clone(), waits);
            }
            Err(e) => {
                faults.insert(prefix(unit), e.to_string());
            }
        }
    }
    records
}

/// The watcher does not know a unit's open items, so it gives none and finds no `Unnamed`.
pub(crate) fn evaluate(records: &Records, limits: &Limits, now: DateTime<Utc>) -> Vec<Stall> {
    let mut stalls = Vec::new();
    for (unit, waits) in records {
        for due in wait::overdue(&[], waits, limits, now) {
            let (cause, wait, limit) = match due {
                Overdue::Unnamed(_) => continue,
                Overdue::Late(wait) => ("late", wait, limit_secs("wait.grace", limits.grace)),
                Overdue::Old(wait) => {
                    let (row, age) = match limits.oldest.get(&wait.on) {
                        Some(age) => (wait.on.as_str(), *age),
                        None => ("default", limits.oldest_default),
                    };
                    let limit = limit_secs(&format!("wait.oldest.{row}"), age);
                    ("old", wait, limit)
                }
            };
            stalls.push(stall(unit, cause, &wait, limit));
        }
    }
    stalls
}

fn stall(unit: &str, cause: &str, wait: &Wait, limit: serde_json::Value) -> Stall {
    let item = item_key(&wait.item);
    let mut body = json!(wait);
    if let Some(fields) = body.as_object_mut() {
        fields.retain(|name, _| name != "then" && name != "tries");
    }
    body["kind"] = json!("wait_overdue");
    body["unit"] = json!(unit);
    body["cause"] = json!(cause);
    body["limit"] = limit;
    let text = |name: &str| body[name].as_str().unwrap_or_default();
    let mut summary = format!(
        "{unit} {item} waits on {} since {}, due {}, owed by {}: {}",
        wait.on,
        text("since"),
        text("until"),
        debtor(&wait.owed_by),
        wait.says
    );
    if let Some(way) = &wait.way {
        summary = format!("{summary} Way out: {}", single_line(way, 1000));
    }
    Stall::simple(
        format!("wait:{unit}:{item}"),
        about(&wait.item),
        body,
        summary,
    )
}

/// The item's part of its document's name, as the kit writes it. One of a kind that this
/// program does not know has its whole value as the token.
fn item_key(item: &Item) -> String {
    let token = |part: &str| key_token(part).unwrap_or_else(|_| "other".to_owned());
    match item {
        Item::Task { repo, issue } => format!("task.{}.{issue}", token(repo)),
        Item::Pull { repo, pr } => format!("pull.{}.{pr}", token(repo)),
        Item::Message { id } => format!("message.{}", token(id)),
        Item::Pass { repo } => format!("pass.{}", token(repo)),
        Item::Other(value) => token(&value.to_string()),
    }
}

fn about(item: &Item) -> Option<About> {
    let (repo, issue, pr) = match item {
        Item::Task { repo, issue } => (repo, Some(*issue), None),
        Item::Pull { repo, pr } => (repo, None, Some(*pr)),
        Item::Pass { repo } => (repo, None, None),
        Item::Message { .. } | Item::Other(_) => return None,
    };
    Some(About {
        repo: Some(repo.clone()),
        issue,
        pr,
        ..About::default()
    })
}

fn debtor(debtor: &Debtor) -> String {
    match debtor {
        Debtor::Unit { name, .. } => name.clone(),
        Debtor::Seat(seat) => seat.key().unwrap_or_else(|_| "a seat".to_owned()),
        Debtor::Owner => "the owner".to_owned(),
        Debtor::Operator => "the operator".to_owned(),
        Debtor::Other(_) => "other".to_owned(),
    }
}
