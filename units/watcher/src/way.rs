//! `hgl-ai watcher override skip|unskip MESSAGE --reason "..." [--thread ID] [--id ID]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.watcher.override`.

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Override, Reply, State,
    command::{Done, Usage, WithValue},
    hub::is_id,
    way::{SKIP, UNSKIP},
};
use serde_json::{Value, json};

use crate::rules::{RULES_KEY, Rules};

const WAYS: [&str; 2] = [SKIP, UNSKIP];

const TEXT: &str = "usage: hgl-ai watcher override <skip|unskip> MESSAGE \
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

/// The unit's ways: `hgl-ai watcher override` alone.
pub fn list() -> Done {
    Done::new(json!(WAYS), WAYS.join("\n") + "\n")
}

/// Read the arguments after `override`.
pub fn parse(args: &[&str]) -> Result<Order> {
    let [way, message, options @ ..] = args else {
        return Err(usage("override needs a way and a message"));
    };
    let Some(way) = WAYS.into_iter().find(|w| w == way) else {
        return Err(usage(format!("{way:?} is not a way of watcher")));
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
        let mut draft = Draft::new("req.watcher.override", self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        let rules = match hub.doc_get(RULES_KEY).await? {
            Some(doc) => Rules::from_value(&doc.value).map_err(anyhow::Error::msg)?,
            None => Rules::default(),
        };
        let until = hub.clock().now() + Duration::seconds(rules.watcher.wait.into());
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

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Clock, hub::memory::MemoryHub};

    #[tokio::test]
    async fn each_override_uses_current_validated_wait() {
        let (mem, clock) = MemoryHub::scripted();
        mem.only("req.watcher.override", &["operator"]);
        let writer = mem.connect("rules");
        let operator = mem.connect("operator");
        let order = parse(&["skip", "message", "--reason", "maintenance"]).unwrap();
        let mut revision = writer
            .doc_create(RULES_KEY, json!({"watcher": {"wait": 42}}))
            .await
            .unwrap();

        for (count, seconds) in [(1, 42), (2, 300)] {
            let messages = || {
                mem.stored()
                    .iter()
                    .filter_map(|m| m.decode().ok())
                    .filter(|m| m.env.kind == "req.watcher.override")
                    .collect::<Vec<_>>()
            };
            tokio::select! {
                result = order.send(&operator) => panic!("override ended before observation: {result:?}"),
                () = mem.until(|_| messages().len() == count) => {}
            }
            assert_eq!(
                messages()[count - 1].env.until,
                Some(clock.now() + Duration::seconds(seconds))
            );
            if count == 1 {
                revision = writer
                    .doc_update(RULES_KEY, json!({}), revision)
                    .await
                    .unwrap();
            }
        }

        writer
            .doc_update(RULES_KEY, json!({"watcher": {"wait": 0}}), revision)
            .await
            .unwrap();
        mem.cut("req.watcher.override", 0);
        let error = order.send(&operator).await.unwrap_err();
        assert!(error.to_string().contains("not doc.rules.v2"));
    }
}
