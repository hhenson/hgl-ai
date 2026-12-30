//! Script artifact replies on a MemoryHub request stream.

use futures::StreamExt as _;
use serde_json::Value;

use crate::{Deliveries, Hub, HubError, Message, Reply, ScriptedClock, hub::Result};

/// What to do with the next delivered artifact request.
#[derive(Clone, Copy)]
pub enum ArtifactReply<'a> {
    Bytes,
    Silence,
    ReplaceWithRefusal(&'a str),
}

/// Capture and acknowledge one request. Silence advances the scripted clock to
/// the request deadline after settlement. For replacement, drive this step to
/// completion before polling the asker's reply collection.
pub async fn reply_to_artifact(
    unit: &dyn Hub,
    requests: &mut Deliveries,
    clock: &ScriptedClock,
    value: &Value,
    action: ArtifactReply<'_>,
) -> Result<Message> {
    let delivery = requests
        .next()
        .await
        .ok_or_else(|| HubError::Invalid("artifact request stream ended".into()))??;
    let request = delivery
        .message
        .as_ref()
        .map_err(|error| HubError::Invalid(error.reason.clone()))?;
    let deadline = match action {
        ArtifactReply::Silence => Some(
            request
                .env
                .until
                .ok_or_else(|| HubError::Invalid("artifact request has no deadline".into()))?,
        ),
        ArtifactReply::Bytes | ArtifactReply::ReplaceWithRefusal(_) => {
            let replacement = match action {
                ArtifactReply::ReplaceWithRefusal(reason) => {
                    Some((request.reply_target()?, reason))
                }
                _ => None,
            };
            unit.answer(request, Reply::value(value.clone()).body(&request.env.id))
                .await?;
            if let Some((target, reason)) = replacement {
                unit.replace_reply(&target, Reply::refused(reason).body(&request.env.id))
                    .await?;
            }
            None
        }
    };
    delivery.ack().await?;
    if let Some(deadline) = deadline {
        clock.set(deadline);
    }
    Ok(request.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Answer, Clock, Draft,
        hub::memory::{Ev, MemoryHub},
    };
    use serde_json::json;

    #[tokio::test]
    async fn scripts_success_silence_and_replaced_replies() {
        for middle in [
            ArtifactReply::Silence,
            ArtifactReply::ReplaceWithRefusal("gone"),
            ArtifactReply::ReplaceWithRefusal("late"),
        ] {
            let (hub, clock) = MemoryHub::scripted();
            hub.only("req.a.x", &["op"]);
            let asker = hub.connect("op");
            let unit = hub.connect("a");
            let mut requests = unit.requests("a").await.unwrap();
            let value = json!({"size": 2, "mode": 420, "data": "eA=="});
            let first = json!({"bytes": "0-1"});
            let retry = json!({"bytes": "1-2", "taken": "r1"});
            let mut captured = Vec::new();

            for (id, body, action) in [
                ("r1", &first, ArtifactReply::Bytes),
                ("r2", &retry, middle),
                ("r3", &retry, ArtifactReply::Bytes),
            ] {
                let until = clock.now() + chrono::Duration::seconds(30);
                let mut ask = std::pin::pin!(
                    asker.request(Draft::new("req.a.x", (*body).clone()).id(id), until)
                );
                assert!(futures::poll!(&mut ask).is_pending());
                let request = reply_to_artifact(&unit, &mut requests, &clock, &value, action)
                    .await
                    .unwrap();
                let answer = ask.await.unwrap();
                match action {
                    ArtifactReply::Silence => {
                        assert_eq!(clock.now(), until);
                        assert_eq!(answer, Answer::NoAnswer { id: id.into() });
                    }
                    ArtifactReply::Bytes | ArtifactReply::ReplaceWithRefusal(_) => {
                        let expected = match action {
                            ArtifactReply::ReplaceWithRefusal(reason) => Reply::refused(reason),
                            _ => Reply::value(value.clone()),
                        };
                        assert!(
                            matches!(answer, Answer::Reply(reply) if reply.body == expected.body(id))
                        );
                    }
                }
                assert_eq!(request.env.until, Some(until));
                assert_eq!(hub.events(&request.place), [Ev::Ack]);
                captured.push(request);
            }

            let seen: Vec<_> = captured
                .iter()
                .map(|request| (request.env.id.as_str(), &request.body))
                .collect();
            assert_eq!(seen, [("r1", &first), ("r2", &retry), ("r3", &retry)]);

            let replies: Vec<_> = hub
                .replies()
                .into_iter()
                .map(|(_, reply)| reply.body)
                .collect();
            let mut expected = vec![Reply::value(value.clone()).body("r1")];
            if let ArtifactReply::ReplaceWithRefusal(reason) = middle {
                expected.push(Reply::value(value.clone()).body("r2"));
                expected.push(Reply::refused(reason).body("r2"));
            }
            expected.push(Reply::value(value).body("r3"));
            assert_eq!(replies, expected);
        }
    }
}
