//! `hgl-ai coordinator override step TASK assign|land|review`: the request of an
//! operator's step (override.coordinator.v2), as v2's and the other units'
//! override commands send theirs. The service decides it (dispatch/step.rs).
use crate::{redact::single_line, why::named};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    command::{self, Done, Usage, WithValue},
};
use serde_json::json;

pub const USAGE: &str = "usage: hgl-ai coordinator override step REPO#N assign --reason TEXT \
    [--account ACCOUNT [--model MODEL]] [--thread ID] [--id ID] [--wait SECONDS (default 300)] \
    | hgl-ai coordinator override step REPO#N land --reason TEXT [--thread ID] [--id ID] \
    [--wait SECONDS (default 300)] \
    | hgl-ai coordinator override step REPO#N review --pr N --head HEAD --reason TEXT \
    [--thread ID] [--id ID] [--wait SECONDS (default 300)]";
const WAIT: u32 = 300;

/// A step to ask for, and the seconds to wait for its answer.
pub struct Asked {
    request: Draft,
    wait: u32,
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
    let ["step", task, step, options @ ..] = rest else {
        return Err(usage("the one way served is `step`".into()));
    };
    if !matches!(*step, "assign" | "land" | "review") {
        return Err(usage(format!("the step {step:?} is not served yet")));
    }
    let lands = *step == "land";
    let review = *step == "review";
    let task = named(task).map_err(|e| usage(e.to_string()))?;
    let change = lands.then(|| format!("doc.state.task.{}", task.key()));
    let mut value = json!({"step":step});
    let mut body = json!({"way":"step","item":task});
    let (mut id, mut wait) = (None, None);
    let (options, rest) = options.as_chunks::<2>();
    if let [last] = rest {
        return Err(usage(format!(
            "{last:?} has no value, or is not served yet"
        )));
    }
    for [option, text] in options {
        let twice = match *option {
            "--reason" => body
                .as_object_mut()
                .unwrap()
                .insert("reason".into(), json!(text)),
            "--thread" => body
                .as_object_mut()
                .unwrap()
                .insert("thread".into(), json!(text)),
            "--pr" if review => {
                let number = text.parse::<u64>().ok().filter(|n| *n > 0);
                let number = number.ok_or_else(|| usage(format!("--pr {text:?}")))?;
                body["item"]
                    .as_object_mut()
                    .unwrap()
                    .insert("pr".into(), json!(number))
            }
            "--head" if review => {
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
            "--account" if !lands => value
                .as_object_mut()
                .unwrap()
                .insert("account".into(), json!(text)),
            "--model" if !lands => value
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
    if review && (body["item"].get("pr").is_none() || body["item"].get("head").is_none()) {
        return Err(usage("a review needs --pr N and --head HEAD".into()));
    }
    body["value"] = value;
    // A landing names its change once that is read.
    if !lands && !crate::schema::accepts("override.coordinator.v2", &body) {
        return Err(usage(
            "--model needs --account, and each must be a name".into(),
        ));
    }
    let request = Draft::new("req.coordinator.override", body).v(2);
    Ok(Some(Asked {
        request: match id {
            Some(id) => request.id(id),
            None => request,
        },
        wait: wait.unwrap_or(WAIT),
        change,
    }))
}

/// Send the step and wait for its answer. The hub takes it from the
/// operator's identity alone.
pub async fn send(hub: &dyn Hub, mut asked: Asked) -> Result<Done> {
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
    let until = hub.clock().now() + chrono::Duration::seconds(asked.wait.into());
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
    // The kit's answer has no value. Its record is written before the answer.
    match set_aside(hub, &id).await {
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
