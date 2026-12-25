//! `hgl-ai release override WAY ITEM... --reason "..." [--thread ID] [--id ID] [--wait 5m]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.release.override`. The words are checked before the hub is reached.

use std::fmt::Write as _;

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply,
    clock::whole_second_up,
    command::{Done, Usage, WithValue},
    hub::{is_head, is_id, is_repo},
    way::{SKIP, State, UNSKIP},
};
use serde_json::{Value, json};

use crate::{command::duration, schema};

/// The major version of `override.release` that the command sends, and that has `base`.
pub const VERSION: u32 = 3;
/// Those that it reads. One of an earlier version of the unit can be cut off half done, and is
/// finished only under its own number: `skip` and `unskip` are the same in both.
pub const READS: [u32; 2] = [2, VERSION];
/// Which landing GitHub's last tag stands for, where the unit does not guess.
pub const BASE: &str = "base";
const WAYS: [&str; 3] = [BASE, SKIP, UNSKIP];
/// Those that need the question to the owner, or a check after publication.
const LATER: [&str; 2] = ["publish", "settle"];

const TEXT: &str = "usage: hgl-ai release override <base REPO COMMIT TAG|skip MESSAGE\
|unskip MESSAGE> --reason REASON [--thread ID] [--id ID] [--wait 5m]\n\
Without --wait, base waits 15m for its answer, and skip and unskip 5m.\n\
A message whose id begins with -- is written --message=ID.";

/// Whether the body is one that the contract has.
pub fn accepts(body: &Value) -> bool {
    schema::accepts(&format!("override.release.v{VERSION}"), body)
}

/// Names a message whatever its id. The kit takes `--json` and its other options out wherever
/// they stand, and an id can be one of those words.
const LITERAL: &str = "--message=";

/// The id of a message as `skip` and `unskip` take it, for a command that is shown.
pub fn typed(id: &str) -> String {
    match id.starts_with("--") {
        true => format!("{LITERAL}{id}"),
        false => id.to_owned(),
    }
}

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
    let (item, options) = match (*way, rest) {
        (BASE, [repo, commit, tag, options @ ..])
            if ![commit, tag].iter().any(|word| word.starts_with("--")) =>
        {
            if !is_repo(repo) {
                return Err(usage(format!("{repo:?} is not a repository name")));
            }
            if !is_head(commit) {
                return Err(usage(format!("{commit:?} is not a full commit")));
            }
            let item = json!({ "repo": repo, "head": commit, "tag": tag });
            if !accepts(&json!({ "way": way, "item": item, "reason": "any" })) {
                return Err(usage(format!("{tag:?} is not a tag")));
            }
            (item, options)
        }
        (BASE, _) => return Err(usage("base needs a repository, a commit and a tag")),
        (_, [message, options @ ..]) => {
            let message = message.strip_prefix(LITERAL).unwrap_or(message);
            if !is_id(message) {
                return Err(usage(format!("{message:?} is not a message id")));
            }
            (json!({ "id": message }), options)
        }
        (_, []) => return Err(usage(format!("{way} needs a message"))),
    };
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
        // The first look at a repository copies it.
        None if *way == BASE => Duration::minutes(15),
        None => Duration::minutes(5),
        Some(given) => duration(given).map_err(usage)?,
    };
    let mut body = json!({ "way": way, "item": item, "reason": reason });
    if let Some(thread) = thread {
        body["thread"] = json!(thread);
    }
    if !accepts(&body) {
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
    let (way, item) = (&order.body["way"], &order.body["item"]);
    let words = [way, &item["id"], &item["repo"], &item["head"], &item["tag"]];
    let words: Vec<&str> = words.into_iter().filter_map(Value::as_str).collect();
    let what = words.join(" ");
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
    let mut text = format!("{what}: {state} ({id})\n");
    if way == BASE
        && let Some(repo) = item["repo"].as_str()
    {
        writeln!(
            text,
            "The word was taken. With no run open, `hgl-ai release prepare {repo}` starts one"
        )
        .unwrap();
    }
    Ok(Done::new(value, text))
}
