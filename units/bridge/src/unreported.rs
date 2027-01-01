//! The end of a wait for a helper's report that never comes (hgl-ai#4217). A
//! debug or tests ask names no seat, so nobody may serve it. Once it is older
//! than `helper_report_s`, this bridge says so to the asker by note.report.v2,
//! once for each ask, and the asker's turn goes on.
use super::*;
use bindings::list;
use kit::hub::Seat;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// What was asked for, and the worker that would report. None: the wait is of
/// another kind.
fn helper(ask: &Value) -> Option<(&'static str, &'static str, &'static str)> {
    match ask["kind"].as_str() {
        Some("debug") => Some(("debug", "debug", "debugger")),
        Some("tests") => Some(("tests", "test", "test writer")),
        _ => None,
    }
}

/// When an ask went out. None: it has not, or the hub let its event go and its
/// row does not say. A turn's id begins with the time when the turn did.
async fn asked_at(bus: &Bus, ask: &Value, id: &str) -> Result<Option<Time>> {
    Ok(match bus.hub.fetch(id).await? {
        Some(event) => Some(event.env.time),
        None => began(ask),
    })
}

fn began(ask: &Value) -> Option<Time> {
    kit::clock::parse_stamp(ask["turn"].as_str()?.get(..16)?)
}

// Only the independent reads survive a maintenance deadline. Check the
// live ask and pending replies again before consuming them or sending.
type Answers = (Result<Option<Time>>, kit::hub::Result<bool>, Result<bool>);
pub(super) struct Lookup {
    ask: Value,
    task: Value,
    read: futures::future::BoxFuture<'static, Answers>,
}
pub(super) type Lookups = BTreeMap<String, Lookup>;

/// Send the word for each overdue ask of the seat document `value`, whose notes
/// not yet taken are `pending`. `told` holds the asks that need no other look.
async fn tell<'a>(
    bus: &Bus,
    value: &Value,
    pending: impl Iterator<Item = &'a Delivery> + Clone,
    limit_s: u32,
    told: &mut BTreeSet<String>,
    lookups: &mut Lookups,
) -> Result<()> {
    lookups.retain(|id, lookup| {
        !told.contains(id)
            && list(value, "asks").contains(&lookup.ask)
            && dispatch::ask_task(value, &lookup.ask) == lookup.task
    });
    let overdue =
        |at: Time| bus.hub.clock().now() - at >= chrono::Duration::seconds(limit_s.into());
    for ask in list(value, "asks") {
        let Some((of, role, title)) = helper(ask) else {
            continue;
        };
        let id = ask["id"].as_str().context("missing ask id")?;
        // An ask is no older than its turn, so most need no read of the hub.
        if told.contains(id) || began(ask).is_some_and(|at| !overdue(at)) {
            continue;
        }
        // A draft that is not on the hub yet waits for nobody.
        let draft = |e: &Value| e["id"] == id || e["id"] == ask["event_id"];
        if list(value, "events").iter().any(draft) {
            continue;
        }
        // The report, or this word, is here and waits for the asker's turn. One that is
        // not proven ends no wait, and is held until this word does.
        let mut here = false;
        for msg in pending.clone().filter_map(|d| d.message.as_ref().ok()) {
            here = here || replies::prove(bus, value, ask, msg).await?.is_some();
        }
        if here {
            continue;
        }
        let to: Seat = serde_json::from_value(value["seat"].clone())?;
        let digest = Sha256::digest(format!("{}\0{id}", seat::key(&to)?));
        let note = format!("no-report-{digest:x}");
        // Independent reads for a possibly overdue ask share one round trip.
        let task = dispatch::ask_task(value, ask);
        let lookup = lookups.entry(id.into()).or_insert_with(|| {
            let bus = bus.clone();
            let ask = ask.clone();
            let task = task.clone();
            let note = note.clone();
            let id = id.to_owned();
            Lookup {
                ask: ask.clone(),
                task: task.clone(),
                read: Box::pin(async move {
                    let (asked, sent, assigned) = tokio::join!(
                        asked_at(&bus, &ask, &id),
                        bus.hub.fetch(&note),
                        bound(&bus, role, &task)
                    );
                    (asked, sent.map(|m| m.is_some()), assigned)
                }),
            }
        });
        let (asked, sent, assigned) = (&mut lookup.read).await;
        lookups.remove(id);
        if asked?.is_some_and(|at| !overdue(at)) {
            continue;
        }
        if !sent? {
            let mut text = format!(
                "No report came from a {title} within {limit_s} s of the ask, so the wait for \
                 it is over."
            );
            if !assigned? {
                text.push_str(&format!(" No {title} is bound to this task."));
            }
            text.push_str(" Go on without the report.");
            let mut body = json!({"of":of,"ask":id,"text":text,"waited_s":limit_s});
            let field = match (of, ask["ref_kind"].as_str()) {
                ("tests", _) => Some("build"),
                (_, field) => field,
            };
            if let (Some(field), true) = (field, ask["ref"].is_string()) {
                body[field] = ask["ref"].clone();
            }
            bus.check("note.report.v2", &body)?;
            let about = kit::About {
                repo: task["repo"].as_str().map(Into::into),
                issue: task["issue"].as_u64(),
                ask: Some(id.into()),
                ..Default::default()
            };
            let draft = Draft::new("note.report", body).v(2).id(note).about(about);
            match &to {
                Seat::Control { name } => bus.hub.send_note(name, draft).await?,
                parts => bus.hub.send_note_to(parts, draft).await?,
            };
        }
        told.insert(id.into());
    }
    Ok(())
}

/// Whether a worker of `role` is bound to `task` now.
async fn bound(bus: &Bus, role: &str, task: &Value) -> Result<bool> {
    let (Some(repo), Some(issue)) = (task["repo"].as_str(), task["issue"].as_u64()) else {
        return Ok(false);
    };
    let worker = Seat::Worker {
        role: role.into(),
        repo: repo.into(),
        issue,
    };
    let doc = bus
        .hub
        .doc_get(&seat::document(&seat::key(&worker)?))
        .await?;
    Ok(doc.is_some_and(|d| d.value["cleared"] != true && bindings::in_force(&d.value).is_some()))
}

/// Whether the seat of `value` still takes a turn.
fn open(value: &Value) -> bool {
    value["cleared"] != true && value.get("ended").is_none() && value.get("closing").is_none()
}

impl Bridge {
    /// Worker reports share the maintenance deadline and cursor.
    pub(super) async fn tell_worker(&mut self, name: &str) {
        let worker = self.bound.get_mut(name).unwrap();
        let now = self.bus.hub.clock().now();
        if worker.asks_here(&self.opts.host, now)
            && open(&worker.seen)
            && let Err(error) = tell(
                &self.bus,
                &worker.seen,
                worker.pending.iter(),
                self.state.tuning.helper_report_s,
                &mut self.state.told,
                &mut worker.reports,
            )
            .await
        {
            tracing::warn!("{name} is told later that no report came: {error:#}");
        }
    }

    /// At each beat, by the figure in force now: every seat that this bridge
    /// serves, and its topics. A seat whose notes given before a restart are
    /// still to come may have its report among them, and waits. So does one that is
    /// held, and a topic whose document cannot be read.
    pub(super) async fn tell_unreported(&mut self) {
        let (bus, limit) = (&self.bus, self.state.tuning.helper_report_s);
        let now = bus.hub.clock().now();
        let (told, unread) = (&mut self.state.told, &self.state.unread);
        for (name, seat) in &mut self.seats {
            if seat.retiring || seat.held.is_some() || !seat.owed.current(now) {
                continue;
            }
            let mut docs = vec![seat.doc.clone()];
            for (topic, doc) in &seat.topics {
                // The reader that follows the topic can know before this seat does. Its
                // record keeps the last value where the new one is no JSON.
                let bound = self.bound.get(topic);
                if !seat.unread.contains_key(topic)
                    && !unread.contains_key(topic)
                    && bound.is_none_or(|b| b.unread.is_none())
                {
                    docs.push(doc.clone());
                }
            }
            for doc in docs {
                let value = {
                    let doc = doc.lock().await;
                    // A topic's record is shared: another reader can have loaded a
                    // revision that nobody can go by, and this seat not know it yet.
                    let name = seat::name_of(&doc.name);
                    if doc.revision.is_some()
                        && seat::check(bus, name, doc.revision, &doc.value).is_err()
                    {
                        continue;
                    }
                    doc.value.clone()
                };
                if open(&value)
                    && let Err(error) = tell(
                        bus,
                        &value,
                        seat.pending.iter(),
                        limit,
                        told,
                        &mut Lookups::new(),
                    )
                    .await
                {
                    tracing::warn!("{name} is told later that no report came: {error:#}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::testing::player::{Contracts, Player};

    const RUN: &str = "20261218-170500-9c2e41";
    const LIMIT: u32 = 3600;

    fn player() -> (Player, Bus) {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = Player::new(std::slice::from_ref(&contracts)).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.one"),
            contracts: Arc::new(Mutex::new(Contracts::open(&[contracts]).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        (p, bus)
    }

    fn about(ask: Option<&str>) -> kit::About {
        kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            ask: ask.map(Into::into),
            ..Default::default()
        }
    }

    async fn asked(bus: &Bus, id: &str) {
        let body = json!({"ask":"debug","run":RUN,"text":"Investigate"});
        let event = Draft::new("evt.roles.asked", body)
            .id(id)
            .about(about(None));
        bus.hub.publish(event).await.unwrap();
    }

    fn row(id: &str) -> Value {
        json!({"id":id,"event_id":id,"kind":"debug","ref":RUN,"ref_kind":"run",
            "turn":"20261217T000000Z-one-impl-demo-12-1","task":{"repo":"demo","issue":12}})
    }

    fn worker() -> Value {
        json!({"kind":"worker","role":"impl","repo":"demo","issue":12})
    }

    fn notes(p: &Player) -> Vec<Message> {
        let stored = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        stored.filter(|m| m.env.kind == "note.report").collect()
    }

    async fn look(bus: &Bus, value: &Value, pending: &[Delivery], told: &mut BTreeSet<String>) {
        tell(bus, value, pending.iter(), LIMIT, told, &mut Lookups::new())
            .await
            .unwrap();
    }

    /// Each kind of seat is told once, at the limit and not before, also by a
    /// process that starts later. The word ends that wait and no other.
    #[tokio::test(start_paused = true)]
    async fn each_asker_is_told_once_at_the_limit() {
        for seat in [
            worker(),
            json!({"kind":"topic","name":"desk","repo":"demo","issue":12}),
            json!({"kind":"control","name":"desk"}),
        ] {
            let (p, bus) = player();
            asked(&bus, "ask-a").await;
            let build = json!({"id":"ask-b","kind":"build","task":{"repo":"demo","issue":12},
                "turn":"20261217T000000Z-one-impl-demo-12-1"});
            let value = json!({"seat":seat,"asks":[row("ask-a"),build]});
            let mut told = BTreeSet::new();
            p.clock.advance(chrono::Duration::seconds(3599));
            look(&bus, &value, &[], &mut told).await;
            assert!(notes(&p).is_empty() && told.is_empty(), "{seat}");
            p.clock.advance(chrono::Duration::seconds(1));
            look(&bus, &value, &[], &mut told).await;
            look(&bus, &value, &[], &mut told).await;
            look(&bus, &value, &[], &mut BTreeSet::new()).await;
            let sent = notes(&p);
            assert_eq!(sent.len(), 1, "{seat}");
            let word = &sent[0];
            assert_eq!((word.env.v, &word.body["waited_s"]), (2, &json!(LIMIT)));
            assert_eq!(
                (&word.body["of"], &word.body["run"]),
                (&json!("debug"), &json!(RUN))
            );
            let text = word.body["text"].as_str().unwrap();
            assert!(
                text.contains("No debugger is bound to this task."),
                "{text}"
            );
            let ended = async |ask: &Value| replies::prove(&bus, &value, ask, word).await.unwrap();
            let found = ended(&value["asks"][0]).await.unwrap();
            assert_eq!(
                (&found["id"], &found["ref"]),
                (&json!("ask-a"), &json!(RUN))
            );
            assert!(ended(&value["asks"][1]).await.is_none());
            assert!(ended(&row("ask-c")).await.is_none());
        }
    }

    /// The report may be here, or the ask may not be out yet.
    #[tokio::test(start_paused = true)]
    async fn nobody_is_told_of_an_ask_that_is_answered_or_not_out() {
        let (p, bus) = player();
        asked(&bus, "ask-a").await;
        p.clock.advance(chrono::Duration::seconds(9999));
        let mut told = BTreeSet::new();
        let draft = json!({"seat":worker(),"asks":[row("ask-n")],"events":[{"id":"ask-n"}]});
        look(&bus, &draft, &[], &mut told).await;
        let value = json!({"seat":worker(),"asks":[row("ask-a")]});
        let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
            "sender":"bridge.two","role":"debugger","about":about(Some("ask-a")),
            "to_parts":worker()});
        let body = json!({"of":"debug","ask":"ask-a","run":RUN,"text":"Cause: a race."});
        let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
        let report = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
        look(&bus, &value, &[Delivery::detached(report)], &mut told).await;
        assert!(notes(&p).is_empty() && told.is_empty());
        look(&bus, &value, &[], &mut told).await;
        assert_eq!(notes(&p).len(), 1);
    }

    /// A row that names no work is proven by its event alone. Where the hub let that go,
    /// the report that is here ends nothing, so the wait ends by the word.
    #[tokio::test(start_paused = true)]
    async fn a_report_that_is_not_proven_keeps_no_word_back() {
        let (p, bus) = player();
        p.clock.advance(chrono::Duration::seconds(9999));
        let mut old = row("ask-a");
        for key in ["ref", "ref_kind"] {
            old.as_object_mut().unwrap().remove(key);
        }
        let value = json!({"seat":worker(),"asks":[old]});
        let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
            "sender":"bridge.two","role":"debugger","about":about(Some("ask-a")),
            "to_parts":worker()});
        let body = json!({"of":"debug","ask":"ask-a","run":RUN,"text":"Cause: a race."});
        let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
        let report = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
        let of = ("doc.bridge.seat.worker.impl.demo.12", &value);
        let found = replies::admit(&bus, of, None, &report).await.unwrap();
        assert!(found.is_none());
        let pending = [Delivery::detached(report)];
        look(&bus, &value, &pending, &mut BTreeSet::new()).await;
        assert_eq!(notes(&p).len(), 1);
    }

    /// The hub let the event go: the turn that asked dates the ask. A helper
    /// that is bound is not said to be missing.
    #[tokio::test(start_paused = true)]
    async fn an_ask_without_its_event_goes_by_its_turn() {
        let (p, bus) = player();
        let helper = json!({"kind":"worker","role":"debug","repo":"demo","issue":12});
        let bound = json!({"seat":helper,"bindings":[{"number":1,"host":"one"}]});
        bus.hub
            .doc_create("doc.bridge.seat.worker.debug.demo.12", bound)
            .await
            .unwrap();
        let now = utc_stamp(bus.hub.clock().now());
        let mut ask = row("ask-a");
        ask["turn"] = json!(format!("{now}-one-impl-demo-12-1"));
        let value = json!({"seat":worker(),"asks":[ask]});
        let mut told = BTreeSet::new();
        look(&bus, &value, &[], &mut told).await;
        assert!(notes(&p).is_empty());
        p.clock.advance(chrono::Duration::seconds(LIMIT.into()));
        look(&bus, &value, &[], &mut told).await;
        let sent = notes(&p);
        let text = sent[0].body["text"].as_str().unwrap();
        assert!(
            text.contains("3600 s") && !text.contains("No debugger"),
            "{text}"
        );
    }
}
