//! `hgl-ai coordinator override step TASK assign|land|review|read|closed`: the request
//! of an operator's step (v4 for read, v2 for the others), as v2's and the other units'
//! override commands send theirs. The service decides it (dispatch/step.rs).
//! `override skip|unskip MESSAGE` is every service's, and the kit decides it.
//! `override pin-seat|release-seat SEAT` (v3) are of a standing role (place/asks.rs).
use crate::{Tuning, redact::single_line, why::named};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    command::{self, Done, Usage, WithValue},
};
use serde_json::json;

pub const USAGE: &str = "usage: hgl-ai coordinator override step REPO#N assign --reason TEXT \
    [--account ACCOUNT [--model MODEL] [--over]] [--thread ID] [--id ID] \
    [--wait SECONDS] \
    | hgl-ai coordinator override step REPO#N land --reason TEXT [--thread ID] [--id ID] \
    [--wait SECONDS] \
    | hgl-ai coordinator override step REPO#N closed --reason TEXT [--thread ID] [--id ID] \
    [--wait SECONDS] \
    | hgl-ai coordinator override step REPO#N review --pr N --head HEAD --reason TEXT [--set-aside COMMIT] \
    [--thread ID] [--id ID] [--wait SECONDS] \
    | hgl-ai coordinator override step REPO#N read --pr N --head HEAD --reason TEXT \
    [--thread ID] [--id ID] [--wait SECONDS] \
    | hgl-ai coordinator override skip|unskip MESSAGE --reason TEXT [--thread ID] [--id ID] \
    [--wait SECONDS] \
    | hgl-ai coordinator override pin-seat SEAT --account ACCOUNT --model MODEL --reason TEXT \
    [--thread ID] [--id ID] [--wait SECONDS] \
    | hgl-ai coordinator override release-seat SEAT --at REVISION --reason TEXT \
    [--thread ID] [--id ID] [--wait SECONDS]; without --wait it is override_request_seconds of the \
    live coordinator rules, else of [coordinator.tuning] in the host file, else 300";

/// A step to ask for, and the seconds to wait for its answer, if `--wait` gave
/// them.
pub struct Asked {
    request: Draft,
    wait: Option<u32>,
    /// The document of the task whose change is to land.
    change: Option<String>,
}

/// The override that the arguments ask for, or none where they ask something
/// else. It fails before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Asked>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (["override", rest @ ..] | ["coordinator", "override", rest @ ..]) = args.as_slice() else {
        return Ok(None);
    };
    let usage = |why: String| anyhow::Error::from(Usage(format!("{why}; {USAGE}")));
    if ctx.request.is_some() {
        return Err(usage("no request file is taken".into()));
    }
    if let [way @ ("skip" | "unskip"), message, options @ ..] = rest {
        return on_message(way, message, options).map(Some).map_err(usage);
    }
    if let [way @ ("pin-seat" | "release-seat"), seat, options @ ..] = rest {
        return on_seat(way, seat, options).map(Some).map_err(usage);
    }
    let ["step", task, step, options @ ..] = rest else {
        let ways = "the ways served are step, skip, unskip, pin-seat and release-seat";
        return Err(usage(ways.into()));
    };
    if !matches!(*step, "assign" | "land" | "review" | "read" | "closed") {
        return Err(usage(format!("the step {step:?} is not served yet")));
    }
    let assigns = *step == "assign";
    let lands = *step == "land";
    let review = *step == "review";
    let names_change = review || *step == "read";
    let task = named(task).map_err(|e| usage(e.to_string()))?;
    let change = lands.then(|| format!("doc.state.task.{}", task.key()));
    let mut value = json!({"step":step});
    let mut body = json!({"way":"step","item":task});
    let (mut id, mut wait) = (None, None);
    let mut left = options;
    while let [option, rest @ ..] = left {
        // The one option with no value.
        if *option == "--over" && assigns {
            if value.get("over").is_some() {
                return Err(usage("--over is given twice".into()));
            }
            value["over"] = json!(true);
            left = rest;
            continue;
        }
        let [text, rest @ ..] = rest else {
            return Err(usage(format!(
                "{option:?} has no value, or is not served yet"
            )));
        };
        left = rest;
        let twice = match *option {
            "--reason" => body
                .as_object_mut()
                .unwrap()
                .insert("reason".into(), json!(text)),
            "--thread" => body
                .as_object_mut()
                .unwrap()
                .insert("thread".into(), json!(text)),
            "--pr" if names_change => {
                let number = text.parse::<u64>().ok().filter(|n| *n > 0);
                let number = number.ok_or_else(|| usage(format!("--pr {text:?}")))?;
                body["item"]
                    .as_object_mut()
                    .unwrap()
                    .insert("pr".into(), json!(number))
            }
            "--set-aside" if review && hgl_ai_kit::hub::is_head(text) => value
                .as_object_mut()
                .unwrap()
                .insert("set_aside".into(), json!(text)),
            "--head" if names_change => {
                if !hgl_ai_kit::hub::is_head(text) {
                    return Err(usage(format!("--head {text:?} is no full commit")));
                }
                body["item"]
                    .as_object_mut()
                    .unwrap()
                    .insert("head".into(), json!(text))
            }
            "--account" | "--model" if review => {
                return Err(usage(format!("a review with {option} is not served yet")));
            }
            "--account" if assigns => value
                .as_object_mut()
                .unwrap()
                .insert("account".into(), json!(text)),
            "--model" if assigns => value
                .as_object_mut()
                .unwrap()
                .insert("model".into(), json!(text)),
            "--id" if hgl_ai_kit::hub::is_id(text) => id.replace(*text).map(|t| json!(t)),
            "--wait" => {
                let seconds = text.parse::<u32>().ok().filter(|n| *n > 0);
                let seconds = seconds.ok_or_else(|| usage(format!("--wait {text:?}")))?;
                wait.replace(seconds).map(|n| json!(n))
            }
            _ => return Err(usage(format!("{option} {text:?} is not taken"))),
        };
        if twice.is_some() {
            return Err(usage(format!("{option} is given twice")));
        }
    }
    if body["reason"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return Err(usage("a step needs --reason TEXT".into()));
    }
    if names_change && (body["item"].get("pr").is_none() || body["item"].get("head").is_none()) {
        return Err(usage(format!("{step} needs --pr N and --head HEAD")));
    }
    if value.get("over").is_some() && value.get("account").is_none() {
        return Err(usage(
            "--over needs --account, on a host whose bridge answers".into(),
        ));
    }
    body["value"] = value;
    // A landing names its change once that is read.
    let (version, contract) = if *step == "read" {
        (4, "override.coordinator.v4")
    } else {
        (2, "override.coordinator.v2")
    };
    if !lands && !crate::schema::accepts(contract, &body) {
        if *step == "read" {
            if body["reason"]
                .as_str()
                .is_some_and(|s| s.chars().count() > 4096)
            {
                return Err(usage("read --reason takes at most 4096 characters".into()));
            }
            if body["thread"]
                .as_str()
                .is_some_and(|s| !(1..=128).contains(&s.chars().count()))
            {
                return Err(usage("read --thread takes 1 to 128 characters".into()));
            }
            return Err(usage(
                "read needs a valid task, pull request and full head".into(),
            ));
        }
        return Err(usage(
            "--model needs --account, and each must be a name".into(),
        ));
    }
    let request = Draft::new("req.coordinator.override", body).v(version);
    Ok(Some(Asked {
        request: match id {
            Some(id) => request.id(id),
            None => request,
        },
        wait,
        change,
    }))
}

/// Set aside one message that the unit cannot get past, or give it again.
fn on_message(way: &str, message: &str, options: &[&str]) -> Result<Asked, String> {
    use hgl_ai_kit::hub::is_id;
    if !is_id(message) {
        return Err(format!("{message:?} is no message id"));
    }
    let body = json!({"way":way,"item":{"id":message}});
    with_options(way, body, 1, options)
}

/// Pin a standing role to one place of its list, or end the pin that the operator read.
fn on_seat(way: &str, seat: &str, options: &[&str]) -> Result<Asked, String> {
    let mut body = json!({"way":way,"item":{"id":seat}});
    let mut common = Vec::new();
    let (pairs, rest) = options.as_chunks::<2>();
    for [option, text] in pairs {
        let (part, field, value) = match (way, *option) {
            ("pin-seat", "--account") => ("value", "account", json!(text)),
            ("pin-seat", "--model") => ("value", "model", json!(text)),
            ("release-seat", "--at") => {
                let at = text.parse::<u64>().ok().filter(|n| *n > 0);
                let at = at.ok_or_else(|| format!("--at {text:?} is no revision"))?;
                ("item", "at", json!(at))
            }
            _ => {
                common.extend([*option, *text]);
                continue;
            }
        };
        if body[part].get(field).is_some() {
            return Err(format!("{option} is given twice"));
        }
        body[part][field] = value;
    }
    common.extend(rest);
    let asked = with_options(way, body, 3, &common)?;
    if !crate::schema::accepts("override.coordinator.v3", &asked.request.body) {
        return Err(match way {
            "pin-seat" => "pin-seat needs a seat, --account ACCOUNT and --model MODEL",
            _ => "release-seat needs a seat and --at REVISION, as `why --seat` shows it",
        }
        .into());
    }
    Ok(asked)
}

/// An override of this version, with the options that each way but a step takes.
fn with_options(
    way: &str,
    mut body: serde_json::Value,
    version: u32,
    options: &[&str],
) -> Result<Asked, String> {
    use hgl_ai_kit::hub::is_id;
    let (mut id, mut wait) = (None, None);
    let (options, rest) = options.as_chunks::<2>();
    if let [last] = rest {
        return Err(format!("{last:?} has no value"));
    }
    for [option, text] in options {
        let twice = match *option {
            "--reason" if body.get("reason").is_none() => {
                body["reason"] = json!(text);
                false
            }
            "--thread" if body.get("thread").is_none() => {
                body["thread"] = json!(text);
                false
            }
            "--reason" | "--thread" => true,
            "--id" if is_id(text) => id.replace(*text).is_some(),
            "--wait" => {
                let seconds = text.parse::<u32>().ok().filter(|n| *n > 0);
                let seconds = seconds.ok_or_else(|| format!("--wait {text:?}"))?;
                wait.replace(seconds).is_some()
            }
            _ => return Err(format!("{option} {text:?} is not taken")),
        };
        if twice {
            return Err(format!("{option} is given twice"));
        }
    }
    if body["reason"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return Err(format!("{way} needs --reason TEXT"));
    }
    let request = Draft::new("req.coordinator.override", body).v(version);
    Ok(Asked {
        request: match id {
            Some(id) => request.id(id),
            None => request,
        },
        wait,
        change: None,
    })
}

/// Send the step and wait for its answer: as `--wait` says, else the live rules,
/// else the host's figures. The hub takes it from the
/// operator's identity alone.
pub async fn send(hub: &dyn Hub, mut asked: Asked, tuning: &Tuning) -> Result<Done> {
    if let Some(task) = &asked.change {
        // The step is for the head that the operator reads now. The service
        // refuses it if the change has moved since.
        let doc = hub.doc_get(task).await?.context("state has no such task")?;
        let pr = &doc.value["pr"];
        ensure!(
            pr["number"].is_u64() && pr["head"].is_string(),
            "the task has no pull request with a known head"
        );
        let item = &mut asked.request.body["item"];
        item["pr"] = pr["number"].clone();
        item["head"] = pr["head"].clone();
        ensure!(
            crate::schema::accepts("override.coordinator.v2", &asked.request.body),
            "the task's pull request in state is not valid"
        );
    }
    let wait = match asked.wait {
        Some(wait) => i64::from(wait),
        None => tuning.for_command(hub).await.override_request_seconds as i64,
    };
    let until = hub.clock().now() + chrono::Duration::seconds(wait);
    let mut reply = match hub.request(asked.request, until).await? {
        Answer::Reply(m) => m.body,
        // It may still be taken. Only the same ID asks about the same step.
        Answer::NoAnswer { id } => {
            return Err(WithValue::new(
                anyhow::anyhow!("no answer, so the outcome is unknown; ask again with --id {id}"),
                json!({"id":id}),
            )
            .into());
        }
    };
    let (id, answer) = Reply::of(&reply).context("invalid reply")?;
    if answer.state == State::Refused {
        let reason = answer.with_reason().reason.unwrap_or_default();
        let why = format!("refused {id}: {}", single_line(&reason, usize::MAX));
        return Err(WithValue::new(anyhow::Error::msg(why), reply).into());
    }
    let again = if answer.repeated { " before" } else { "" };
    let mut said = format!("done{again} {id}\n");
    // Only an older kit's answer needs its record read.
    let found = match answer.set_aside() {
        Some(found) => Ok(found),
        None => set_aside(hub, &id).await,
    };
    match found {
        Ok(found) => {
            for what in &found {
                // The service has masked and escaped it.
                let what = what.replace(char::is_control, " ");
                said += &format!("  set aside: {what}\n");
            }
            reply["value"] = json!({"set_aside":found});
        }
        // The step is done all the same.
        Err(e) => {
            let e = single_line(&e.to_string(), usize::MAX);
            said += &format!("  what it set aside cannot be read ({e}); the decision has it\n");
        }
    }
    Ok(Done::new(reply, said))
}

/// What the step went over, from the kit's record of the request.
async fn set_aside(hub: &dyn Hub, id: &str) -> Result<Vec<String>> {
    let doc = hub
        .doc_get(&format!("doc.coordinator.override.{id}"))
        .await?;
    let record = doc.context("no record of the request")?.value;
    Ok(match record.get("set_aside") {
        Some(list) => serde_json::from_value(list.clone())?,
        None => Vec::new(),
    })
}
