//! `hgl-ai coordinator override step TASK assign`: the request of an
//! operator's step (override.coordinator.v2), as v2's and the other units'
//! override commands send theirs. The service decides it (dispatch/step.rs).
use crate::{redact::single_line, why::named};
use anyhow::{Context, Result};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    command::{self, Done, Usage, WithValue},
};
use serde_json::json;

pub const USAGE: &str = "usage: hgl-ai coordinator override step REPO#N assign --reason TEXT \
    [--account ACCOUNT [--model MODEL]] [--thread ID] [--id ID] [--wait SECONDS (default 300)]";
const WAIT: u32 = 300;

/// A step to ask for, and the seconds to wait for its answer.
pub struct Asked {
    request: Draft,
    wait: u32,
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
    if *step != "assign" {
        return Err(usage(format!("the step {step:?} is not served yet")));
    }
    let task = named(task).map_err(|e| usage(e.to_string()))?;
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
            "--account" => value
                .as_object_mut()
                .unwrap()
                .insert("account".into(), json!(text)),
            "--model" => value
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
    body["value"] = value;
    if !crate::schema::accepts("override.coordinator.v2", &body) {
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
    }))
}

/// Send the step and wait for its answer. The hub takes it from the
/// operator's identity alone.
pub async fn send(hub: &dyn Hub, asked: Asked) -> Result<Done> {
    let until = hub.clock().now() + chrono::Duration::seconds(asked.wait.into());
    let reply = match hub.request(asked.request, until).await? {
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
    Ok(Done::new(reply, format!("done{again} {id}\n")))
}
