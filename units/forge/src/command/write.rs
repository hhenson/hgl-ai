//! `hgl-ai issues new`, `comment`, `label` and `close`: one `req.forge.write` each.
use super::{Asked, Came, Given, Place, issue, send, usage};
use crate::text::plain;
use anyhow::{Result, anyhow};
use chrono::{SecondsFormat, TimeZone};
use hgl_ai_kit::{
    Hub, Time,
    clock::{parse_stamp, utc_stamp},
    command::{Done, WithValue},
    hub::new_id,
};
use serde_json::{Value, json};
use std::io::Write;

pub(super) const KIND: &str = "req.forge.write";

/// A key that no other write has. It holds the time of the first attempt, which a new issue
/// states, so that the same command with the same key asks for the same write.
fn new_key(now: Time) -> String {
    format!("issues:{}:{}", utc_stamp(now), new_id())
}

fn first_attempt(key: &str) -> Result<String> {
    let at = key.strip_prefix("issues:").and_then(|key| {
        let (at, _) = key.split_once(':')?;
        parse_stamp(at)
    });
    let at = at.ok_or_else(|| usage("the --key of new is one that an earlier new printed"))?;
    Ok(at.to_rfc3339_opts(SecondsFormat::Secs, true))
}

pub(super) fn parse<Z: TimeZone>(
    op: &str,
    args: &[&str],
    place: &mut Place<'_, Z>,
) -> Result<Asked> {
    let (one, many): (&[&str], &[&str]) = match op {
        "new" => (&["--repo", "--title", "--body-file", "--key"], &["--label"]),
        "comment" => (&["--body-file", "--key"], &[]),
        "label" => (&["--thread", "--key"], &[]),
        "close" => (&["--reason-file", "--key"], &[]),
        _ => return Err(usage(format!("issues has no command {op:?}"))),
    };
    let given = Given::read(args, &[], one, many)?;
    let key = given.one("--key").map(str::to_owned);
    let key = key.unwrap_or_else(|| new_key(place.now));
    let mut text = |flag: &str| {
        let file = given.need(flag)?;
        let text = (place.read)(file)?;
        match text.trim().is_empty() {
            true => Err(usage(format!("{flag} {file} has no text"))),
            false => Ok(text),
        }
    };
    let on = |number: usize| match given.words.len() == number {
        true => issue(given.words[0]),
        false => Err(usage(format!("{op} has too few or too many arguments"))),
    };
    let body = match op {
        "new" => {
            if let Some(word) = given.words.first() {
                return Err(usage(format!("unexpected argument {word:?}")));
            }
            json!({ "op": "create_issue", "repo": given.need("--repo")?,
                "title": given.need("--title")?, "labels": given.all("--label"),
                "first_attempt": first_attempt(&key)?, "body": text("--body-file")?,
                "key": key })
        }
        "comment" => {
            let (repo, number) = on(1)?;
            json!({ "op": "post_comment", "repo": repo, "number": number,
                "body": text("--body-file")?, "key": key })
        }
        "label" => {
            let (repo, number) = on(3)?;
            let op = match given.words[1] {
                "add" => "add_label",
                "remove" => "remove_label",
                other => return Err(usage(format!("label adds or removes, and not {other:?}"))),
            };
            let mut body = json!({ "op": op, "repo": repo, "number": number,
                "label": given.words[2], "key": key });
            if let Some(thread) = given.one("--thread") {
                body["thread"] = json!(thread);
            }
            body
        }
        _ => {
            let (repo, number) = on(1)?;
            json!({ "op": "close_issue", "repo": repo, "number": number,
                "comment": text("--reason-file")?, "key": key })
        }
    };
    Asked::new(KIND, 3, body)
}

/// What a person reads of a write that is done. None: the forge did not take it.
fn printed(body: &Value, value: &Value) -> Option<String> {
    let word = |field: &str| plain(body[field].as_str().unwrap_or_default(), false);
    let on = format!("{}#{}", word("repo"), body["number"]);
    Some(match body["op"].as_str().unwrap_or_default() {
        "create_issue" => {
            let new = format!("{}#{}", word("repo"), value["number"]);
            match value["created"] == true {
                true => format!("{new} is made"),
                false => format!("{new} was made by an earlier try"),
            }
        }
        "post_comment" if value["outcome"] == "declined" => return None,
        "post_comment" => format!("the comment is on {on}"),
        "add_label" => format!("{on} has the label {}", word("label")),
        "remove_label" => format!("{on} does not have the label {}", word("label")),
        _ => match value["closed"] == true {
            true => format!("{on} is closed"),
            false => format!("{on} was closed already, by an earlier try or by somebody else"),
        },
    })
}

/// The key, by which it is asked again, is told before it is sent, since the run can be
/// stopped while it waits, and again with whatever goes wrong.
pub(super) async fn ask(
    hub: &dyn Hub,
    asked: Asked,
    wait: u32,
    err: &mut dyn Write,
) -> Result<Done> {
    let key = asked.body["key"].as_str().unwrap_or_default();
    let again = format!("the same command with --key {key} asks again, and makes nothing twice");
    // Not on standard output, which has one result. A closed one does not stop the write.
    drop(writeln!(err, "forge: {again}"));
    drop(err.flush());
    match send(hub, &asked, wait, "[forge.write] limit_s").await {
        Ok(Came::Done(value)) => match printed(&asked.body, &value) {
            Some(text) => Ok(Done::new(value, text)),
            None => {
                let why = anyhow!("the forge declined the comment, and nothing was written");
                Err(WithValue::new(why, value).into())
            }
        },
        Ok(Came::Refused(mut value, why)) => {
            value["key"] = json!(key);
            Err(WithValue::new(anyhow!("{why:#}; {again}"), value).into())
        }
        Err(why) => Err(WithValue::new(why.context(again), json!({ "key": key })).into()),
    }
}
