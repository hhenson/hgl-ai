//! `hgl-ai coordinator again ESCALATION --reason TEXT` (#3683): the controller
//! gives a worker that stands still one more turn. It sends
//! `req.coordinator.again`, by the relay of the seat's turn. The service
//! decides it (dispatch/routing/one_more.rs).
use crate::{Task, Tuning, redact::single_line, review::scope};
use anyhow::{Context, Result};
use hgl_ai_kit::{
    About, Answer, Draft, Hub, Reply, State,
    command::{self, Done, Usage, WithValue},
    read_key_token,
};
use serde_json::{Value, json};

pub const USAGE: &str = "usage: hgl-ai coordinator again ESCALATION --reason TEXT";
const TASKS: &str = "doc.state.task.";

/// A turn to ask for.
pub struct Asked {
    escalation: String,
    body: Value,
}

/// The turn that the arguments ask for, or none where they ask something else.
/// It fails before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Asked>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (["again", rest @ ..] | ["coordinator", "again", rest @ ..]) = args.as_slice() else {
        return Ok(None);
    };
    let usage = |why: &str| anyhow::Error::from(Usage(format!("{why}; {USAGE}")));
    if ctx.request.is_some() {
        return Err(usage("no request file is taken"));
    }
    let [escalation, "--reason", reason] = rest else {
        return Err(usage("it takes one escalation and one reason"));
    };
    if reason.trim().is_empty() {
        return Err(usage("the reason is empty"));
    }
    let body = json!({"escalation":escalation,"reason":reason});
    if !crate::schema::accepts("req.coordinator.again.v1", &body) {
        return Err(usage(
            "the escalation is the ID of a decision, and the reason has at most 1024 characters",
        ));
    }
    Ok(Some(Asked {
        escalation: (*escalation).to_owned(),
        body,
    }))
}

/// The task of an escalation of a worker. Its ID ends in the task's digest, and
/// a turn reads no event, so look for the task among those that state has.
async fn task_of(hub: &dyn Hub, escalation: &str) -> Result<Task> {
    let digest = escalation.rsplit('-').next().unwrap_or_default();
    let names = hub.doc_keys(TASKS).await?;
    let mut tasks = names.iter().filter_map(|name| {
        let (repo, issue) = name.strip_prefix(TASKS)?.rsplit_once('.')?;
        Some(Task {
            repo: read_key_token(repo).ok()?,
            issue: issue.parse().ok()?,
        })
    });
    tasks.find(|t| scope(t) == digest).with_context(|| {
        format!("{escalation} is no escalation of a worker of a task that state has")
    })
}

/// Send the request and wait for its answer, as long as the live rules say, or
/// else the host's figures.
pub async fn send(hub: &dyn Hub, asked: Asked, tuning: &Tuning) -> Result<Done> {
    let Task { repo, issue } = task_of(hub, &asked.escalation).await?;
    let request = Draft::new("req.coordinator.again", asked.body).about(About {
        repo: Some(repo.clone()),
        issue: Some(issue),
        ..About::default()
    });
    let wait =
        chrono::Duration::seconds(tuning.for_command(hub).await.again_request_seconds as i64);
    let until = hub.clock().now() + wait;
    let reply = match hub.request(request, until).await? {
        Answer::Reply(m) => m.body,
        // Asked again, it is refused as answered before if it was taken.
        Answer::NoAnswer { id } => {
            return Err(WithValue::new(
                anyhow::anyhow!(
                    "no answer to {id}, so the outcome is unknown; ask again: an escalation is \
                     answered once"
                ),
                json!({"id":id}),
            )
            .into());
        }
    };
    let (_, answer) = Reply::of(&reply).context("invalid reply")?;
    if answer.state == State::Refused {
        let reason = answer.with_reason().reason.unwrap_or_default();
        let why = format!("refused: {}", single_line(&reason, usize::MAX));
        return Err(WithValue::new(anyhow::Error::msg(why), reply).into());
    }
    let decision = reply["value"]["id"].as_str().context("invalid reply")?;
    let said = format!("one more turn for the worker of {repo}#{issue}: {decision}\n");
    Ok(Done::new(reply, said))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test]
    async fn the_command_waits_as_long_as_the_live_rules_say() {
        let (bus, _) = MemoryHub::scripted();
        bus.rights(&json!({"unit":"coordinator","identity":"coordinator",
            "request":[{"name":"req.coordinator.again","senders":["controller"]}]}));
        let task = Task {
            repo: "demo".into(),
            issue: 12,
        };
        let state = bus.connect("state");
        let key = format!("{TASKS}demo.12");
        state.doc_create(&key, json!({})).await.unwrap();
        let ctx = command::Ctx {
            args: [
                "again",
                &format!("idle-1-{}", scope(&task)),
                "--reason",
                "r",
            ]
            .map(str::to_owned)
            .to_vec(),
            ..Default::default()
        };
        let host = Tuning {
            again_request_seconds: 50,
            ..Tuning::default()
        };
        let (hub, service) = (bus.connect("controller"), bus.connect("coordinator"));
        let mut requests = service.requests("coordinator").await.unwrap();
        for seconds in [50, 600] {
            if seconds == 600 {
                let live = json!({"coordinator":{"again_request_seconds":600}});
                let rules = bus.connect("rules");
                rules
                    .doc_create(crate::dispatch::RULES, live)
                    .await
                    .unwrap();
            }
            let asked = asked(&ctx).unwrap().unwrap();
            let answer = async {
                let d = requests.next().await.unwrap().unwrap();
                let m = d.message.clone().unwrap();
                let body = Reply::refused("no").body(&m.env.id);
                service.answer(&m, body).await.unwrap();
                // One that is not acked comes again in place of the next.
                d.ack().await.unwrap();
                m
            };
            let (sent, m) = tokio::join!(send(&hub, asked, &host), answer);
            assert_eq!(sent.unwrap_err().to_string(), "refused: no");
            let wait = m.env.until.unwrap() - m.env.time;
            assert_eq!(wait.num_seconds(), seconds);
        }
    }
}
