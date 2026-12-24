//! `hgl-ai usage override WAY ITEM --reason "..." [--thread ID] [--id ID]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.usage.override`. The arguments are checked before the hub is reached.

use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Override, Reply, State,
    command::{Done, Usage, WithValue},
    hub::is_id,
    way::{SKIP, UNSKIP},
};
use serde_json::{Value, json};

use crate::record::{Runtime, UsageBucket, check_account, check_stamp, usage_key};
use crate::{schema, store};

pub(crate) const REWRITE: &str = "rewrite";
const WAYS: [&str; 3] = [REWRITE, SKIP, UNSKIP];
/// How long the command waits for the answer, as the builder's and the tester's do.
const WAIT: Duration = Duration::minutes(5);

const TEXT: &str = "usage: hgl-ai usage override rewrite [RUNTIME.]ACCOUNT \
--bucket SCOPE WINDOW USED_PCT RESETS_AT [--bucket ...] --reason REASON [--thread ID] [--id ID]
       hgl-ai usage override <skip|unskip> MESSAGE --reason REASON [--thread ID] [--id ID]";

/// The command past figures of `key` that are wrong.
pub(crate) fn rewrite_command(key: &str) -> String {
    format!(
        "`hgl-ai usage override rewrite {key} --bucket SCOPE WINDOW USED_PCT RESETS_AT \
         --reason REASON`"
    )
}

/// The commands past the record of `key` where it cannot be read.
pub(crate) fn past_unreadable(key: &str) -> String {
    let account = key.rsplit('.').next().unwrap_or(key);
    format!(
        "{} mends the windows that it names and keeps the rest. Where the rest cannot be read, \
         `hgl-ai usage forget {account}` drops the record with its holds, and the next reading \
         starts it anew",
        rewrite_command(key)
    )
}

/// What to do where usage has no record of an account, so that nothing can be rewritten.
pub(crate) const NO_RECORD: &str = "the next reading of its bridge makes one; until then \
`hgl-ai coordinator override step TASK assign --account ACCOUNT --reason REASON` assigns one task";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// What the way acts on.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    /// An account and its new figures. The runtime may be left out where one record alone
    /// has the fingerprint.
    Account {
        runtime: Option<Runtime>,
        account: String,
        buckets: Vec<UsageBucket>,
    },
    /// `skip` and `unskip`: a message's id.
    Message(String),
}

/// One override as the operator typed it, checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    way: &'static str,
    item: Item,
    reason: String,
    thread: Option<String>,
    id: Option<String>,
}

/// The unit's ways: `hgl-ai usage override` alone.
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
            "{way:?} is not a way of usage: {}",
            WAYS.join(", ")
        )));
    };
    let (mut reason, mut thread, mut id) = (None, None, None);
    let mut buckets = Vec::new();
    let mut rest = options;
    while let [flag, tail @ ..] = rest {
        if *flag == "--bucket" && way == REWRITE {
            let [scope, window, used_pct, resets_at, tail @ ..] = tail else {
                return Err(usage("--bucket needs SCOPE WINDOW USED_PCT RESETS_AT"));
            };
            buckets.push(bucket(scope, window, used_pct, resets_at).map_err(usage)?);
            rest = tail;
            continue;
        }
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
    let item = if way == REWRITE {
        let (runtime, account) = match item.split_once('.') {
            Some((runtime, account)) => (Some(runtime.parse().map_err(usage)?), account),
            None => (None, *item),
        };
        check_account(account).map_err(usage)?;
        if buckets.is_empty() {
            return Err(usage("a rewrite needs --bucket"));
        }
        let mut seen = BTreeSet::new();
        if let Some(b) = buckets.iter().find(|b| !seen.insert((&b.scope, &b.window))) {
            return Err(usage(format!("{} {} is given twice", b.scope, b.window)));
        }
        Item::Account {
            runtime,
            account: account.to_owned(),
            buckets,
        }
    } else {
        if !is_id(item) {
            return Err(usage(format!("{item:?} is not a message id")));
        }
        Item::Message((*item).to_owned())
    };
    let order = Order {
        way,
        item,
        reason,
        thread,
        id,
    };
    // `override.v1`'s own rules, such as the thread's length.
    serde_json::from_value::<Override>(order.body(json!({})))?
        .check()
        .map_err(usage)?;
    Ok(order)
}

fn bucket(scope: &str, window: &str, used_pct: &str, resets_at: &str) -> Result<UsageBucket> {
    ensure!(
        !scope.is_empty() && !window.is_empty(),
        "a bucket needs its scope and window"
    );
    let pct = used_pct
        .parse::<f64>()
        .ok()
        .filter(|pct| (0.0..=100.0).contains(pct))
        .with_context(|| format!("USED_PCT {used_pct:?} is not a number from 0 to 100"))?;
    check_stamp(resets_at)?;
    Ok(UsageBucket {
        scope: scope.to_owned(),
        window: window.to_owned(),
        used_pct: pct,
        resets_at: Some(resets_at.to_owned()),
    })
}

impl Order {
    fn body(&self, item: Value) -> Value {
        let mut body = json!({ "way": self.way, "item": item, "reason": self.reason });
        if let Some(thread) = &self.thread {
            body["thread"] = json!(thread);
        }
        if let Item::Account { buckets, .. } = &self.item {
            body["value"] = json!({ "buckets": buckets });
        }
        body
    }

    /// The request, and the item as the answer names it.
    async fn request(&self, hub: &dyn Hub) -> Result<(Value, String)> {
        let (runtime, account) = match &self.item {
            Item::Message(id) => return Ok((self.body(json!({ "id": id })), id.clone())),
            Item::Account {
                runtime, account, ..
            } => (*runtime, account),
        };
        let runtime = match runtime {
            Some(runtime) => runtime,
            None => match store::runtimes_of(hub, account).await?.as_slice() {
                [] => bail!("no usage record of {account}: {NO_RECORD}"),
                [one] => *one,
                many => {
                    let keys: Vec<_> = many.iter().map(|r| usage_key(*r, account)).collect();
                    bail!("{account} is more than one account: {}", keys.join(", "));
                }
            },
        };
        let body = self.body(json!({ "runtime": runtime, "id": account }));
        ensure!(
            schema::accepts("override.usage.v1", &body),
            "the rewrite does not match override.usage.v1"
        );
        Ok((body, usage_key(runtime, account)))
    }

    /// Send it as `hub`'s identity, which has to be the operator's, and wait for the answer.
    pub async fn send(&self, hub: &dyn Hub) -> Result<Done> {
        let (body, item) = self.request(hub).await?;
        let mut draft = Draft::new("req.usage.override", body);
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        let until = hub.clock().now() + WAIT;
        let (id, reply) = match hub.request(draft, until).await? {
            Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?,
            Answer::NoAnswer { id } => {
                bail!("no answer to {id}, so its outcome is not known: ask again with --id {id}")
            }
        };
        let value = reply.body(&id);
        let state = match reply.state {
            State::Refused => {
                let reason = reply.with_reason().reason.unwrap_or_default();
                let why = anyhow!("{} {item} refused: {reason} ({id})", self.way);
                return Err(WithValue::new(why, value).into());
            }
            State::Done => "done",
            State::Accepted => "accepted, its record follows",
        };
        Ok(Done::new(
            value,
            format!("{} {item} {state} ({id})\n", self.way),
        ))
    }
}
