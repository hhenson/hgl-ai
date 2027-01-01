//! `hgl-ai slack override skip|unskip MESSAGE --reason "..." [--thread ID] [--id ID]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.slack.override`. After the console unit's `way.rs`.

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Override, Reply, State,
    command::{Done, Usage, WithValue},
    hub::is_id,
    way::{SKIP, UNSKIP},
};
use serde_json::{Value, json};

const WAYS: [&str; 2] = [SKIP, UNSKIP];
/// How long the command waits for the answer, as the other units' do.
const WAIT: Duration = Duration::minutes(5);

const TEXT: &str = "usage: hgl-ai slack override <skip|unskip> MESSAGE \
--reason REASON [--thread ID] [--id ID]";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// One override as the operator typed it, checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    way: &'static str,
    message: String,
    id: Option<String>,
    body: Value,
}

/// The unit's ways: `hgl-ai slack override` alone.
pub fn list() -> Done {
    Done::new(json!(WAYS), WAYS.join("\n") + "\n")
}

/// Read the arguments after `override`.
pub fn parse(args: &[&str]) -> Result<Order> {
    let [way, message, options @ ..] = args else {
        return Err(usage("override needs a way and a message"));
    };
    let Some(way) = WAYS.into_iter().find(|w| w == way) else {
        return Err(usage(format!("{way:?} is not a way of slack")));
    };
    if !is_id(message) {
        return Err(usage(format!("{message:?} is not a message id")));
    }
    let (mut reason, mut thread, mut id) = (None, None, None);
    let mut rest = options;
    while let [flag, tail @ ..] = rest {
        let slot = match *flag {
            "--reason" => &mut reason,
            "--thread" => &mut thread,
            "--id" => &mut id,
            _ => return Err(usage(format!("unexpected argument {flag:?}"))),
        };
        let [value, tail @ ..] = tail else {
            return Err(usage(format!("{flag} needs a value")));
        };
        if slot.replace((*value).to_owned()).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    let reason = reason
        .filter(|r| !r.trim().is_empty())
        .ok_or_else(|| usage("an override needs --reason"))?;
    if let Some(id) = id.as_deref().filter(|id| !is_id(id)) {
        return Err(usage(format!("--id {id:?} is not a request id")));
    }
    let mut body = json!({ "way": way, "item": { "id": message }, "reason": reason });
    if let Some(thread) = thread {
        body["thread"] = json!(thread);
    }
    // `override.v1`'s own rules, such as the thread's length.
    serde_json::from_value::<Override>(body.clone())?
        .check()
        .map_err(usage)?;
    Ok(Order {
        way,
        message: (*message).to_owned(),
        id,
        body,
    })
}

impl Order {
    /// The request's body, `override.v1`.
    pub fn body(&self) -> &Value {
        &self.body
    }

    /// Send it as `hub`'s identity, which has to be the operator's, and wait for the answer.
    pub async fn send(&self, hub: &dyn Hub) -> Result<Done> {
        let mut draft = Draft::new("req.slack.override", self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        let rules = crate::rules::Reader::default().read(hub, None).await;
        let wait = rules
            .wait
            .map_or(WAIT, |seconds| Duration::seconds(i64::from(seconds.get())));
        let until = hub.clock().now() + wait;
        let (id, reply) = match hub.request(draft, until).await? {
            Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?,
            Answer::NoAnswer { id } => {
                bail!("no answer to {id}, so its outcome is not known: ask again with --id {id}")
            }
        };
        let value = reply.body(&id);
        let (way, message) = (self.way, &self.message);
        let state = match reply.state {
            State::Refused => {
                let reason = reply.with_reason().reason.unwrap_or_default();
                let why = anyhow!("{way} {message} refused: {reason} ({id})");
                return Err(WithValue::new(why, value).into());
            }
            State::Done => "done",
            State::Accepted => "accepted, its record follows",
        };
        Ok(Done::new(
            value,
            format!("{way} {message} {state} ({id})\n"),
        ))
    }
}
