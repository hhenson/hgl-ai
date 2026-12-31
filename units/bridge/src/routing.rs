//! Kit requests have one taker across the fleet. The taker locates the
//! serving host from the fenced seat row. A private, single-slot mailbox
//! per host carries the original message and the owner's reply.
use super::*;

pub(super) fn mailbox(host: &str) -> String {
    format!("doc.bridge.run.{host}")
}

pub(super) fn valid(bus: &Bus, msg: &Message) -> bool {
    // Unit owner ends a run or a wait at the owner's word (contracts/bridge/hub.toml). It
    // answers no warning, and lets no run go on.
    let ends = msg.body["decision"]["action"] == "end" && msg.body.get("warning").is_none();
    let allowed = matches!(msg.env.sender.as_str(), "operator" | "coordinator")
        || (msg.env.sender == "owner" && ends)
        || (msg.env.sender.starts_with("bridge.")
            && msg.env.role.as_deref() == Some("controller")
            && msg.env.from_seat().is_some());
    allowed
        && msg.env.kind == "req.bridge.run"
        && msg.env.v == 1
        && (msg.body.get("wait").is_none()
            || (msg.body["decision"]["action"] == "end"
                && msg.body.get("turn").is_none()
                && msg.body.get("warning").is_none()))
        && bus.check("req.bridge.run.v1", &msg.body).is_ok()
}

pub(super) enum Route {
    Answered(Reply),
    /// For the seat loops of this host, with the seat whose document it is about.
    Here(Option<String>),
}

pub(super) async fn route(bus: &Bus, msg: &Message) -> Result<Route> {
    let wait = msg.body.get("wait");
    let doc = if let Some(wait) = wait {
        let seat = serde_json::from_value(wait["seat"].clone())?;
        let key = seat::document(&seat::key(&seat)?);
        bus.hub.doc_get(&key).await?
    } else {
        turn_of(bus, &msg.body["turn"]).await?
    };
    let Some(doc) = doc else {
        return Ok(Route::Here(None));
    };
    let mut desk = None;
    if wait.is_some() {
        if let Some(reply) = service::replay_wait(&doc.value, msg) {
            return Ok(Route::Answered(reply));
        }
        desk = serving(bus, &doc.value).await?;
    }
    match desk.as_deref().or(bindings::holder(&doc.value)) {
        Some(host) if bus.hub.identity() != format!("bridge.{host}") => {
            Ok(Route::Answered(ask(bus, host, msg).await?))
        }
        _ => Ok(Route::Here(Some(seat::name_of(&doc.name).to_owned()))),
    }
}

/// The document of the seat that has the turn `turn`, also by the id of the run alone
/// that settles a turn cut short.
async fn turn_of(bus: &Bus, turn: &Value) -> Result<Option<Doc>> {
    for key in bus.hub.doc_keys(seat::SEATS).await? {
        if let Some(doc) = bus.hub.doc_get(&key).await?
            && (doc.value["turn"]["id"] == *turn || doc.value["turn"]["first"]["id"] == *turn)
        {
            return Ok(Some(doc));
        }
    }
    Ok(None)
}

/// Put `msg` in the mailbox of `host`, and wait for the answer of the bridge there that
/// has the seat.
pub(super) async fn ask(bus: &Bus, host: &str, msg: &Message) -> Result<Reply> {
    ensure!(
        kit::hub::is_seat(host) && !host.contains('_'),
        "invalid host"
    );
    let until = msg.env.until.context("missing request deadline")?;
    let answer = exchange(bus, &mailbox(host), msg.to_json(), until).await?;
    Ok(serde_json::from_value(answer)?)
}

/// The host that serves the desk of a topic. The binding of an idle one names
/// the desk's host at its last note, and the desk may have moved since.
async fn serving(bus: &Bus, value: &Value) -> Result<Option<String>> {
    let kit::hub::Seat::Topic { name, .. } = serde_json::from_value(value["seat"].clone())? else {
        return Ok(None);
    };
    let desk = bus.hub.doc_get(&seat::document(&name)).await?;
    Ok(desk.and_then(|d| d.value["serving"].as_str().map(str::to_owned)))
}

pub(super) async fn exchange(bus: &Bus, key: &str, request: Value, until: Time) -> Result<Value> {
    let clock = bus.hub.clock();
    tokio::select! {
        biased;
        () = clock.until(until) => anyhow::bail!("owner did not answer"),
        result = forward(bus, key, request, until) => result,
    }
}

async fn forward(bus: &Bus, key: &str, request: Value, until: Time) -> Result<Value> {
    let mut watch = bus.hub.doc_watch(key).await?;
    let clock = bus.hub.clock();
    let attempt = new_id();
    let slot = json!({"attempt":attempt,"request":request,"until":utc_stamp(until)});
    // Only overwrite an answered or expired slot. A racing writer waits
    // on the owner's revision, outside its own seat loop.
    loop {
        let prev = bus.hub.doc_get(key).await?;
        let expires = prev
            .as_ref()
            .and_then(|d| {
                d.value["until"]
                    .as_str()
                    .or_else(|| d.value["request"]["env"]["until"].as_str())
            })
            .and_then(kit::clock::parse_stamp);
        if let Some(expires) = expires.filter(|t| *t > clock.now()) {
            // Skipping an expired request need not write a new revision.
            tokio::select! {
                next = watch.next() => { next.context("mailbox closed")??; }
                () = clock.until(expires) => {}
            }
            continue;
        }
        match bus.put(key, slot.clone(), prev.map(|d| d.revision)).await {
            Ok(_) => break,
            Err(kit::HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    while let Some(next) = watch.next().await {
        let value = next?.value;
        if value["attempt"] == attempt
            && let Some(reply) = value.get("reply")
        {
            return Ok(reply.clone());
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
            let seat = if msg.body.get("wait").is_some() || self.runs(&msg.body["turn"]) {
                None
            } else {
                match turn_of(&self.bus, &msg.body["turn"]).await {
                    Ok(doc) => doc.map(|doc| seat::name_of(&doc.name).to_owned()),
                    // Another bridge of this host may have the turn.
                    Err(error) => {
                        tracing::warn!("run request {} not answered: {error:#}", msg.env.id);
                        return Ok(());
                    }
                }
            };
            match self.answer_run(&msg, seat.as_deref()).await {
                Some(answer) => answer,
                // The other bridge of this host reads the mailbox too.
                None => return Ok(()),
            }
        } else {
            Reply::refused("invalid run request")
        };
        respond(&self.bus.waiting(), &doc, json!(answer)).await
    }
}

pub(super) async fn respond(bus: &Bus, doc: &Doc, answer: Value) -> Result<()> {
    let value = json!({"attempt":doc.value["attempt"],"reply":answer});
    match bus.put(&doc.name, value, Some(doc.revision)).await {
        Ok(_) | Err(kit::HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::{Clock, testing::player::Player};

    /// The owner's unit ends a run or a wait, and asks for nothing else.
    #[tokio::test(start_paused = true)]
    async fn the_owner_ends_a_run_or_a_wait_and_answers_no_warning() {
        let path = PathBuf::from("../../contracts");
        let p = Player::new(std::slice::from_ref(&path)).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(
                Contracts::open(std::slice::from_ref(&path)).unwrap(),
            )),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let taken = |sender: &str, body: &Value| {
            let draft = Draft::new("req.bridge.run", body.clone()).id("ask");
            let (env, body) = draft.stamp(sender, &p.clock);
            let place = kit::Place::new("requests", 1);
            valid(&bus, &Message { env, body, place })
        };
        let end = json!({"turn":"turn","decision":{"action":"end"},"reason":"stop"});
        let wait = json!({"wait":{"seat":{"kind":"control","name":"desk"},
            "task":{"repo":"demo","issue":12},"ask":"build"},
            "decision":{"action":"end"},"reason":"stop"});
        let mut answer = end.clone();
        answer["warning"] = json!("soft-limit-1");
        let mut go_on = answer.clone();
        go_on["decision"] = json!({"action":"go-on","after_secs":60});
        for (body, owners) in [
            (&end, true),
            (&wait, true),
            (&answer, false),
            (&go_on, false),
        ] {
            assert_eq!(taken("owner", body), owners, "{body}");
            assert!(taken("operator", body), "{body}");
            assert!(!taken("console", body), "{body}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_is_found_by_its_own_id_and_by_that_of_its_run_alone() {
        let path = PathBuf::from("../../contracts");
        let p = Player::new(std::slice::from_ref(&path)).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let key = seat::document("worker.impl.demo.12");
        let doc = json!({"turn":{"id":"cut","first":{"id":"alone"}}});
        bus.hub.doc_create(&key, doc).await.unwrap();
        for (turn, found) in [("cut", true), ("alone", true), ("gone", false)] {
            let doc = turn_of(&bus, &json!(turn)).await.unwrap();
            assert_eq!(doc.is_some_and(|d| d.name == key), found, "{turn}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_replaces_an_expired_slot_without_an_owner_write() {
        let path = PathBuf::from("../../contracts");
        let p = Player::new(std::slice::from_ref(&path)).unwrap();
        let client = |host: &str| Bus {
            hub: p.connect(&format!("bridge.{host}")),
            contracts: Arc::new(Mutex::new(
                Contracts::open(std::slice::from_ref(&path)).unwrap(),
            )),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let (b, c) = (client("second"), client("third"));
        let owner = p.connect("bridge.first");
        let seat = json!({"kind":"control","name":"desk"});
        let task = json!({"repo":"demo","issue":12});
        let key = "doc.bridge.seat.control.desk";
        owner.doc_create(key,json!({"seat":seat,"serving":"first","asks":[
            {"kind":"build","task":task,"id":"early"},{"kind":"build","task":task,"id":"later"}
        ]})).await.unwrap();
        p.connect("rules")
            .doc_create(
                RULES,
                json!({
                    "accounts":{"login":{"host":"first","user":"user","runtime":"codex"}},
                    "models":{"model-a":{"family":"gpt"}},
                    "seat":[{"name":"desk","role":"designer","model":"model-a","account":"login"}]
                }),
            )
            .await
            .unwrap();
        let gate = p.hub.gate(&format!("get:{RULES}"));
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: "first".into(),
            roles: "roles".into(),
            data_dir: dir.path().into(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            seat_alive_s: None,
        };
        let running = Bridge::start(owner.clone(), opts, p.clock.now(), None)
            .await
            .unwrap();
        gate.reached().await;
        let request = |id: &str, seconds| {
            let (mut env,body) = Draft::new("req.bridge.run",json!({
                "wait":{"seat":seat,"task":task,"ask":id},"decision":{"action":"end"},"reason":"cancel"
            })).id(id).stamp("operator",&p.clock);
            env.until = Some(p.clock.now() + chrono::Duration::seconds(seconds));
            Message {
                env,
                body,
                place: kit::Place::new("requests", 1),
            }
        };
        let early = request("early", 5);
        let later = request("later", 20);
        let slot = mailbox("first");
        // Drive both memory-hub calls to their first wait in order. The
        // first owner read remains gated until the second slot is durable.
        let release = async {
            p.hub
                .until(|hub| {
                    hub.writes()
                        .iter()
                        .any(|w| w.name == slot && w.value["request"]["env"]["id"] == "early")
                })
                .await;
            p.clock.advance(chrono::Duration::seconds(6));
            p.hub
                .until(|hub| {
                    hub.writes()
                        .iter()
                        .any(|w| w.name == slot && w.value["request"]["env"]["id"] == "later")
                })
                .await;
            gate.open();
        };
        let (_, answer, ()) = tokio::join!(biased; route(&b,&early),route(&c,&later),release);
        let Route::Answered(reply) = answer.unwrap() else {
            panic!("not asked of the owner")
        };
        assert_eq!(reply.state, kit::State::Done);
        let saved = owner.doc_get(key).await.unwrap().unwrap();
        assert_eq!(saved.value["asks"].as_array().unwrap().len(), 1);
        assert_eq!(saved.value["asks"][0]["id"], "early");
        running.stop().await.unwrap();
    }
}
