//! `hgl-ai usage show|label|forget`, moved from v2 `crates/hgl-ai/src/cmd/usage.rs`, and
//! `override`, which is v3's.
//! `collect` belongs to the bridge and seat adaptors.

use anyhow::{Result, anyhow};
use hgl_ai_kit::{
    Hub,
    command::{Done, Usage, WithValue},
};
use serde_json::json;

use crate::display;
use crate::record::{check_account, check_label};
use crate::store;
use crate::way;

const USAGE_TEXT: &str =
    "usage: hgl-ai usage <serve|show [--all]|label ACCOUNT LABEL|forget ACCOUNT|override ...>";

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
        ["show"] => show(hub, false).await,
        ["show", "--all"] => show(hub, true).await,
        ["label", account, label] => set_label(hub, account, label).await,
        ["forget", account] => forget(hub, account).await,
        ["override"] => Ok(way::list()),
        ["override", rest @ ..] => way::parse(rest)?.send(hub).await,
        _ => Err(Usage(USAGE_TEXT.into()).into()),
    }
}

async fn show(hub: &dyn Hub, all: bool) -> Result<Done> {
    let (mut records, unreadable) = store::read_all(hub).await?;
    let now = hub.clock().now();
    let total = records.len();
    if !all {
        records.retain(|r| display::stale(r, now).is_none());
    }
    let mut text = if total == 0 {
        "no usage records\n".to_owned()
    } else if records.is_empty() {
        "every usage record is replaced or not seen; `hgl-ai usage show --all` lists them\n"
            .to_owned()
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
    let mut gone = store::forget_account(hub, account).await?;
    let dropped = store::drop_unreadable(hub, account).await?;
    gone.extend(dropped.keys().cloned());
    if gone.is_empty() {
        let text = format!("no usage record of {account}\n");
        let value = json!({ "account": account, "forgotten": [] });
        return Err(
            WithValue::new(anyhow!("no usage record of {account}"), value)
                .text(text)
                .into(),
        );
    }
    let text = format!("{account} forgotten: {}\n", gone.join(", "));
    let mut value = json!({ "account": account, "forgotten": gone });
    if !dropped.is_empty() {
        // Nothing else keeps what an unreadable record held.
        value["dropped"] = json!(dropped);
    }
    Ok(Done::new(value, text))
}
