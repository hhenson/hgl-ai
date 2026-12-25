//! `hgl-ai release override WAY ITEM --reason "..." [--thread ID] [--id ID] [--wait 5m]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.release.override`. The words are checked before the hub is reached.

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply,
    clock::whole_second_up,
    command::{Done, Usage, WithValue},
    hub::is_id,
    way::{SKIP, State, UNSKIP},
};
use serde_json::{Value, json};

use crate::{command::duration, schema};

/// The major version of `override.release` that the unit reads.
pub const VERSION: u32 = 2;
const WAYS: [&str; 2] = [SKIP, UNSKIP];
/// Those that need the question to the owner, or a check after publication.
const LATER: [&str; 2] = ["publish", "settle"];

const TEXT: &str = "usage: hgl-ai release override <skip|unskip> MESSAGE --reason REASON \
[--thread ID] [--id ID] [--wait 5m]";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// One override as the operator typed it, checked and not sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Order {
    pub body: Value,
    pub id: Option<String>,
    /// How long the service has to answer.
    pub wait: Duration,
}

/// The unit's ways: `hgl-ai release override` alone.
pub fn list() -> Done {
    Done::new(json!(WAYS), format!("{TEXT}\n"))
}

/// Read the words after `override`.
pub fn parse(words: &[&str]) -> Result<Order> {
    let [way, rest @ ..] = words else {
        return Err(usage("override needs a way"));
    };
    if LATER.contains(way) {
        return Err(usage(format!(
            "this version does not serve `{way}` yet (hgl-ai#4357)"
        )));
    }
    if !WAYS.contains(way) {
        return Err(usage(format!("{way:?} is not a way of release")));
    }
    let [message, options @ ..] = rest else {
        return Err(usage(format!("{way} needs a message")));
    };
    if !is_id(message) {
        return Err(usage(format!("{message:?} is not a message id")));
    }
    let (mut reason, mut thread, mut id, mut wait) = (None, None, None, None);
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        let slot = match *flag {
            "--reason" => &mut reason,
            "--thread" => &mut thread,
            "--id" => &mut id,
            "--wait" => &mut wait,
            _ => return Err(usage(format!("unexpected argument {flag:?}"))),
        };
        let value = options.next();
        let value = value.ok_or_else(|| usage(format!("{flag} needs a value")))?;
        if slot.replace(*value).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
    }
    let reason = reason.filter(|r| !r.trim().is_empty());
    let reason = reason.ok_or_else(|| usage("an override needs --reason"))?;
    if let Some(id) = id.filter(|id| !is_id(id)) {
        return Err(usage(format!("--id {id:?} is not a request id")));
    }
    let wait = match wait {
        None => Duration::minutes(5),
        Some(given) => duration(given).map_err(usage)?,
    };
    let mut body = json!({ "way": way, "item": { "id": message }, "reason": reason });
    if let Some(thread) = thread {
        body["thread"] = json!(thread);
    }
    if !schema::accepts(&format!("override.release.v{VERSION}"), &body) {
        return Err(usage(
            "the reason is too long, or --thread is no thread of the owner's",
        ));
    }
    let id = id.map(str::to_owned);
    Ok(Order { body, id, wait })
}

/// Send it as `hub`'s identity, which has to be the operator's, and wait for the answer.
pub async fn send(hub: &dyn Hub, order: &Order) -> Result<Done> {
    let mut draft = Draft::new("req.release.override", order.body.clone()).v(VERSION);
    if let Some(id) = &order.id {
        draft = draft.id(id);
    }
    let until = whole_second_up(hub.clock().now() + order.wait);
    let (id, reply) = match hub.request(draft, until).await? {
        Answer::Reply(m) => Reply::of(&m.body).context("the answer is no reply")?,
        Answer::NoAnswer { id } => {
            bail!("no answer to {id}, so its outcome is not known: ask again with --id {id}")
        }
    };
    let word = |key: &Value| key.as_str().unwrap_or_default().to_owned();
    let what = format!(
        "{} {}",
        word(&order.body["way"]),
        word(&order.body["item"]["id"])
    );
    let value = reply.body(&id);
    let state = match reply.state {
        State::Refused => {
            let reason = reply.with_reason().reason.unwrap_or_default();
            let why = anyhow!("{what} refused: {reason} ({id})");
            return Err(WithValue::new(why, value).into());
        }
        State::Done => "done",
        State::Accepted => "accepted, its record follows",
    };
    Ok(Done::new(value, format!("{what}: {state} ({id})\n")))
}
