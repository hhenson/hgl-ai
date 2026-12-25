//! What the commands ask of the unit: the ways out (`hgl-ai thread override WAY ITEM
//! --reason "..." [--thread ID] [--id ID]`, design/v3/3-contracts.md, "One command
//! shape") and the owner's words as the operator relays them (`req.owner.answer`). After
//! the usage unit's `way.rs`.

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Override, Reply, State,
    command::{Done, Usage, WithValue},
    hub::is_id,
    way::{SKIP, UNSKIP},
};
use serde_json::{Value, json};

use crate::schema;

pub const CLOSE: &str = "close";
const WAYS: [&str; 3] = [CLOSE, SKIP, UNSKIP];

/// The command that ends the thread `id`, for the texts that name it.
pub(crate) fn close(id: &str) -> String {
    format!("`hgl-ai thread override close {id} --reason TEXT`")
}

const TEXT: &str = "usage: hgl-ai thread override close THREAD --reason REASON [--thread ID] \
[--id ID]
       hgl-ai thread override <skip|unskip> MESSAGE --reason REASON [--thread ID] [--id ID]";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// One request as the operator typed it, checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    pub(crate) kind: &'static str,
    /// What is asked, as the answer names it.
    pub(crate) what: String,
    pub(crate) id: Option<String>,
    pub(crate) body: Value,
}

/// The unit's ways: `hgl-ai thread override` alone.
pub fn list() -> Done {
    Done::new(json!(WAYS), WAYS.join("\n") + "\n")
}

/// Read the arguments after `override`.
pub fn parse(args: &[&str]) -> Result<Order> {
    let [way, item, options @ ..] = args else {
        return Err(usage("override needs a way and an item"));
    };
    let Some(way) = WAYS.into_iter().find(|w| w == way) else {
        return Err(usage(format!(
            "{way:?} is not a way of owner: {}",
            WAYS.join(", ")
        )));
    };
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
    let mut body = json!({ "way": way, "item": { "id": item }, "reason": reason });
    if let Some(thread) = thread {
        body["thread"] = json!(thread);
    }
    // `override.v1`'s own rules, then those of the unit's ways.
    serde_json::from_value::<Override>(body.clone())?
        .check()
        .map_err(usage)?;
    if !schema::accepts("override.owner.v1", &body) {
        return Err(usage(match way {
            CLOSE => format!("{item:?}, or the --thread, is not a thread's id"),
            _ => format!("{item:?} is not a message id, or the --thread not a thread's"),
        }));
    }
    Order {
        kind: "req.owner.override",
        what: format!("{way} {item}"),
        id,
        body,
    }
    .checked()
}

impl Order {
    pub(crate) fn checked(self) -> Result<Self> {
        if let Some(id) = self.id.as_deref().filter(|id| !is_id(id)) {
            return Err(Usage(format!("--id {id:?} is not a request id")).into());
        }
        Ok(self)
    }

    pub fn body(&self) -> &Value {
        &self.body
    }

    /// Ask it as `hub`'s identity, which has to be the operator's: its id, and the answer
    /// where one came in time.
    pub(crate) async fn ask(
        &self,
        hub: &dyn Hub,
        wait: Duration,
    ) -> Result<(String, Option<Reply>)> {
        let mut draft = Draft::new(self.kind, self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        // The owner's tap is of the second version alone.
        if matches!(self.body["type"].as_str(), Some("accept" | "decline")) {
            draft = draft.v(2);
        }
        match hub.request(draft, hub.clock().now() + wait).await? {
            Answer::Reply(m) => {
                let (id, reply) = Reply::of(&m.body).context("invalid reply")?;
                Ok((id, Some(reply)))
            }
            Answer::NoAnswer { id } => Ok((id, None)),
        }
    }

    /// [`Order::ask`], and what a person reads of the answer.
    pub async fn send(&self, hub: &dyn Hub, wait: Duration) -> Result<Done> {
        let (id, reply) = self.ask(hub, wait).await?;
        let Some(reply) = reply else {
            bail!(
                "no answer to {id} in {} seconds ([owner.tuning] answer_wait_seconds), so its \
                 outcome is not known: ask again with --id {id}",
                wait.num_seconds()
            );
        };
        self.answered(&id, reply)
    }

    /// [`Order::ask`] of a search: its result is the value, and `printed` what a person
    /// reads. It changes nothing, so it is asked anew where no answer came.
    pub async fn find(
        &self,
        hub: &dyn Hub,
        wait: Duration,
        printed: impl Fn(&Value) -> String,
    ) -> Result<Done> {
        let (id, reply) = self.ask(hub, wait).await?;
        let Some(reply) = reply else {
            bail!(
                "no answer to {id} in {} seconds ([owner.tuning] answer_wait_seconds): see \
                 hgl-ai thread health, and ask again",
                wait.num_seconds()
            );
        };
        if reply.state == State::Refused {
            return Err(self.refused(&id, reply));
        }
        let value = reply.value.context("a search with no result")?;
        let text = printed(&value);
        Ok(Done::new(value, text))
    }

    fn refused(&self, id: &str, reply: Reply) -> anyhow::Error {
        let value = reply.body(id);
        let reason = reply.with_reason().reason.unwrap_or_default();
        let why = anyhow!("{} refused: {reason} ({id})", self.what);
        WithValue::new(why, value).into()
    }

    pub(crate) fn answered(&self, id: &str, reply: Reply) -> Result<Done> {
        let (what, value) = (&self.what, reply.body(id));
        let state = match reply.state {
            State::Refused => return Err(self.refused(id, reply)),
            State::Done => "done",
            State::Accepted => "accepted, its record follows",
        };
        let thread = value["value"]["id"].as_str();
        let thread = thread.map(|t| format!("{t}: ")).unwrap_or_default();
        let decision = value["value"]["decision"].as_str();
        let decision = decision.map(|d| format!(", decision {d}"));
        let decision = decision.unwrap_or_default();
        Ok(Done::new(
            value.clone(),
            format!("{thread}{what} {state}{decision} ({id})\n"),
        ))
    }
}
