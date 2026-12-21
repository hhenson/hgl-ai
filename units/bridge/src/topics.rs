//! A control seat's topics. A note that names a task runs in that task's own
//! session, with a document and bindings shaped as a worker's. The seat still
//! runs one turn at a time, and its lease decides who starts it.
use super::*;
use bindings::list;
use kit::hub::Seat;

/// What became of a note that names a task.
pub(super) enum Taken {
    Started,
    /// It waits. The loop looks at the next note.
    Waits,
    /// It is acknowledged and out of the queue.
    Over,
}

/// The topic that a note opens or continues. None: it names no task.
pub(super) fn name(seat: &str, msg: &Message) -> Result<Option<String>> {
    let topic = match msg.env.recipient() {
        Some(topic @ Seat::Topic { .. }) => topic,
        _ => {
            let task = dispatch::task(msg);
            let (Some(repo), Some(issue)) = (task["repo"].as_str(), task["issue"].as_u64()) else {
                return Ok(None);
            };
            Seat::Topic {
                name: seat.into(),
                repo: repo.into(),
                issue,
            }
        }
    };
    Ok(Some(seat::key(&topic)?))
}

/// Bind the topic as the control seat's row has it now. None: it is so already.
fn follow(
    value: &Value,
    topic: &Seat,
    cfg: &SeatConfig,
    rules: u64,
    now: Time,
) -> Result<Option<Value>> {
    let row = &cfg.binding;
    if let Some(bound) = bindings::in_force(value)
        && ["host", "account", "model"]
            .iter()
            .all(|k| bound[*k] == row[*k])
    {
        return Ok(None);
    }
    let mut next = if value.is_null() {
        let task = seat::task(topic);
        json!({"seat":topic,"repo":task["repo"],"issue":task["issue"],"bindings":[],"turns":[]})
    } else {
        value.clone()
    };
    if next.get("turn").is_some() {
        // This host holds the seat's lease, so the turn's bridge is gone.
        next = work::ended(&next, &TurnOut::failed("restart"), None, now)?;
    }
    let binding = json!({"number":bindings::next_number(&next),"host":row["host"],
        "account":row["account"],"model":row["model"],"rules":{"revision":rules}});
    bindings::append(&mut next, binding)?;
    Ok(Some(next))
}

/// Mark the task's end where no last turn runs. The clearing follows it.
fn close(value: &Value, seq: u64, now: Time) -> Option<Value> {
    if value.get("ended").is_some() || value.get("turn").is_some() {
        return None;
    }
    let mut next = value.clone();
    next["ended"] = json!({"seq":seq,"ended_at":utc_stamp(now)});
    Some(next)
}

impl SeatRt {
    /// Open the topics that the seat's document lists, and settle what the
    /// bridge before this one left in them.
    pub(super) async fn open_topics(&mut self, bus: &Bus) -> Result<()> {
        let listed: Vec<Seat> = {
            let doc = bus.record(&self.doc).await?;
            list(&doc.value, "topics")
                .iter()
                .map(|t| Ok(serde_json::from_value(t.clone())?))
                .collect::<Result<_>>()?
        };
        for topic in listed {
            let name = seat::key(&topic)?;
            let doc = bus.bound.open(&name);
            let value = {
                let mut doc = doc.lock().await;
                doc.reload(bus).await?;
                doc.value.clone()
            };
            if value.is_null() || value["cleared"] == true {
                self.close_topic(bus, &name).await?;
                continue;
            }
            if bindings::host(&value) == Some(bus.host()?) {
                work::recover(bus, &doc).await?;
            } else if value.get("turn").is_some()
                || value.get("events").is_some()
                || value.get("ended").is_some()
                || list(&value, "asks")
                    .iter()
                    .any(|a| a.get("request").is_some())
            {
                let rules = bus.hub.doc_get(RULES).await?.context("no rules")?;
                self.follow(bus, &doc, &topic, rules.revision.0).await?;
            }
            self.topics.insert(name, doc);
        }
        Ok(())
    }

    async fn follow(&mut self, bus: &Bus, doc: &Document, topic: &Seat, rules: u64) -> Result<()> {
        let now = bus.hub.clock().now();
        let cfg = self.cfg.clone();
        let mut doc = doc.lock().await;
        doc.amend(bus, &|value: &Value| follow(value, topic, &cfg, rules, now))
            .await?;
        work::publish_ends(bus, &mut doc).await
    }

    /// A cleared topic leaves the list that a new session is given.
    pub(super) async fn close_topic(&mut self, bus: &Bus, name: &str) -> Result<()> {
        let topic = json!(seat::parts(name)?);
        self.topics.remove(name);
        let mut doc = bus.record(&self.doc).await?;
        if !list(&doc.value, "topics").contains(&topic) {
            return Ok(());
        }
        let mut next = doc.value.clone();
        next["topics"]
            .as_array_mut()
            .unwrap()
            .retain(|t| *t != topic);
        doc.save(bus, next).await
    }

    /// The seat's document names a topic before the topic has its own.
    async fn list_topic(&mut self, bus: &Bus, name: &str, topic: &Seat) -> Result<()> {
        let topic = json!(topic);
        let mut doc = bus.record(&self.doc).await?;
        if !list(&doc.value, "topics").contains(&topic) {
            let mut next = doc.value.clone();
            next.as_object_mut()
                .unwrap()
                .entry("topics")
                .or_insert(json!([]))
                .as_array_mut()
                .context("invalid topics")?
                .push(topic);
            doc.save(bus, next).await?;
        }
        self.topics.insert(name.into(), bus.bound.open(name));
        Ok(())
    }

    /// An ask from before the seat had topics is in its own document.
    async fn answered(&mut self, bus: &Bus, msg: &Message) -> Result<()> {
        let mut doc = bus.record(&self.doc).await?;
        let mut next = doc.value.clone();
        dispatch::clear_answers(&mut next, msg);
        if next != doc.value {
            doc.save(bus, next).await?;
        }
        Ok(())
    }

    /// Take the pending note `i`, which names a task, to its topic.
    pub(super) async fn on_topic(
        &mut self,
        bus: &Bus,
        state: &RunState,
        opts: &Options,
        turns: &mut Turns,
        i: usize,
        name: &str,
    ) -> Result<Taken> {
        let topic = seat::parts(name)?;
        let delivery = &self.pending[i];
        let msg = delivery.message.as_ref().unwrap().clone();
        let delivered = delivery.delivered;
        ensure!(
            matches!(&topic, Seat::Topic { name, .. } if *name == self.cfg.name),
            "another seat's topic"
        );
        let doc = bus.bound.open(name);
        let mut value = {
            let mut doc = doc.lock().await;
            doc.reload(bus).await?;
            doc.value.clone()
        };
        if value["cleared"] == true {
            let Some(at) = value["cleared_by"]["revision"].as_u64() else {
                return Ok(Taken::Waits);
            };
            self.answered(bus, &msg).await?;
            bound::drop_note(bus, name, at, &msg).await?;
            self.pending[i].ack().await?;
            self.pending.remove(i);
            return Ok(Taken::Over);
        }
        if value.get("ended").is_some() {
            return Ok(Taken::Waits);
        }
        let now = bus.hub.clock().now();
        let last = work::ends_task(&msg);
        let distils = list(&state.rules["context"], "distil").contains(&json!(self.cfg.role));
        self.list_topic(bus, name, &topic).await?;
        self.follow(bus, &doc, &topic, state.revision).await?;
        if last && !(distils && !list(&value, "turns").is_empty()) {
            // The topic ends with no turn. Its clearing drops this note.
            self.answered(bus, &msg).await?;
            doc.lock()
                .await
                .amend(bus, &|value: &Value| Ok(close(value, msg.place.seq, now)))
                .await?;
            return Ok(Taken::Waits);
        }
        value = {
            let mut doc = doc.lock().await;
            doc.reload(bus).await?;
            doc.value.clone()
        };
        let cfg = work::config(name, &value, &state.rules, Some(&self.cfg))?;
        let journal = dispatch::journal(bus, &seat::document(name), &value).await?;
        if state.holding(&cfg, &seat::task(&topic)).is_some()
            || dispatch::waits(list(&value, "asks"), &msg)
            || dispatch::publishing(&value, &journal, &msg)
        {
            return Ok(Taken::Waits);
        }
        let topics = bus.record(&self.doc).await?.value["topics"].clone();
        let order = work::Order {
            cfg: &cfg,
            value: &value,
            control: Some((&self.cfg, topics)),
            note: Some((&msg, delivered)),
            rules: state.revision,
        };
        let job = order.job(bus).await?.context("no job")?;
        match work::begin(bus, &doc, &job, Some(&msg), state.revision).await? {
            work::Begun::Not => Ok(Taken::Waits),
            work::Begun::Over => {
                self.pending[i].ack().await?;
                self.pending.remove(i);
                Ok(Taken::Over)
            }
            work::Begun::Started => {
                self.answered(bus, &msg).await?;
                let control = self.cfg.name.clone();
                let mut run = work::run(bus, opts, cfg, doc.clone(), job, control, turns);
                run.delivery = self.pending.remove(i);
                run.topic = Some(doc);
                self.running = Some(run);
                Ok(Taken::Started)
            }
        }
    }

    pub(super) async fn finish_topic(
        &mut self,
        bus: &Bus,
        doc: Document,
        run: RunningTurn,
        out: Result<TurnOut>,
    ) -> Result<()> {
        let out = out.unwrap_or_else(|_| TurnOut::failed("crashed"));
        ensure!(work::finish(bus, &doc, &run.id, out).await?, "lost turn");
        self.activity.turn_ended(bus.hub.clock().now());
        run.delivery.context("no note")?.ack().await?;
        self.resume_sends(bus).await
    }
}
