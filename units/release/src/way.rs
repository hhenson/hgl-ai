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
    hub::{Revision, is_head, is_id, is_repo},
    way::{Record, SKIP, State, UNSKIP},
};
use serde_json::{Value, json};

use crate::{command::duration, reviews::MAX_ID, schema};

/// The major version of `override.release` that the command sends, and that has `review-renew`.
pub const VERSION: u32 = 4;
/// Those that it reads. One of an earlier version of the unit can be cut off half done, and is
/// finished only under its own number: `skip` and `unskip` are the same in all, and `base` since
/// it came with v3.
pub const READS: [u32; 3] = [2, 3, VERSION];
/// Which landing GitHub's last tag stands for, where the unit does not guess.
pub const BASE: &str = "base";
/// A new row for a landing whose own cannot be read (hgl-ai#5029).
pub const RENEW: &str = "review-renew";
pub const PUBLISH: &str = "publish";
pub const SETTLE: &str = "settle";
const WAYS: [&str; 6] = [BASE, RENEW, PUBLISH, SETTLE, SKIP, UNSKIP];

const TEXT: &str = "usage: hgl-ai release override <base REPO COMMIT TAG\
|publish REPO COMMIT|settle REPO STEP [--run ID]|review-renew REPO ROW --at REVISION|skip MESSAGE|unskip MESSAGE> --reason REASON [--thread ID] [--id ID] [--wait 5m]\n\
Without --wait, base waits 15m for its answer, and the others 5m.\n\
ROW is the last part of the document's name: the pull request's number, or the commit.\n\
A message whose id begins with -- is written --message=ID.";

/// Whether the body is one that the contract has, with what it leaves to the reader.
pub fn accepts(body: &Value) -> bool {
    let row = body["item"]["row"].as_str();
    schema::accepts(&format!("override.release.v{VERSION}"), body) && row.is_none_or(is_row)
}

/// Whether that version of the contract has the unit's own way.
pub fn serves(way: &str, version: u32) -> bool {
    match way {
        BASE => (3..=VERSION).contains(&version),
        RENEW | PUBLISH | SETTLE => version == VERSION,
        _ => false,
    }
}

fn is_row(row: &str) -> bool {
    is_head(row) || row.parse::<u64>().is_ok_and(|pr| pr > 0)
}

/// The command that replaces the row, at the revision that it was read at.
pub fn renewing(repo: &str, row: &str, at: Revision) -> String {
    format!("hgl-ai release override {RENEW} {repo} {row} --at {at} --reason REASON")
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
    if !WAYS.contains(way) {
        return Err(usage(format!("{way:?} is not a way of release")));
    }
    let (mut item, options) = match (*way, rest) {
        (PUBLISH | SETTLE, [repo, target, options @ ..]) if !target.starts_with("--") => {
            if !is_repo(repo) {
                return Err(usage(format!("{repo:?} is not a repository name")));
            }
            let item = if *way == PUBLISH {
                if !is_head(target) {
                    return Err(usage(format!("{target:?} is not a full commit")));
                }
                json!({ "repo": repo, "head": target })
            } else {
                json!({ "repo": repo, "step": target })
            };
            if !accepts(&json!({ "way": way, "item": item, "reason": "any" })) {
                return Err(usage("settle needs a check- step"));
            }
            (item, options)
        }
        (PUBLISH, _) => return Err(usage("publish needs a repository and a commit")),
        (SETTLE, _) => return Err(usage("settle needs a repository and a check- step")),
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
        (RENEW, [repo, row, options @ ..]) if !row.starts_with("--") => {
            if !is_repo(repo) {
                return Err(usage(format!("{repo:?} is not a repository name")));
            }
            if !is_row(row) {
                return Err(usage(format!(
                    "{row:?} is neither the number of a pull request nor a full commit"
                )));
            }
            (json!({ "repo": repo, "row": row }), options)
        }
        (RENEW, _) => return Err(usage("review-renew needs a repository and a row")),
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
    let (mut at, mut run) = (None, None);
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        let slot = match *flag {
            "--reason" => &mut reason,
            "--thread" => &mut thread,
            "--id" => &mut id,
            "--wait" => &mut wait,
            "--run" if *way == SETTLE => &mut run,
            "--at" if *way == RENEW => &mut at,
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
    if let Some(run) = run {
        if !is_id(run) {
            return Err(usage("--run needs a run id"));
        }
        item["id"] = json!(run);
    }
    if *way == RENEW {
        let at = at.ok_or_else(|| usage("review-renew needs --at, the revision of the row"))?;
        let revision = at.parse::<u64>().ok().filter(|at| *at > 0);
        let revision = revision.ok_or_else(|| usage(format!("--at {at:?} is not a revision")))?;
        item["at"] = json!(revision);
        if id.is_some_and(|id| id.len() > MAX_ID) {
            return Err(usage(format!("--id has at most {MAX_ID} characters here")));
        }
    }
    let wait = match wait {
        // External reads run beside the messages and settle on the kit's retry interval (30s by
        // default), and the first look at a repository copies it.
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
    let words = ["id", "repo", "row", "head", "tag", "step"].map(|key| &item[key]);
    let words: Vec<&str> = [way]
        .into_iter()
        .chain(words)
        .filter_map(Value::as_str)
        .collect();
    let what = words.join(" ");
    let mut value = reply.body(&id);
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
    if way == PUBLISH {
        writeln!(
            text,
            "The release still needs the owner's yes after recheck."
        )
        .unwrap();
    }
    if way == BASE
        && let Some(repo) = item["repo"].as_str()
    {
        writeln!(
            text,
            "The word was taken. With no run open, `hgl-ai release prepare {repo}` starts one"
        )
        .unwrap();
    }
    if way == RENEW
        && let Some(repo) = item["repo"].as_str()
    {
        writeln!(
            text,
            "`hgl-ai release prepare {repo}` files a new issue for the review. No receipt from \
             before counts"
        )
        .unwrap();
        let aside = match reply.set_aside() {
            Some(aside) => Some(aside),
            None => {
                // An older reply has no list, and its record is written before the reply is.
                let name = format!("doc.release.override.{id}");
                let doc = hub.doc_get(&name).await.ok().flatten();
                match doc.and_then(|doc| serde_json::from_value::<Record>(doc.value).ok()) {
                    Some(record) => Some(record.changed.set_aside),
                    None => {
                        writeln!(text, "The old issues are in {name}, which was not read").unwrap();
                        None
                    }
                }
            }
        };
        if let Some(aside) = aside {
            for old in &aside {
                writeln!(text, "Set aside: {old}. That issue can be closed").unwrap();
            }
            value["set_aside"] = json!(aside);
        }
    }
    Ok(Done::new(value, text))
}
