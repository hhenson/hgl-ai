//! `req.forge.refresh`: a fresh read for the coordinator or the lander. The hub
//! holds who may send it. The answer is kept under the request's id.
use super::{Answered, Ask, HUB, Visit};
use crate::adaptor::{Ingress, read::backoff, read::transient_lookup};
use crate::fact::{digest, exact_commit};
use hgl_ai_kit::{Hub, HubError, Message, Reply};
use serde_json::{Value, json};
use tokio::sync::oneshot;

pub(in crate::adaptor) const REQUEST: &str = "req.forge.refresh";

// A changed request under the same id is another request.
fn bound(msg: &Message) -> String {
    let env = &msg.env;
    digest(&(&env.kind, env.v, &env.sender, &env.about, &msg.body))
}

struct Wanted {
    repo: String,
    pr: u64,
    head: String,
    visit: Visit,
}

fn wanted(ingress: &Ingress, msg: &Message) -> Result<Wanted, &'static str> {
    let what = msg.body["what"].as_object();
    let asked = |name: &str| what.and_then(|w| w.get(name));
    let valid = |name: &str| asked(name).is_none_or(|v| *v == true);
    if msg.env.v != 1 || !valid("risk") || !valid("owner-review") {
        return Err("not a request of req.forge.refresh.v1");
    }
    if asked("owner-review").is_some() {
        return Err("this adaptor does not write the owner review yet");
    }
    if asked("risk").is_none() {
        return Err("the request names no document");
    }
    let visit = &msg.body["visit"];
    let push = visit.get("push");
    let visit = match (visit["by"].as_str(), push.and_then(Value::as_u64)) {
        (Some("opened"), None) if push.is_none() => Visit::Opened,
        (Some("push"), Some(id)) if id > 0 => Visit::Push(id),
        _ => return Err("the request names no known visit"),
    };
    let about = msg.env.about.clone().unwrap_or_default();
    let (Some(repo), Some(pr), Some(head)) = (about.repo, about.pr, about.head) else {
        return Err("the request names no repository, pull request and head");
    };
    if pr == 0 || !exact_commit(&head) || !ingress.risk.full.contains_key(&repo) {
        return Err("the pull request is not this adaptor's");
    }
    Ok(Wanted {
        repo,
        pr,
        head,
        visit,
    })
}

pub(in crate::adaptor) async fn answer(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Reply {
    let wanted = match wanted(ingress, msg) {
        Ok(wanted) => wanted,
        Err(why) => return Reply::refused(why),
    };
    let key = format!("doc.forge.refreshed.{}", msg.env.id);
    let own = bound(msg);
    match saved(hub, &key, &own).await {
        Ok(None) => (),
        Ok(Some(reply)) => return reply,
        Err(_) => return Reply::refused(HUB),
    }
    let (send, receive) = oneshot::channel();
    ingress.risk.ask(
        &(wanted.repo, wanted.pr),
        Ask {
            id: msg.env.id.clone(),
            asker: Some((wanted.head, wanted.visit, send)),
        },
    );
    let clock = hub.clock();
    let late = async {
        match msg.env.until {
            Some(until) => clock.until(until).await,
            None => std::future::pending().await,
        }
    };
    let answered = tokio::select! {
        biased;
        answer = receive => answer.unwrap_or(Answered::Refused("the read was given up")),
        () = late => Answered::Refused("the forge was not read in time"),
    };
    let reply = match answered {
        Answered::Done { revision, refresh } => {
            Reply::value(json!({"risk":{"revision":revision.0,"refresh":refresh}}))
        }
        Answered::Refused(why) => Reply::refused(why),
    };
    // The answer is given only once a repeat can find it.
    loop {
        let value = json!({"bound":own,"reply":reply});
        match hub.doc_create(&key, value).await {
            Ok(_) => return reply,
            Err(HubError::Conflict { .. }) => {
                return match saved(hub, &key, &own).await {
                    Ok(Some(first)) if first == reply.clone().repeated() => reply,
                    Ok(Some(first)) => first,
                    _ => Reply::refused(HUB),
                };
            }
            Err(e) if transient_lookup(&e) => backoff(hub).await,
            Err(_) => return Reply::refused(HUB),
        }
    }
}

async fn saved(hub: &dyn Hub, key: &str, own: &str) -> Result<Option<Reply>, HubError> {
    let doc = loop {
        match hub.doc_get(key).await {
            Ok(doc) => break doc,
            Err(e) if transient_lookup(&e) => backoff(hub).await,
            Err(e) => return Err(e),
        }
    };
    let Some(doc) = doc else {
        return Ok(None);
    };
    if doc.value["bound"] != own {
        return Ok(Some(Reply::refused("the id names another request")));
    }
    serde_json::from_value::<Reply>(doc.value["reply"].clone())
        .map(|reply| Some(reply.repeated()))
        .map_err(|_| HubError::Invalid(format!("cannot read {key}")))
}
