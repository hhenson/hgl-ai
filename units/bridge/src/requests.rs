//! A build or test wait includes its draft until the service confirms the
//! submission. The same request ID joins a pending request or asks again
//! for its recorded answer, including after a lost reply.
use super::*;

pub(super) type Replays = tokio::task::JoinSet<Result<()>>;

#[derive(Debug)]
pub(super) struct Unknown(pub(super) String);

impl std::fmt::Display for Unknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "outcome unknown for ID {}. Check that ID before retrying",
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
    let mut doc = bus.record(doc).await?;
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

fn draft_for(bus: &Bus, seat: &str, ask: &Value) -> Result<Draft> {
    let request = &ask["request"];
    let kind = match ask["kind"].as_str() {
        Some("build") => "req.builder.run",
        Some("test") => "req.tester.run",
        _ => anyhow::bail!("unexpected request kind"),
    };
    let id = ask["id"].as_str().context("missing request id")?;
    let body = &request["body"];
    let about: kit::About = serde_json::from_value(request["about"].clone())?;
    // The answer to a worker or a topic goes by the seat parts of the
    // envelope. Only a control seat has a name that v2's `notify` can hold.
    let notify = if seat::is_bound(seat) {
        body.get("notify").is_none()
    } else {
        body["notify"] == seat
    };
    ensure!(
        about.ask.as_deref() == Some(id) && notify && body["id"] == ask["ref"],
        "wrong pending request"
    );
    let login: Option<seat::Login> = request
        .get("login")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    let role = request["role"].as_str().context("missing request role")?;
    let version = note_send::version(role, kind).context("invalid request role")?;
    bus.check(&format!("{kind}.v{version}"), body)?;
    seat::stamp(
        Draft::new(kind, body.clone())
            .v(version)
            .id(id)
            .about(about),
        seat,
        role,
        login.as_ref(),
    )
}

/// Whether each request that a control seat still has to send again can be: its replay
/// would end the loop of every seat.
pub(super) fn readable(bus: &Bus, seat: &str, value: &Value) -> bool {
    bindings::list(value, "asks")
        .iter()
        .filter(|ask| ask.get("request").is_some() && dispatch::waiting(ask))
        .all(|ask| {
            let sender = ask["request"]["sender"].as_str();
            sender.is_some_and(is_sender) && draft_for(bus, seat, ask).is_ok()
        })
}

/// Whether `sender` is a bridge, which is what a draft can be sent again through.
pub(super) fn is_sender(sender: &str) -> bool {
    mailbox(sender).is_ok()
}

fn mailbox(sender: &str) -> Result<String> {
    let host = sender
        .strip_prefix("bridge.")
        .context("invalid request sender")?;
    ensure!(
        kit::hub::is_seat(host) && !host.contains('_'),
        "invalid host"
    );
    Ok(format!("doc.bridge.replay.{host}"))
}

// The new lease holder supplies only a reference. Read the original
// draft here, under the identity that the hub bound to its request ID.
async fn resend(
    bus: &Bus,
    reference: &Value,
    until: Time,
    stage: &mut &'static str,
) -> Result<Value> {
    let seat = reference["seat"].as_str().context("invalid seat")?;
    let parts = seat::parts(seat)?;
    if let Some(id) = reference["event"].as_str() {
        ensure!(
            reference["protocol"] == events::REPLAY_PROTOCOL,
            "event replay protocol unavailable"
        );
        let owner = reference["owner"].as_str().context("missing owner")?;
        let authorization = if reference["prepare"] == true {
            None
        } else {
            Some(Revision(
                reference["revision"]
                    .as_u64()
                    .context("missing replay revision")?,
            ))
        };
        *stage = "event";
        let refused =
            events::Event::at_sender(bus, seat, owner, id, authorization, Some(until)).await?;
        return Ok(json!({"event":id,"protocol":events::REPLAY_PROTOCOL,"refused":refused}));
    }
    let key = seat::document(seat);
    *stage = "read-seat";
    let record = bus.hub.doc_get(&key).await?.context("missing seat")?.value;
    *stage = "verify-owner";
    ensure!(
        bindings::holder(&record).is_some_and(|host| reference["owner"] == host)
            && record["seat"] == json!(parts),
        "seat moved"
    );
    *stage = "find-ask";
    let ask = record["asks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["id"] == reference["id"] && a["request"]["sender"] == bus.hub.identity())
        .context("ask no longer pending")?;
    *stage = "draft";
    let draft = draft_for(bus, seat, ask)?;
    *stage = "submit";
    ensure!(bus.hub.clock().now() < until, "replay expired");
    let kit::Answer::Reply(reply) = bus.hub.request(draft.clone(), until).await? else {
        anyhow::bail!("unanswered replay")
    };
    *stage = "check-reply";
    checked(bus, &draft, &reply)?;
    Ok(reply.to_json())
}

fn expiry(entry: &Value) -> Option<Time> {
    kit::clock::parse_stamp(entry["until"].as_str()?)
}

// Each exchange has its own entry, including while the sender is down.
// Reapply only that entry after a concurrent write. Reclaim expired
// requests and replies on the next write to the mailbox.
async fn update_mailbox(bus: &Bus, key: &str, attempt: &str, entry: Value) -> Result<()> {
    loop {
        let old = bus.hub.doc_get(key).await?;
        let revision = old.as_ref().map(|doc| doc.revision);
        let mut entries = old.map_or_else(|| json!({}), |doc| doc.value);
        let now = bus.hub.clock().now();
        if expiry(&entry).is_none_or(|until| until <= now) {
            return Ok(());
        }
        entries
            .as_object_mut()
            .context("invalid replay mailbox")?
            .retain(|_, row| expiry(row).is_some_and(|until| until > now));
        if entry.get("reply").is_some() && entries[attempt].get("request").is_none() {
            return Ok(());
        }
        entries[attempt] = entry.clone();
        match bus.put(key, entries, revision).await {
            Ok(_) => return Ok(()),
            Err(kit::HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

pub(super) async fn exchange(
    bus: &Bus,
    sender: &str,
    seat: &str,
    mut reference: Value,
) -> Result<Value> {
    let key = mailbox(sender)?;
    let owner = bus
        .hub
        .identity()
        .strip_prefix("bridge.")
        .context("invalid owner")?;
    reference["owner"] = json!(owner);
    reference["seat"] = json!(seat);
    let clock = bus.hub.clock();
    let until = kit::clock::whole_second_up(clock.now() + chrono::Duration::seconds(60));
    let attempt = new_id();
    let wait = async {
        let entry = json!({"request":reference,"until":utc_stamp(until)});
        update_mailbox(bus, &key, &attempt, entry).await?;
        // A watch starts at the current revision, including an early reply.
        let mut watch = bus.hub.doc_watch(&key).await?;
        while let Some(doc) = watch.next().await {
            if let Some(reply) = doc?.value[&attempt].get("reply") {
                return Ok(reply.clone());
            }
        }
        anyhow::bail!("replay mailbox closed")
    };
    tokio::select! {
        result = wait => result,
        () = clock.until(until) => anyhow::bail!("unanswered replay"),
    }
}

async fn answer_attempt(
    bus: &Bus,
    key: &str,
    id: String,
    request: Value,
    until: Time,
) -> Result<()> {
    // Uncertain replies leave the seat's journal intact.
    let mut stage = "reference";
    let answer = resend(bus, &request, until, &mut stage)
        .await
        .unwrap_or_else(|error| {
            let request_id = request["id"]
                .as_str()
                .or_else(|| request["event"].as_str())
                .filter(|id| kit::hub::is_id(id))
                .unwrap_or("invalid");
            let category = match error.downcast_ref::<kit::HubError>() {
                Some(kit::HubError::Unreachable { .. }) => "unreachable",
                Some(kit::HubError::Denied { .. }) => "denied",
                Some(kit::HubError::Conflict { .. }) => "conflict",
                Some(kit::HubError::NoRoute(_)) => "unrouted",
                Some(kit::HubError::Invalid(_)) => "invalid",
                None => match stage {
                    "read-seat" | "find-ask" => "missing",
                    "verify-owner" => "moved",
                    "submit" => "unanswered",
                    _ => "invalid",
                },
            };
            tracing::warn!("replay {request_id} failed at {stage} ({category})");
            Value::Null
        });
    let entry = json!({"reply":answer,"until":utc_stamp(until)});
    update_mailbox(bus, key, &id, entry).await
}

// A silent service must not delay other requests to the original sender.
// Watch revisions repeat the pending entries, so start each attempt once.
pub(super) async fn serve_replays(bus: Bus) -> Result<()> {
    let key = mailbox(bus.hub.identity())?;
    let mut inbox = bus.hub.doc_watch(&key).await?;
    let mut started = std::collections::BTreeSet::<String>::new();
    let mut pending = FuturesUnordered::new();
    loop {
        let doc = tokio::select! {
            next = inbox.next() => next.context("replay mailbox closed")??,
            Some(done) = pending.next() => {
                // The asker asks again where the hub was away.
                match done {
                    Err(e) if outage::away(&e) => tracing::warn!("a replay is not answered: {e}"),
                    done => done?,
                }
                continue;
            }
        };
        let entries = doc.value.as_object().context("invalid replay mailbox")?;
        started.retain(|id| entries.contains_key(id));
        for (id, entry) in entries {
            let (Some(request), Some(until)) = (entry.get("request"), expiry(entry)) else {
                continue;
            };
            if until <= bus.hub.clock().now() || !started.insert(id.clone()) {
                continue;
            }
            pending.push(answer_attempt(
                &bus,
                &key,
                id.clone(),
                request.clone(),
                until,
            ));
        }
    }
}

async fn recorded_ready(
    bus: &Bus,
    record: &Document,
    id: &str,
    ready: Option<&(Value, Value)>,
) -> Result<bool> {
    let Some((seat, ask)) = ready else {
        return Ok(false);
    };
    if !replies::ready_recorded(bus, seat, ask).await? {
        return Ok(false);
    }
    // Acceptance is proven independently of this cleanup. If the draft
    // remains, the next replay checks the same record before sending.
    if let Err(e) = resolve(bus, record, id, false).await {
        tracing::warn!("could not clear accepted Ready draft {id}: {e}");
    }
    Ok(true)
}

/// A live Ready gets one immediate recovery before the turn ends. After
/// restart the same lookup precedes replay, even if the seat has moved.
pub(super) async fn replay(
    bus: &Bus,
    record: &Document,
    seat: &str,
    id: &str,
    turn: Option<&str>,
) -> Result<Option<Value>> {
    let (draft, sender, ready) = {
        let doc = bus.record(record).await?;
        let Some(ask) = doc.value["asks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["id"] == id)
        else {
            // A cancellation can win before background replay. A live turn
            // must not hide an uncertain initial save with no durable wait.
            ensure!(turn.is_none(), Unknown(id.into()));
            return Ok(None);
        };
        if let Some(turn) = turn {
            ensure!(
                doc.value["turn"]["id"] == turn && ask["turn"] == turn,
                "turn ended"
            );
        }
        // Even the write that cleared the draft can lose its acknowledgement.
        if ask.get("request").is_none() {
            return Ok(None);
        }
        let ready = (ask["kind"] == "build"
            && ask["purpose"] == "ready"
            && doc.value["seat"]["kind"] == "worker")
            .then(|| (json!({"seat":doc.value["seat"]}), ask.clone()));
        let sender = ask["request"]["sender"]
            .as_str()
            .context("missing sender")?;
        (draft_for(bus, seat, ask)?, sender.to_owned(), ready)
    };
    if recorded_ready(bus, record, id, ready.as_ref()).await? {
        return Ok(None);
    }
    if sender == bus.hub.identity() {
        let sent = submit(bus, record, draft, true).await;
        // The retry may have reached the builder without an answer. Only
        // proven acceptance can end this turn cleanly: a later refusal in
        // background replay cannot report idle for an already ended turn.
        if turn.is_some()
            && sent.as_ref().is_err_and(|e| e.is::<Unknown>())
            && recorded_ready(bus, record, id, ready.as_ref()).await?
        {
            return Ok(None);
        }
        sent.map(Some)
    } else {
        let reply = exchange(bus, &sender, seat, json!({"id":id}))
            .await
            .map_err(|_| Unknown(id.into()))?;
        let message = Message::decode(&serde_json::to_vec(&reply)?, kit::Place::new("replies", 0))
            .map_err(|_| Unknown(id.into()))?;
        submitted(
            bus,
            record,
            &draft,
            true,
            Ok(kit::Answer::Reply(Box::new(message))),
        )
        .await
        .map(Some)
    }
}

impl SeatRt {
    // Drive recovery alongside the inbox. A silent builder must never
    // prevent a lease refresh, an answer note or a cancellation.
    pub(super) async fn resume_sends(&mut self, bus: &Bus) -> Result<()> {
        if self.retiring || self.held.is_some() || !self.replays.is_empty() {
            return Ok(());
        }
        let running = self.running.as_ref().map(|r| r.id.clone());
        let turn = running.as_deref();
        resume(bus, &self.cfg.name, &self.doc, turn, &mut self.replays).await?;
        let topics: Vec<_> = self
            .topics
            .iter()
            .filter(|(name, _)| !self.unread.contains_key(*name))
            .map(|(name, doc)| (name.clone(), doc.clone()))
            .collect();
        for (name, doc) in topics {
            // A topic that another host held moves here with its next note.
            let value = self.read_topic(bus, &name, &doc).await?;
            let host = bus.host()?;
            if value.is_some_and(|value| bindings::host(&value) == Some(host)) {
                let running = running.as_deref();
                let sent = resume(bus, &name, &doc, running, &mut self.replays).await;
                if let Err(error) = sent {
                    self.hold_topic(error)?;
                }
            }
        }
        Ok(())
    }
}

/// Send again what an ended turn of this seat drafted and nobody confirmed.
pub(super) async fn resume(
    bus: &Bus,
    seat: &str,
    record: &Document,
    running: Option<&str>,
    replays: &mut Replays,
) -> Result<()> {
    let doc = bus.record(record).await?;
    for event in events::pending(&doc.value)? {
        if running == Some(event.turn.as_str()) {
            continue;
        }
        let (bus, record, seat) = (bus.direct(), record.clone(), seat.to_owned());
        replays.spawn(async move {
            if let Err(e) = event.replay(&bus, &record, &seat).await {
                tracing::warn!("event {} still pending: {e}", event.id);
            }
            Ok(())
        });
    }
    for ask in doc.value["asks"].as_array().into_iter().flatten() {
        if ask.get("request").is_none()
            || !dispatch::waiting(ask)
            || running.is_some_and(|turn| ask["turn"] == turn)
        {
            continue;
        }
        let id = ask["id"].as_str().context("missing request id")?.to_owned();
        let (bus, record, seat) = (bus.direct(), record.clone(), seat.to_owned());
        replays.spawn(async move {
            match replay(&bus, &record, &seat, &id, None).await {
                // A bind can move a worker while its draft is sent again. An
                // outage leaves the draft, and a beat sends it again.
                Err(e) if e.is::<Unknown>() || outage::away(&e) || seat::is_bound(&seat) => {
                    tracing::warn!("{e}");
                    Ok(())
                }
                other => other.map(|_| ()),
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn a_missing_seat_names_the_replay_and_stage_without_its_payload() {
        let bus = Bus::test_bus();
        let until = bus.hub.clock().now() + tuning::beat();
        let key = mailbox(bus.hub.identity()).unwrap();
        let request = json!({"seat":"desk","id":"ask-42","owner":"private-marker"});
        bus.hub
            .doc_create(
                &key,
                json!({"attempt":{"request":request,"until":utc_stamp(until)}}),
            )
            .await
            .unwrap();
        tuning::tests::capture();
        answer_attempt(&bus, &key, "attempt".into(), request, until)
            .await
            .unwrap();
        let log = tuning::tests::captured();
        assert!(
            log.contains("ask-42") && log.contains("read-seat") && log.contains("missing"),
            "{log}"
        );
        assert!(!log.contains("private-marker"));
        let row = bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(row.value["attempt"].get("reply"), Some(&Value::Null));
    }
}
