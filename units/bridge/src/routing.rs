//! Kit requests have one taker across the fleet. The taker locates the
//! serving host from the fenced seat row. A private, single-slot mailbox
//! per host carries the original message and the owner's reply.
use super::*;

pub(super) fn mailbox(host: &str) -> String {
    format!("doc.bridge.run.{host}")
}

pub(super) fn valid(bus: &Bus, msg: &Message) -> bool {
    let allowed = matches!(msg.env.sender.as_str(), "operator" | "coordinator")
        || (msg.env.sender.starts_with("bridge.")
            && msg.env.role.as_deref() == Some("controller")
            && msg.env.seat.is_some());
    allowed
        && msg.env.kind == "req.bridge.run"
        && msg.env.v == 1
        && (msg.body.get("wait").is_none()
            || (msg.body["decision"]["action"] == "end"
                && msg.body.get("turn").is_none()
                && msg.body.get("warning").is_none()))
        && bus.check("req.bridge.run.v1", &msg.body).is_ok()
}

pub(super) async fn route(bus: &Bus, msg: &Message) -> Result<Option<Reply>> {
    let keys = if let Some(wait) = msg.body.get("wait") {
        if wait["seat"]["kind"] != "control" {
            return Ok(None);
        }
        vec![format!(
            "{}{}",
            dispatch::CONTROL,
            wait["seat"]["name"].as_str().context("no seat")?
        )]
    } else {
        bus.hub.doc_keys(dispatch::CONTROL).await?
    };
    for key in keys {
        let Some(doc) = bus.hub.doc_get(&key).await? else {
            continue;
        };
        if msg.body.get("wait").is_some() {
            if let Some(reply) = service::replay_wait(&doc.value, msg) {
                return Ok(Some(reply));
            }
        } else if doc.value["turn"]["id"] != msg.body["turn"] {
            continue;
        }
        let Some(host) = doc.value["serving"].as_str() else {
            return Ok(None);
        };
        if bus.hub.identity() == format!("bridge.{host}") {
            return Ok(None);
        }
        ensure!(
            kit::hub::is_seat(host) && !host.contains('_'),
            "invalid host"
        );
        let clock = bus.hub.clock();
        let until = msg.env.until.context("missing request deadline")?;
        let key = mailbox(host);
        return tokio::select! {
            result = forward(bus,msg,&key) => result.map(Some),
            () = clock.until(until) => anyhow::bail!("owner did not answer"),
        };
    }
    Ok(None)
}

async fn forward(bus: &Bus, msg: &Message, key: &str) -> Result<Reply> {
    let mut watch = bus.hub.doc_watch(key).await?;
    let mut prev = bus.hub.doc_get(key).await?;
    let attempt = new_id();
    let slot = json!({"attempt":attempt,"request":msg.to_json()});
    // Only overwrite an answered or expired slot. A racing writer waits
    // on the owner's revision, outside its own seat loop.
    loop {
        let busy = prev
            .as_ref()
            .and_then(|d| d.value["request"]["env"]["until"].as_str())
            .and_then(kit::clock::parse_stamp)
            .is_some_and(|t| t > bus.hub.clock().now());
        if !busy {
            match bus
                .put(key, slot.clone(), prev.as_ref().map(|d| d.revision))
                .await
            {
                Ok(_) => break,
                Err(kit::HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        prev = Some(watch.next().await.context("mailbox closed")??);
    }
    while let Some(next) = watch.next().await {
        let value = next?.value;
        if value["attempt"] == attempt
            && let Some(reply) = value.get("reply")
        {
            return Ok(serde_json::from_value(reply.clone())?);
        }
    }
    anyhow::bail!("mailbox closed")
}

impl Bridge {
    pub(super) async fn forwarded(&mut self, doc: Doc) -> Result<()> {
        let Some(request) = doc.value.get("request") else {
            return Ok(());
        };
        let msg = Message::decode(
            &serde_json::to_vec(request)?,
            kit::Place::new("requests", 0),
        )
        .map_err(anyhow::Error::msg)?;
        if !msg
            .env
            .until
            .is_some_and(|t| t > self.bus.hub.clock().now())
        {
            return Ok(());
        }
        let answer = if valid(&self.bus, &msg) {
            self.answer_soft_limit(&msg).await?
        } else {
            Reply::refused("invalid run request")
        };
        let value = json!({"attempt":doc.value["attempt"],"reply":answer});
        match self.bus.put(&doc.name, value, Some(doc.revision)).await {
            Ok(_) | Err(kit::HubError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
