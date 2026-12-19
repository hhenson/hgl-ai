use super::*;
use kit::{Check, Ctx, Service, Unit};

pub(super) struct RunRequest {
    pub msg: Message,
    pub reply: oneshot::Sender<Reply>,
}

struct Inbox {
    requests: mpsc::Sender<RunRequest>,
    task: tokio::task::JoinHandle<Result<()>>,
    bus: Bus,
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait::async_trait]
impl Unit for Inbox {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        vec![if self.task.is_finished() {
            Check::fail("seats", "seat loop stopped", "restart the bridge")
        } else {
            Check::ok("seats", "watching rules")
        }]
    }

    async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
        if !routing::valid(&self.bus, msg) {
            return Reply::refused("invalid run request");
        }
        match routing::route(&self.bus, msg).await {
            Ok(Some(reply)) => return reply,
            Err(_) => return Reply::refused("cannot confirm outcome at serving bridge"),
            Ok(None) => {}
        }
        let (reply, rx) = oneshot::channel();
        let _ = self
            .requests
            .send(RunRequest {
                msg: msg.clone(),
                reply,
            })
            .await;
        rx.await
            .unwrap_or_else(|_| Reply::refused("seat loop stopped"))
    }
}

pub(super) async fn start(
    hub: Arc<dyn Hub>,
    opts: Options,
    boot: Time,
) -> kit::hub::Result<kit::Running> {
    let host = opts.host.clone();
    if hub.identity() != format!("bridge.{host}") || !kit::hub::is_seat(&host) || host.contains('_')
    {
        return Err(kit::HubError::Invalid("wrong host identity".into()));
    }
    let contracts =
        Contracts::open(std::slice::from_ref(&opts.contracts)).map_err(kit::HubError::Invalid)?;
    let bus = Bus {
        hub: hub.clone(),
        contracts: Arc::new(Mutex::new(contracts)),
    };
    let (requests, rx) = mpsc::channel(16);
    let rules = hub.doc_watch(RULES).await?;
    let drain = Drain::load(&bus, &host).await?;
    let boot_stamp = utc_stamp(boot);
    let state = RunState {
        retiring_docs: hub.doc_keys(dispatch::CONTROL).await?,
        stopped: drain
            .rows
            .values()
            .any(|row| row["body"]["outcome"] == "stopped" && row["body"]["boot"] == boot_stamp),
        ..Default::default()
    };
    let bridge = Bridge {
        opts,
        bus: bus.clone(),
        boot: boot_stamp,
        seats: BTreeMap::new(),
        state,
        turns: Turns::new(),
        drain,
    };
    let replay_bus = bus.clone();
    let task = tokio::spawn(async move {
        let result = tokio::select! {
            result = bridge.serve_inbox(rules, rx) => result,
            result = requests::serve_replays(replay_bus) => result,
        };
        if let Err(e) = &result {
            tracing::error!("seat loop stopped: {e}");
        }
        result
    });
    Service::new("bridge", env!("CARGO_PKG_VERSION"), hub)
        .boot(boot, Some(&host))
        .started(bus.hub.clock().now())
        .start(Inbox {
            requests,
            task,
            bus,
        })
        .await
}

// Private outbox, keyed by host. A hold id is never reused. A stopped
// decision protects the boot on which the drain actually finished.
pub(super) struct Drain {
    name: String,
    revision: Option<Revision>,
    rows: BTreeMap<u64, Value>,
}

impl Drain {
    async fn load(bus: &Bus, host: &str) -> kit::hub::Result<Self> {
        let name = format!("doc.bridge.drains.{host}");
        let doc = bus.hub.doc_get(&name).await?;
        let rows = match &doc {
            Some(d) => serde_json::from_value(d.value.clone())
                .map_err(|_| kit::HubError::Invalid("invalid drain record".into()))?,
            None => BTreeMap::new(),
        };
        Ok(Self {
            name,
            revision: doc.map(|d| d.revision),
            rows,
        })
    }

    async fn save(&mut self, bus: &Bus) -> Result<()> {
        self.revision = Some(bus.put(&self.name, json!(self.rows), self.revision).await?);
        Ok(())
    }
}

impl Bridge {
    async fn remember_holds(&mut self) -> Result<()> {
        let host = &self.opts.host;
        let mut changed = false;
        for hold in self.state.holds.iter().filter(|h| h.restart_for(host)) {
            self.drain.rows.entry(hold.id).or_insert_with(|| {
                changed = true;
                json!({"id":new_id(),"body":{"hold":hold.id,"rules":self.state.revision,"host":host,
                    "draining_since":utc_stamp(self.bus.hub.clock().now()),"boot":self.boot}})
            });
        }
        if changed {
            self.drain.save(&self.bus).await?;
        }
        Ok(())
    }
    async fn drain(&mut self, current: bool) -> Result<()> {
        let host = &self.opts.host;
        let mut changed = false;
        for (id, row) in &mut self.drain.rows {
            if row["body"].get("outcome").is_none() && !self.state.invalid {
                if !self
                    .state
                    .holds
                    .iter()
                    .any(|h| h.id == *id && h.restart_for(host))
                {
                    row["body"]["outcome"] = json!("not-stopped");
                } else if current
                    && self.turns.is_empty()
                    && self.state.unavailable.is_empty()
                    && self.state.retiring_docs.is_empty()
                    && self.state.retirements.is_empty()
                {
                    row["body"]["boot"] = json!(self.boot);
                    row["body"]["outcome"] = json!("stopped");
                    self.state.stopped = true;
                    row["body"]["seats"] = json!(
                        self.seats
                            .values()
                            .map(|s| s.cfg.seat())
                            .collect::<Vec<_>>()
                    );
                } else {
                    continue;
                }
                changed = true;
            }
        }
        if changed {
            self.drain.save(&self.bus).await?;
        }
        let mut published = false;
        for row in self.drain.rows.values_mut() {
            if row.get("published").is_none() && row["body"].get("outcome").is_some() {
                self.bus
                    .publish_once(
                        "evt.bridge.drain",
                        2,
                        row["id"].as_str().context("no drain id")?,
                        &row["body"],
                    )
                    .await?;
                row["published"] = json!(true);
                published = true;
            }
        }
        if published {
            self.drain.save(&self.bus).await?;
        }
        Ok(())
    }

    pub(super) async fn reconcile(&mut self) -> Result<()> {
        self.remember_holds().await?;
        let current =
            !self.state.invalid && dispatch::current(&self.bus, self.state.revision).await?;
        let retiring: Vec<_> = self
            .seats
            .values()
            .filter(|s| s.retiring && s.running.is_none())
            .map(|s| s.cfg.name.clone())
            .collect();
        for name in retiring {
            let mut s = self.seats.remove(&name).unwrap();
            s.beat(&self.bus, &self.state).await?;
            s.replays.shutdown().await;
            self.retire(s.doc, s._lock).await?;
        }
        // Advertise the held seats before answering stopped.
        if self
            .state
            .holds
            .iter()
            .any(|h| h.restart_for(&self.opts.host))
            && !self.state.stopped
        {
            for s in self.seats.values_mut() {
                s.beat(&self.bus, &self.state).await?;
            }
        }
        // Invalid rules block new decisions, never replay of a durable one.
        self.drain(current).await?;
        for seat in self.seats.values_mut() {
            if current && !self.state.stopped {
                seat.start_next(&self.bus, &self.state, &self.opts, &mut self.turns)
                    .await?;
            }
            seat.beat(&self.bus, &self.state).await?;
        }
        Ok(())
    }

    pub(super) async fn answer_soft_limit(&mut self, msg: &Message) -> Result<Reply> {
        let body = &msg.body;
        if let Some(wait) = body.get("wait") {
            let Some(seat) = self
                .seats
                .values()
                .find(|s| !s.retiring && s.cfg.seat() == wait["seat"])
            else {
                return Ok(Reply::refused("seat is not served here"));
            };
            let mut doc = seat.doc.lock().await;
            if let Some(reply) = replay_wait(&doc.value, msg) {
                return Ok(reply);
            }
            let mut next = doc.value.clone();
            let Some(asks) = next.get_mut("asks").and_then(Value::as_array_mut) else {
                return Ok(Reply::refused("seat is not waiting"));
            };
            let Some(i) = asks.iter().position(|a| {
                dispatch::waiting(a) && a["id"] == wait["ask"] && a["task"] == wait["task"]
            }) else {
                let ids = asks
                    .iter()
                    .filter(|a| dispatch::waiting(a))
                    .filter_map(|a| a["id"].as_str())
                    .collect::<Vec<_>>();
                return Ok(Reply::refused(if ids.is_empty() {
                    "seat is not waiting".to_owned()
                } else {
                    format!("seat is waiting on {}", ids.join(", "))
                }));
            };
            asks.remove(i);
            let receipts = next
                .as_object_mut()
                .unwrap()
                .entry("wait_ends")
                .or_insert(json!({}))
                .as_object_mut()
                .context("invalid wait receipts")?;
            receipts.insert(
                msg.env.id.clone(),
                json!({"env":msg.env.fixed(),"body":body,"reply":Reply::done()}),
            );
            doc.save(&self.bus, next).await?;
            return Ok(Reply::done());
        }
        if let Some(run) = self
            .seats
            .values_mut()
            .filter_map(|s| s.running.as_mut())
            .find(|r| r.id == body["turn"])
        {
            return Ok(run.answer(body, &msg.env.sender));
        }
        Ok(Reply::value(json!({"running":false})))
    }
}

pub(super) fn replay_wait(value: &Value, msg: &Message) -> Option<Reply> {
    let saved = value.get("wait_ends")?.get(&msg.env.id)?;
    if saved["env"] == msg.env.fixed()
        && saved["body"] == msg.body
        && saved["reply"]["state"] == "done"
    {
        Some(Reply::done().repeated())
    } else {
        Some(Reply::refused("request ID already used"))
    }
}

impl RunningTurn {
    fn answer(&mut self, body: &Value, by: &str) -> Reply {
        if self.ending {
            return if body["decision"]["action"] == "end" {
                Reply::done()
            } else {
                Reply::refused("turn is ending")
            };
        }
        let mut warning = self.warning.lock().unwrap();
        let mut line = json!({"v":1,"by":by,"turn":self.id,"decision":body["decision"],"reason":body["reason"]});
        if let Some(id) = body["warning"].as_str() {
            if warning.as_deref() != Some(id) {
                return Reply::refused("warning is no longer current");
            }
            line["warning"] = json!(id);
        }
        if self.decision.try_send(line).is_err() {
            return Reply::refused("turn no longer listening");
        }
        self.ending = body["decision"]["action"] == "end";
        *warning = None;
        Reply::accepted()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn go_on_applies_to_the_live_warning_and_rejects_stale_and_duplicate_answers() {
        let (decision, mut answers) = mpsc::channel(4);
        let (env, body) = Draft::new("note.assign", json!({}))
            .stamp("coordinator", &kit::ScriptedClock::at_epoch());
        let delivery = Delivery::detached(Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        });
        let mut run = RunningTurn {
            id: "turn".into(),
            decision,
            delivery,
            warning: Arc::new(Mutex::new(Some("soft-limit-current".into()))),
            ending: false,
        };
        let mut answer = json!({"warning":"soft-limit-old","decision":{"action":"go-on","after_secs":30},"reason":"finishing"});
        assert_eq!(
            run.answer(&answer, "coordinator").state,
            kit::State::Refused
        );
        answer["warning"] = json!("soft-limit-current");
        assert_eq!(
            run.answer(&answer, "coordinator").state,
            kit::State::Accepted
        );
        assert_eq!(
            run.answer(&answer, "coordinator").state,
            kit::State::Refused
        );
        let reply = answers.recv().await.unwrap();
        assert_eq!(reply["turn"], "turn");
        assert_eq!(reply["decision"]["after_secs"], 30);
        let end = json!({"decision":{"action":"end"},"reason":"finished"});
        assert_eq!(run.answer(&end, "operator").state, kit::State::Accepted);
        assert_eq!(run.answer(&end, "operator").state, kit::State::Done);
        assert_eq!(run.answer(&answer, "operator").state, kit::State::Refused);
        let reply = answers.recv().await.unwrap();
        assert_eq!(reply["decision"]["action"], "end");
        assert!(reply.get("warning").is_none());
        assert!(answers.try_recv().is_err());
    }
}
