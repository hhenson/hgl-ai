//! A build or test wait includes its draft until the service confirms the
//! submission. The same request ID joins a pending request or asks again
//! for its recorded answer, including after a lost reply.
use super::*;

pub(super) type Replays = tokio::task::JoinSet<Result<()>>;

#[derive(Debug)]
pub(super) struct Unknown(String);

impl std::fmt::Display for Unknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "outcome unknown for request {}. Check that ID before retrying",
            self.0
        )
    }
}
impl std::error::Error for Unknown {}

fn checked(bus: &Bus, request: &Draft, answer: &Message) -> Result<()> {
    bus.check("reply.v1", &answer.body)?;
    let (id, reply) = Reply::of(&answer.body).context("invalid reply")?;
    ensure!(
        Some(&id) == request.id.as_ref()
            && answer.env.kind == kit::hub::reply_kind(&request.kind)
            && answer.env.v == 1,
        "foreign reply"
    );
    if matches!(request.kind.as_str(), "req.builder.run" | "req.tester.run") {
        ensure!(
            reply.state == kit::State::Refused
                || (reply.state == kit::State::Accepted
                    && request.body["id"].is_string()
                    && answer.body["value"]["id"] == request.body["id"]),
            "wrong run reply"
        );
    }
    Ok(())
}

async fn resolve(bus: &Bus, doc: &Document, id: &str, refused: bool) -> Result<()> {
    let mut doc = doc.lock().await;
    let mut next = doc.value.clone();
    let Some(asks) = next.get_mut("asks").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let Some(index) = asks
        .iter()
        .position(|a| a["id"] == id && a.get("request").is_some())
    else {
        // A matching note or end-wait already resolved this ask.
        return Ok(());
    };
    if refused {
        asks.remove(index);
    } else {
        asks[index].as_object_mut().unwrap().remove("request");
    }
    doc.save(bus, next).await
}

pub(super) async fn submit(bus: &Bus, doc: &Document, draft: Draft, replay: bool) -> Result<Value> {
    let until = bus.hub.clock().now() + chrono::Duration::seconds(60);
    let answer = bus.hub.request(draft.clone(), until).await;
    submitted(bus, doc, &draft, replay, answer).await
}

pub(super) async fn submitted(
    bus: &Bus,
    doc: &Document,
    draft: &Draft,
    replay: bool,
    answer: kit::hub::Result<kit::Answer>,
) -> Result<Value> {
    let id = draft.id.as_deref().context("request needs an id")?;
    let journaled = matches!(draft.kind.as_str(), "req.builder.run" | "req.tester.run");
    match answer {
        Ok(kit::Answer::Reply(m)) if checked(bus, draft, &m).is_ok() => {
            if journaled {
                resolve(bus, doc, id, m.body["state"] == "refused")
                    .await
                    .map_err(|_| Unknown(id.into()))?;
            }
            Ok(m.body)
        }
        // NoRoute on the first send is definitive only once restart can
        // no longer replay the draft. Denied can come from the reply reader.
        Err(e @ kit::HubError::NoRoute(_)) if !replay => {
            if journaled {
                resolve(bus, doc, id, true)
                    .await
                    .map_err(|_| Unknown(id.into()))?;
            }
            Err(e.into())
        }
        // Invalid may describe a bad reply after a successful submission.
        // A failed retry cannot disprove an earlier submission either.
        _ => Err(Unknown(id.into()).into()),
    }
}

impl SeatRt {
    // Drive recovery alongside the inbox. A silent builder must never
    // prevent a lease refresh, an answer note or a cancellation.
    pub(super) async fn resume_requests(&mut self, bus: &Bus) -> Result<()> {
        if self.retiring || !self.replays.is_empty() {
            return Ok(());
        }
        let doc = self.doc.lock().await;
        for ask in doc.value["asks"].as_array().into_iter().flatten() {
            let Some(request) = ask.get("request") else {
                continue;
            };
            if self.running.as_ref().is_some_and(|r| ask["turn"] == r.id)
                || request["sender"] != bus.hub.identity()
            {
                continue;
            }
            let kind = match ask["kind"].as_str() {
                Some("build") => "req.builder.run",
                Some("test") => "req.tester.run",
                _ => continue,
            };
            let id = ask["id"].as_str().context("missing request id")?;
            let body = &request["body"];
            let about: kit::About = serde_json::from_value(request["about"].clone())?;
            ensure!(
                about.ask.as_deref() == Some(id)
                    && body["notify"] == self.cfg.name
                    && body["id"] == ask["ref"],
                "wrong pending request"
            );
            bus.check(&format!("{kind}.v1"), body)?;
            let draft = Draft::new(kind, body.clone())
                .id(id)
                .about(about)
                .from_seat(
                    &self.cfg.name,
                    request["role"].as_str().context("missing request role")?,
                );
            let record = self.doc.clone();
            let bus = bus.clone();
            self.replays.spawn(async move {
                // A cancellation can win between scheduling and first send.
                if record.lock().await.value["asks"]
                    .as_array()
                    .is_some_and(|asks| {
                        asks.iter().any(|a| {
                            a["id"] == draft.id.as_deref().unwrap() && a.get("request").is_some()
                        })
                    })
                {
                    match submit(&bus, &record, draft, true).await {
                        Ok(_) => {}
                        Err(e) if e.is::<Unknown>() => tracing::warn!("{e}"),
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            });
        }
        Ok(())
    }
}
