//! `req.forge.refresh-risk` and `req.forge.refresh-owner-review`: a fresh read for
//! the coordinator or the lander. The hub holds who may send it. The answer is kept
//! under the request's id until its `until`.
use super::{Answered, Ask, HUB, Kind, Visit};
use crate::adaptor::{Ingress, later, read::transient_lookup};
use crate::fact::{digest, exact_commit};
use hgl_ai_kit::redact::redact;
use hgl_ai_kit::{Hub, HubError, Message, Reply, Time};
use serde_json::{Value, json};
use tokio::sync::oneshot;

const UNCONFIRMED: &str = "saved refresh answer not confirmed in time";

/// The kept answers, by the request's id.
pub(in crate::adaptor) const REFRESHED: &str = "doc.forge.refreshed.";
const LATE: &str = "the forge was not read in time";

// A changed request under the same id is another request.
fn bound(msg: &Message) -> String {
    let env = &msg.env;
    digest(&(&env.kind, env.v, &env.sender, &env.about, &msg.body))
}

struct Wanted {
    kind: Kind,
    repo: String,
    pr: u64,
    head: String,
    visit: Visit,
}

fn wanted(ingress: &Ingress, msg: &Message) -> Result<Wanted, &'static str> {
    let Some(kind) = Kind::of(&msg.env.kind).filter(|_| msg.env.v == 1) else {
        return Err("not a request for a refresh in version 1");
    };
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
    if pr == 0 || !exact_commit(&head) || !ingress.docs.queue(kind).full.contains_key(&repo) {
        return Err("the pull request is not this adaptor's");
    }
    Ok(Wanted {
        kind,
        repo,
        pr,
        head,
        visit,
    })
}

/// A request that the next attempt answers.
pub(in crate::adaptor) struct Waiting {
    key: String,
    own: String,
    until: Option<Time>,
    receive: oneshot::Receiver<Answered>,
}

/// The answer. Where `Later` sends it, this is only what the kit is told: nobody
/// gets that.
pub(in crate::adaptor) async fn answer(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Reply {
    if ingress.later.join(msg) {
        return Reply::accepted();
    }
    let waiting = match take(ingress, hub, msg).await {
        Ok(waiting) => waiting,
        Err(reply) => return reply,
    };
    match ingress.later.hold(msg, later::Waiting::Refresh(waiting)) {
        None => Reply::accepted(),
        Some(waiting) => waiting.reply(ingress, hub).await,
    }
}

// Ask for the attempt, or give the answer that is there already.
async fn take(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<Waiting, Reply> {
    let wanted = wanted(ingress, msg).map_err(Reply::refused)?;
    let key = format!("{REFRESHED}{}", msg.env.id);
    let own = bound(msg);
    if let Some(reply) = saved(ingress, hub, &key, &own, msg.env.until).await? {
        return Err(reply);
    }
    let until = msg.env.until;
    // Given again after its answer was removed, or after a stop.
    if until.is_some_and(|until| until <= hub.clock().now()) {
        return Err(Reply::refused(LATE));
    }
    let (send, receive) = oneshot::channel();
    ingress.docs.queue(wanted.kind).ask(
        &(wanted.repo, wanted.pr),
        Ask {
            id: msg.env.id.clone(),
            asker: Some((wanted.head, wanted.visit, send)),
        },
    );
    Ok(Waiting {
        key,
        own,
        until,
        receive,
    })
}

impl Waiting {
    /// Once the attempt has settled, or at the request's `until`.
    pub async fn reply(self, ingress: &Ingress, hub: &dyn Hub) -> Reply {
        let Self {
            key,
            own,
            until,
            receive,
        } = self;
        let clock = hub.clock();
        let late = async {
            match until {
                Some(until) => clock.until(until).await,
                None => std::future::pending().await,
            }
        };
        let answered = tokio::select! {
            biased;
            answer = receive => answer.unwrap_or(Answered::Refused("the read was given up")),
            // Not kept: a repeat is late too.
            () = late => return Reply::refused(LATE),
        };
        let reply = match answered {
            Answered::Done { revision, refresh } => {
                Reply::value(json!({"revision":revision.0,"refresh":refresh}))
            }
            Answered::Refused(why) => Reply::refused(why),
        };
        // The answer is given only once a repeat can find it.
        loop {
            let value = json!({"bound":own,"reply":reply,"until":until});
            match hub.doc_create(&key, value).await {
                Ok(_) => {
                    if let Some(until) = until {
                        ingress.later.forget(key, until);
                    }
                    return reply;
                }
                Err(HubError::Conflict { .. }) => {
                    return match saved(ingress, hub, &key, &own, until).await {
                        Ok(Some(first)) if first == reply.clone().repeated() => reply,
                        Ok(Some(first)) => first,
                        Err(reply) => reply,
                        _ => Reply::refused(HUB),
                    };
                }
                Err(e) => {
                    tracing::warn!(key=%redact(&key),error=%redact(&e.to_string()),"create refresh answer failed");
                    if !transient_lookup(&e) {
                        return Reply::refused(HUB);
                    }
                    if let Some(end) = until {
                        // A commit with no reply still needs removal.
                        ingress.later.forget(key.clone(), end);
                        if clock.now() >= end {
                            return Reply::refused(UNCONFIRMED);
                        }
                    }
                    ingress.docs.risk.wait(hub).await;
                    if until.is_some_and(|end| clock.now() >= end) {
                        return Reply::refused(UNCONFIRMED);
                    }
                }
            }
        }
    }
}

async fn saved(
    ingress: &Ingress,
    hub: &dyn Hub,
    key: &str,
    own: &str,
    until: Option<Time>,
) -> Result<Option<Reply>, Reply> {
    let clock = hub.clock();
    let read = async {
        loop {
            match hub.doc_get(key).await {
                Ok(doc) => return Ok(doc),
                Err(e) => {
                    tracing::warn!(key=%redact(key),error=%redact(&e.to_string()),"read refresh answer failed");
                    if !transient_lookup(&e) {
                        return Err(Reply::refused(HUB));
                    }
                    let Some(end) = until else {
                        return Err(Reply::refused(UNCONFIRMED));
                    };
                    if clock.now() >= end {
                        return Err(Reply::refused(UNCONFIRMED));
                    }
                    ingress.docs.risk.wait(hub).await;
                    if clock.now() >= end {
                        return Err(Reply::refused(UNCONFIRMED));
                    }
                }
            }
        }
    };
    let doc = match until {
        None => read.await?,
        Some(end) => tokio::select! {
            biased;
            result = read => result?,
            () = clock.until(end) => {
                tracing::warn!(key=%redact(key),"refresh answer lookup expired");
                return Err(Reply::refused(UNCONFIRMED));
            }
        },
    };
    let Some(doc) = doc else {
        return Ok(None);
    };
    if let Ok(Some(end)) = serde_json::from_value::<Option<Time>>(doc.value["until"].clone()) {
        ingress.later.forget(key.to_owned(), end);
    }
    if doc.value["bound"] != own {
        return Ok(Some(Reply::refused("the id names another request")));
    }
    serde_json::from_value::<Reply>(doc.value["reply"].clone())
        .map(|reply| Some(reply.repeated()))
        .map_err(|_| Reply::refused(HUB))
}
