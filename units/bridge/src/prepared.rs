//! `prepared`: what a bound turn may do, saved and stated before it does it
//! (cmd.bridge.prepared.v1).
use super::*;
use bindings::list;
use note_send::Handler;
use std::sync::atomic::Ordering;

const CONTRACT: &str = "cmd.bridge.prepared.v1";

const OPERATIONS: [&str; 7] = [
    "prepared",
    "draft",
    "resolve_thread",
    "review_recipe",
    "pr_review",
    "send",
    "read",
];

pub(super) enum Operation {
    Prepared,
    Relay,
    Mixed,
}

/// The one operation of a line. A null one is named too: neither command's
/// schema sees the other's keys.
pub(super) fn operation(request: &Value) -> Operation {
    let named = |key: &&&str| request.get(**key).is_some();
    let mut named = OPERATIONS.iter().filter(named);
    match (named.next(), named.next()) {
        (Some(&"prepared"), None) => Operation::Prepared,
        (Some(_), None) => Operation::Relay,
        _ => Operation::Mixed,
    }
}

/// The end that `turn` took up, as the document has it.
fn owing<'a>(value: &'a Value, turn: &Value) -> Option<&'a Value> {
    let id = turn.get("owed")?;
    list(value, "turns")
        .iter()
        .find(|t| t["id"] == *id && t["owed"].is_object())
}

/// The checks across records that no schema makes.
fn check(value: &Value, cfg: &SeatConfig, p: &Value) -> std::result::Result<(), &'static str> {
    let turn = &value["turn"];
    let closes = turn.get("ends_task").is_some();
    let model = cfg.binding["model"].is_string();
    let (writes, start, session) = (p["writes"] == true, &p["start_head"], &p["session"]);
    if list(turn, "notes").is_empty() && turn.get("again").is_none() {
        return Err("a round end alone prepares nothing");
    }
    if writes && (closes || !matches!(cfg.role.as_str(), "implementor" | "pin-updater")) {
        return Err("this turn may not write");
    }
    let worker = value["seat"]["kind"] == "worker";
    if session != "none" && (!model || (closes && worker)) {
        return Err("this turn runs no model");
    }
    if session == "none" && writes && model {
        return Err("a writer of this binding runs a model");
    }
    if session == "resume" && !cfg.binding["session"].is_string() {
        return Err("no session is saved");
    }
    let owing = owing(value, turn);
    let Some(cp) = p.get("checkpoint") else {
        // The debt is settled first: its successor starts at its head, and a
        // pass that writes nothing speaks of a head that holds it. Only a
        // probe's own copy is no matter to a reader.
        return match owing {
            Some(o) if writes || o["body"]["can_write"] == true => {
                Err("a turn after a debt needs its checkpoint")
            }
            _ => Ok(()),
        };
    };
    let Some(owing) = owing.filter(|o| o["id"] == cp["turn"]) else {
        return Err("a checkpoint of another turn");
    };
    let committed = &cp["committed"];
    if cp["head"] != *committed || start != committed {
        return Err("the checkpoint is not the head it starts at");
    }
    if work::pinned(owing).is_some_and(|head| head != committed) {
        return Err("the debt was committed at another head");
    }
    if cp["handoff"]["role"]["turn"] != owing["body"]["id"] {
        return Err("the handoff is another turn's");
    }
    agrees(value, owing, cp, &cp["handoff"]["role"])
}

/// Whether roles' part of a handoff is of the round end that `cp` states.
fn agrees(
    value: &Value,
    owing: &Value,
    cp: &Value,
    role: &Value,
) -> std::result::Result<(), &'static str> {
    if cp["pushed"] == true {
        if role["owed"] == true || role["head"] != cp["head"] {
            return Err("the handoff is not at the pushed head");
        }
    } else if role["owed"] != true || (role["head"] == cp["committed"] && !prior(value, owing, cp))
    {
        return Err("the handoff names a head that the forge lacks");
    }
    Ok(())
}

/// What a command that prepared nothing may say: what became of the debt it
/// was given, and roles' handoff of that round end. The two agree with the
/// debt and with each other, or neither is taken. The model's part, the
/// layers and all else are of work that was not prepared.
fn recovery(value: &Value, job: &str, result: &Value) -> Value {
    let turn = &value["turn"];
    let paid = &result["owed_end"];
    // A run alone after a restart has the document's own turn as its debt.
    let cut = turn["id"] != *job;
    let run = if cut { &turn["first"] } else { turn };
    let whole = json!({"id":turn["end_id"],"body":turn["start"],"owed":{}});
    let debt = if cut {
        Some(&whole)
    } else {
        list(value, "turns").iter().find(|t| {
            t["id"] == run["owed"] && t["owed"].is_object() && t["owed"].get("done").is_none()
        })
    };
    let Some(debt) = debt.filter(|d| {
        paid.is_object()
            && paid["turn"] == run["owed"]
            && d["id"] == paid["turn"]
            && work::pays(d, paid)
    }) else {
        return json!({});
    };
    let Some(handoff) = result.get("handoff") else {
        return json!({"owed_end":paid});
    };
    let role = &handoff["role"];
    if (role["turn"] != *job && role["turn"] != debt["body"]["id"])
        || agrees(value, debt, paid, role).is_err()
    {
        return json!({});
    }
    json!({"owed_end":paid,"handoff":{"role":role}})
}

/// Whether an unpushed checkpoint is at the debt's own start: the round end
/// committed nothing, as where the forge refuses every path that is left, so
/// the head is the one that the forge had before it. A head that another
/// open debt committed is not: the forge refused that one. A debt that only
/// stayed at it, as of a repair before this one, says nothing against it.
fn prior(value: &Value, owing: &Value, cp: &Value) -> bool {
    let head = &cp["committed"];
    list(cp, "commits").is_empty()
        && owing["body"]["start_head"] == *head
        && !list(value, "turns").iter().any(|t| {
            t["id"] != owing["id"]
                && t["owed"].is_object()
                && t["owed"].get("done").is_none()
                && t["body"]["start_head"] != *head
                && work::pinned(t) == Some(head)
        })
}

/// What the task was carried from, for its first writer. A bind after the
/// one that carried it need not say it again: the newest binding whose
/// carried head is the start and that names its families has it, void or
/// not. Where none has both, the newest of that head is stated, else the
/// newest that carries anything, and the readers see what it lacks.
fn carry<'a>(value: &'a Value, start_head: &Value) -> Option<&'a Value> {
    let carries = |b: &&Value| b.get("carried").is_some() || b.get("wrote").is_some();
    let newest = || list(value, "bindings").iter().rev().filter(carries);
    let whole = |b: &&Value| b["carried"] == *start_head && !list(b, "wrote").is_empty();
    newest()
        .find(whole)
        .or_else(|| newest().find(|b| b["carried"] == *start_head))
        .or_else(|| newest().next())
}

/// Whether a record shows that the forge has this head of the task: what a
/// writer's round end left there, or what the task was carried from.
async fn forge_has(bus: &Bus, name: &str, value: &Value, head: &Value) -> Result<bool> {
    let shows = |value: &Value| {
        let left = |t: &Value| {
            let done = &t["owed"]["done"]["body"];
            (t["body"]["can_write"] == true
                && t["body"]["forge_has"] == true
                && t["body"]["end_head"] == *head)
                || done["end_head"] == *head
        };
        list(value, "turns").iter().any(left)
            || list(value, "bindings")
                .iter()
                .any(|b| b["carried"] == *head)
    };
    if shows(value) {
        return Ok(true);
    }
    let kit::hub::Seat::Worker { repo, issue, .. } = seat::parts(name)? else {
        return Ok(false);
    };
    for role in ["impl", "pin"] {
        let other = seat::key(&kit::hub::Seat::Worker {
            role: role.into(),
            repo: repo.clone(),
            issue,
        })?;
        if other != name
            && let Some(doc) = bus.hub.doc_get(&seat::document(&other)).await?
            && shows(&doc.value)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The document with the preparation, its start and its debt's checkpoint.
/// `handoff`: the revision of the record that finishes the debt's turn.
fn saved(
    value: &Value,
    cfg: &SeatConfig,
    p: &Value,
    handoff: Option<Revision>,
    proved: bool,
) -> Result<Value> {
    let mut next = value.clone();
    let writes = p["writes"] == true;
    let turn = &mut next["turn"];
    let host = turn["start"]["host"].clone();
    let start = &mut turn["start"];
    ensure!(start.is_object(), "no start");
    start["can_write"] = json!(writes);
    if p["start_head"].is_string() {
        start["start_head"] = p["start_head"].clone();
    }
    if p["session"] != "none" {
        cfg.stamp_binding(start);
    }
    let first = !list(value, "turns")
        .iter()
        .any(|t| t["body"]["can_write"] == true);
    if writes && first {
        // The readers join a carried task at its first writer.
        for key in ["carried", "wrote"] {
            if let Some(value) = carry(value, &p["start_head"]).and_then(|b| b.get(key)) {
                start[key] = value.clone();
            }
        }
    }
    turn["round"] = json!(work::round(&turn["start"]));
    if writes {
        turn["proved"] = json!(proved);
    }
    turn["prepared"] = p.clone();
    if let Some(cp) = p.get("checkpoint") {
        let turns = next["turns"].as_array_mut().context("no turns")?;
        work::pay(turns, &host, cp)?;
        let revision = handoff.context("no handoff record")?.0;
        next["handoff"] = json!({"revision":revision,"turn":cp["handoff"]["role"]["turn"]});
    }
    Ok(next)
}

fn refused(p: &Value, code: &str, reason: &str) -> Value {
    json!({"refused":{"turn_id":p["turn_id"],"binding":p["binding"],"code":code,
        "reason":reason,"recorded":false}})
}

fn error(why: &str) -> Value {
    json!({ "error": why })
}

impl Handler {
    /// The whole reply line. Only `accepted` lets roles act, and only
    /// `refused` says that nothing is saved. A failure on the way is neither.
    pub async fn prepared(&self, request: &Value) -> Value {
        match self.prepare(request).await {
            Ok(reply) => reply,
            Err(why) => {
                tracing::warn!("the preparation of {} is not settled: {why:#}", self.job);
                error("the outcome of the preparation is not known")
            }
        }
    }

    async fn prepare(&self, request: &Value) -> Result<Value> {
        let (bus, p) = (&self.bus, &request["prepared"]);
        if !seat::is_bound(&self.cfg.name) {
            return Ok(error("a control seat's turn prepares nothing"));
        }
        let shaped = bus
            .check(
                CONTRACT,
                &json!({"request":request,"reply":{"error":"refused"}}),
            )
            .is_ok();
        // The command's turn, and not the run alone of one cut short.
        if p["turn_id"] != self.job || self.turn != self.job || !p["binding"].is_u64() {
            return Ok(error("not a preparation of this turn"));
        }
        let mut doc = self.doc.lock().await;
        loop {
            doc.reload(bus).await?;
            let turn = &doc.value["turn"];
            if turn["id"] != self.turn {
                return self.gone(&doc.value, p, shaped).await;
            }
            if work::accepted(turn) {
                if turn["prepared"] != *p {
                    return Ok(error("another preparation of this turn is saved"));
                }
                return self.confirm(&mut doc, true).await;
            }
            if !shaped {
                return Ok(refused(p, "shape", "the request is not of this contract"));
            }
            if p["binding"] != turn["binding"] {
                return Ok(refused(p, "binding", "the turn runs under another binding"));
            }
            if let Err(why) = check(&doc.value, &self.cfg, p) {
                return Ok(error(why));
            }
            // After a debt that is still owed, only a push says that the forge
            // has what this turn stands on: the refused paths are in its tree.
            let proved = p["writes"] == true
                && match p.get("checkpoint") {
                    Some(cp) => cp["pushed"] == true,
                    None => forge_has(bus, &self.cfg.name, &doc.value, &p["start_head"]).await?,
                };
            // The old handoff is kept before the write that says it is done.
            let mut handoff = None;
            if let Some(cp) = p.get("checkpoint") {
                handoff = work::write_handoff(bus, &mut doc, &self.turn, &cp["handoff"]).await?;
                if handoff.is_none() {
                    continue;
                }
            }
            let next = saved(&doc.value, &self.cfg, p, handoff, proved)?;
            if doc.save_if_current(bus, next).await? {
                return self.confirm(&mut doc, false).await;
            }
            if let Some(ours) = handoff {
                let key = work::handoff_doc(&self.cfg.name);
                doc.reload(bus).await?;
                work::forget_handoff(bus, &doc, &key, ours).await?;
            }
        }
    }

    /// State what is saved, look again whose the turn is, and accept.
    async fn confirm(&self, doc: &mut Record, repeat: bool) -> Result<Value> {
        let bus = &self.bus;
        let turn = doc.value["turn"].clone();
        completion::publish_start(bus, &turn).await?;
        work::publish_ends(bus, doc).await?;
        doc.reload(bus).await?;
        let force = bindings::in_force(&doc.value).context("no binding")?;
        ensure!(
            doc.value["turn"]["id"] == turn["id"]
                && doc.value["turn"]["prepared"] == turn["prepared"]
                && force["number"] == turn["binding"]
                && force["host"] == bus.host()?,
            "the turn was taken over after its preparation was saved"
        );
        self.accepted.store(true, Ordering::Release);
        let p = &turn["prepared"];
        Ok(
            json!({"accepted":{"turn_id":p["turn_id"],"binding":p["binding"],
            "writes":p["writes"],"start_head":p["start_head"],"session":p["session"],
            "start":turn["id"],"repeat":repeat}}),
        )
    }

    /// The document shows the turn no longer. Only where nothing was saved
    /// for it is that a refusal.
    async fn gone(&self, value: &Value, p: &Value, shaped: bool) -> Result<Value> {
        let row = list(value, "turns")
            .iter()
            .find(|t| t["body"]["id"] == self.turn);
        let kept = match row {
            Some(row) => row["prepared"] == true || row["body"]["can_write"] == true,
            None => self.bus.hub.fetch(&self.turn).await?.is_some(),
        };
        if kept {
            return Ok(error("the turn is over"));
        }
        if !shaped {
            return Ok(refused(p, "shape", "the request is not of this contract"));
        }
        let force = bindings::in_force(value);
        Ok(if force.is_some_and(|b| b["number"] != p["binding"]) {
            refused(p, "displaced", "a later binding took the worker over")
        } else {
            refused(p, "not-running", "the document shows no such turn")
        })
    }

    /// What the bridge takes of the command's result. Only an accepted
    /// preparation lets it act. The recovery of a debt alone, with its
    /// handoff, prepares nothing.
    pub async fn taken(&self, result: &Value) -> Taken {
        if !seat::is_bound(&self.cfg.name) {
            return Taken::Whole;
        }
        let mut doc = self.doc.lock().await;
        if let Err(why) = doc.reload(&self.bus).await {
            tracing::warn!("the document of {} is not read: {why:#}", self.job);
        }
        let turn = &doc.value["turn"];
        if turn["id"] != self.turn {
            // A bind decided the end: nothing of this result is taken.
            return Taken::Whole;
        }
        let ran = result.get("run").is_some();
        if self.prepared_turn(turn) {
            return if ran && turn["prepared"]["session"] == "none" {
                Taken::Unknown("the turn ran a model that it had not prepared")
            } else {
                Taken::Whole
            };
        }
        let acted = ran
            || result["round_end"].is_object()
            || result["place_removed"] == true
            || result.get("layers").is_some()
            || result["handoff"].get("model").is_some()
            || !list(result, "messages").is_empty();
        // One that was told of an error has nothing to end cleanly either.
        let claims = acted || result["outcome"] == "clean";
        if claims && self.turn == self.job && work::accepted(turn) {
            return Taken::Unknown("the turn acted before its preparation was accepted");
        }
        let recovery = recovery(&doc.value, &self.job, result);
        if acted {
            Taken::Crash(recovery)
        } else {
            Taken::Alone(recovery)
        }
    }

    /// Whether `turn` is this command's own, and its preparation is saved,
    /// stated and accepted. What is saved alone is for the recovery.
    pub(super) fn prepared_turn(&self, turn: &Value) -> bool {
        self.turn == self.job && work::accepted(turn) && self.accepted.load(Ordering::Acquire)
    }
}

/// What is taken of a command's result.
#[derive(Debug, PartialEq)]
pub(super) enum Taken {
    Whole,
    /// It prepared nothing and did nothing more than this recovery.
    Alone(Value),
    /// It acted, and prepared nothing: a crash, with this recovery.
    Crash(Value),
    /// It did what was not accepted. What it left in the tree is unknown.
    Unknown(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use kit::testing::player::{PLAYED_HOST, Player};
    use note_send::Endpoint;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const T1: &str = "20261218T000000Z-one-impl-demo-12-1";
    const T2: &str = "20261218T000100Z-one-impl-demo-12-2";

    /// A worker's handler, its turn T2 begun and not prepared. `owed`: the
    /// debt of its turn before, which T2 took up.
    async fn begun(role: &str, owed: Option<Value>) -> (Player, Handler) {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
        };
        let seat = json!({"kind":"worker","role":role,"repo":"demo","issue":12});
        let mut binding = json!({"number":1,"host":PLAYED_HOST});
        if role != "pin" {
            for (key, value) in [("account", "login"), ("model", "model-a")] {
                binding[key] = json!(value);
            }
        }
        let mut value = json!({"seat":seat,"repo":"demo","issue":12,"bindings":[binding],
            "turns":[],
            "turn":{"id":T2,"end_id":"e2","notes":["one"],"binding":1,
                "started_at":"20261218T000100Z",
                "start":{"id":T2,"phase":"started","started_at":"20261218T000100Z","seat":seat,
                    "role":seat::role(role),"task":{"repo":"demo","issue":12},"binding":1,
                    "host":PLAYED_HOST,"family":null,"can_write":false,"notes":[{"id":"one"}]}}});
        if let Some(owed) = owed {
            value["turn"]["owed"] = json!("e1");
            value["turns"] = json!([{"id":"e1","published":true,"model_ran":true,"owed":owed,
                "body":{"phase":"failed","id":T1,"host":PLAYED_HOST,"seat":seat,
                    "started_at":"20261218T000000Z","ended_at":"20261218T000050Z",
                    "outcome":"failed","ending":{"kind":"crashed"},"notes":[{"id":"zero"}],
                    "task":{"repo":"demo","issue":12},"binding":1,"family":"gpt",
                    "can_write":true,"start_head":H1,"forge_has":false,
                    "owed_host":PLAYED_HOST}}]);
        }
        let name = format!("worker.{role}.demo.12");
        let key = seat::document(&name);
        bus.hub.doc_create(&key, value).await.unwrap();
        if role != "pin" {
            binding["family"] = json!("gpt");
            binding["runtime"] = json!("codex");
        }
        let cfg = SeatConfig {
            name,
            role: seat::role(role).into(),
            binding,
            text: String::new(),
        };
        let doc = Arc::new(tokio::sync::Mutex::new(Record {
            name: key,
            revision: None,
            writing: None,
            value: Value::Null,
        }));
        let turn = (T2.to_owned(), T2.to_owned());
        let handler = Handler::new(bus, cfg, doc, turn, Default::default());
        (p, handler)
    }

    fn says(writes: bool, head: Option<&str>, session: &str) -> Value {
        json!({"turn_id":T2,"binding":1,"writes":writes,"start_head":head,"session":session})
    }

    fn line(prepared: &Value) -> Value {
        json!({"token":"0","prepared":prepared})
    }

    async fn doc(handler: &Handler) -> Value {
        let name = seat::document(&handler.cfg.name);
        handler.bus.hub.doc_get(&name).await.unwrap().unwrap().value
    }

    fn turns(p: &Player) -> Vec<Message> {
        let stored = p.hub.stored().into_iter();
        stored
            .filter(|s| s.subject == "evt.bridge.turn")
            .map(|s| s.decode().unwrap())
            .collect()
    }

    /// A bind with `--over` from another host, as its bridge writes it.
    async fn over(handler: &Handler) {
        let hub = &handler.bus.hub;
        let key = seat::document(&handler.cfg.name);
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let request = json!({"worker":live.value["seat"],"number":2,"host":"second",
            "account":"other","model":"model-b","step":"over","over":true});
        let now = hub.clock().now();
        let bindings::Bind::Write(next) =
            bindings::bind(Some(&live.value), &request, "r", "second", true, now).unwrap()
        else {
            panic!("not bound")
        };
        hub.doc_update(&key, next, live.revision).await.unwrap();
    }

    /// The ends that the document holds, stated as any bridge does.
    async fn state(handler: &Handler) {
        let mut doc = handler.doc.lock().await;
        doc.reload(&handler.bus).await.unwrap();
        work::publish_ends(&handler.bus, &mut doc).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_with_two_operations_does_neither_in_either_order() {
        let (p, handler) = begun("impl", None).await;
        let endpoint = Endpoint::bind().await.unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let good = says(true, Some(H1), "new").to_string();
        let read = r#"{"doc":"doc.rules"}"#;
        let ask = async {
            let mut lines = Vec::new();
            for (prepared, key, relay) in [
                (good.as_str(), "read", read),
                (good.as_str(), "read", "null"),
                (good.as_str(), "send", r#"{"kind":7}"#),
                (good.as_str(), "draft", "{}"),
                ("null", "read", read),
                (r#"{"turn_id":"x"}"#, "read", read),
            ] {
                let one = format!(r#""prepared":{prepared}"#);
                let other = format!(r#""{key}":{relay}"#);
                lines.push(format!("{one},{other}"));
                lines.push(format!("{other},{one}"));
            }
            lines.push(r#""unrelated":1"#.into());
            for text in &lines {
                let mut socket = tokio::net::TcpStream::connect(endpoint.address())
                    .await
                    .unwrap();
                let text = format!("{{\"token\":\"{}\",{text}}}\n", endpoint.token());
                socket.write_all(text.as_bytes()).await.unwrap();
                let mut reply = String::new();
                BufReader::new(socket).read_line(&mut reply).await.unwrap();
                let reply: Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply, error("not one operation"), "{text}");
            }
            // An unrelated field is legal beside the one operation.
            let mut socket = tokio::net::TcpStream::connect(endpoint.address())
                .await
                .unwrap();
            let token = endpoint.token();
            let text = format!("{{\"token\":\"{token}\",\"other\":1,\"prepared\":{good}}}\n");
            assert!(doc(&handler).await["turn"].get("prepared").is_none());
            assert!(turns(&p).is_empty());
            socket.write_all(text.as_bytes()).await.unwrap();
            let mut reply = String::new();
            BufReader::new(socket).read_line(&mut reply).await.unwrap();
            assert!(reply.starts_with(r#"{"accepted":"#), "{reply}");
            stop.send_replace(true);
        };
        tokio::join!(endpoint.serve(stopped, &handler), ask);
    }

    #[tokio::test(start_paused = true)]
    async fn a_preparation_is_saved_and_stated_once_and_no_other_is_taken() {
        let (p, handler) = begun("impl", None).await;
        let says_it = says(true, Some(H1), "new");
        let accepted = |repeat: bool| {
            json!({"accepted":{"turn_id":T2,"binding":1,"writes":true,"start_head":H1,
                "session":"new","start":T2,"repeat":repeat}})
        };
        let reply = handler.prepared(&line(&says_it)).await;
        assert_eq!(reply, accepted(false));
        let turn = doc(&handler).await["turn"].clone();
        assert_eq!(turn["prepared"], says_it);
        let stated = turns(&p);
        assert_eq!(stated.len(), 1);
        assert_eq!(stated[0].env.id, T2);
        assert_eq!(stated[0].body, turn["start"]);
        for (key, value) in [
            ("can_write", json!(true)),
            ("start_head", json!(H1)),
            ("binding", json!(1)),
            ("role", json!("implementor")),
            ("family", json!("gpt")),
            ("model", json!("model-a")),
        ] {
            assert_eq!(stated[0].body[key], value, "{key}");
        }
        // The same one again says so, and states nothing.
        let writes = p.hub.writes().len();
        assert_eq!(handler.prepared(&line(&says_it)).await, accepted(true));
        assert_eq!((turns(&p).len(), p.hub.writes().len()), (1, writes));
        // Another is neither accepted nor refused.
        for other in [
            says(true, Some(H2), "new"),
            says(false, None, "none"),
            json!({"turn_id":T2,"binding":2,"writes":true,"start_head":H1,"session":"new"}),
            json!({"turn_id":T2,"binding":1}),
        ] {
            let reply = handler.prepared(&line(&other)).await;
            assert!(reply["error"].is_string(), "{reply}");
        }
        assert_eq!(doc(&handler).await["turn"], turn);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_names_its_proof_and_an_unreadable_line_has_none() {
        let (p, handler) = begun("impl", None).await;
        let code = |reply: &Value| {
            let sample = says(false, None, "none");
            let example = json!({"request":line(&sample),"reply":reply});
            handler.bus.check(CONTRACT, &example).unwrap();
            reply["refused"]["code"].clone()
        };
        let mut other = says(true, Some(H1), "new");
        other["binding"] = json!(2);
        let reply = handler.prepared(&line(&other)).await;
        assert_eq!(code(&reply), "binding");
        assert_eq!(reply["refused"]["recorded"], false);
        let headless = says(true, None, "new");
        let reply = handler.prepared(&line(&headless)).await;
        assert_eq!(code(&reply), "shape");
        for unread in [
            json!({"turn_id":T1,"binding":1,"writes":true,"start_head":H1,"session":"new"}),
            json!({"binding":1}),
            json!("text"),
            Value::Null,
        ] {
            let reply = handler.prepared(&line(&unread)).await;
            assert!(reply["error"].is_string(), "{reply}");
        }
        // The document lost the turn, and nothing of it is anywhere.
        let key = seat::document(&handler.cfg.name);
        let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        let mut next = live.value;
        next.as_object_mut().unwrap().remove("turn");
        let hub = &handler.bus.hub;
        hub.doc_update(&key, next, live.revision).await.unwrap();
        let good = line(&says(true, Some(H1), "new"));
        assert_eq!(code(&handler.prepared(&good).await), "not-running");
        // A start on the hub is no proof of that.
        let body = json!({"phase":"started","id":T2,"host":PLAYED_HOST,"seat":handler.cfg.seat(),
            "started_at":"20261218T000100Z","notes":[],"family":null,"can_write":false});
        let start = Draft::new("evt.bridge.turn", body).v(2).id(T2);
        hub.publish(start).await.unwrap();
        assert!(handler.prepared(&good).await["error"].is_string());
        assert_eq!(turns(&p).len(), 1);
    }

    /// What the save became is not known: that is never a refusal, and the
    /// same preparation again settles it.
    #[tokio::test(start_paused = true)]
    async fn an_uncertain_save_or_statement_is_unknown_and_settled_by_the_repeat() {
        for (point, saved) in [("put", false), ("wrote", true)] {
            let (p, handler) = begun("impl", None).await;
            let key = seat::document(&handler.cfg.name);
            let good = line(&says(true, Some(H1), "new"));
            let gate = p.hub.gate(&format!("{point}:{key}"));
            tokio::select! {
                reply = handler.prepared(&good) => panic!("not held: {reply}"),
                () = gate.reached() => {}
            }
            assert_eq!(doc(&handler).await["turn"]["prepared"].is_object(), saved);
            assert!(turns(&p).is_empty());
            let reply = handler.prepared(&good).await;
            assert_eq!(reply["accepted"]["repeat"], saved, "{reply}");
            assert_eq!(turns(&p).len(), 1);
        }
        for cut in ["doc.bridge.seat.worker.impl.demo.12", "evt.bridge.turn"] {
            let (p, handler) = begun("impl", None).await;
            let good = line(&says(true, Some(H1), "new"));
            p.hub.cut(cut, 0);
            let reply = handler.prepared(&good).await;
            assert_eq!(
                reply,
                error("the outcome of the preparation is not known"),
                "{cut}"
            );
            assert!(turns(&p).is_empty());
            let reply = handler.prepared(&good).await;
            assert!(reply["accepted"].is_object(), "{reply}");
            assert_eq!(turns(&p).len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_displaced_before_the_save_is_refused_and_wrote_nothing() {
        let (p, handler) = begun("impl", None).await;
        let key = seat::document(&handler.cfg.name);
        let good = line(&says(true, Some(H1), "new"));
        let gate = p.hub.gate(&format!("put:{key}"));
        let moved = async {
            gate.reached().await;
            over(&handler).await;
            gate.open();
        };
        let (reply, ()) = tokio::join!(handler.prepared(&good), moved);
        assert_eq!(reply["refused"]["code"], "displaced", "{reply}");
        state(&handler).await;
        // Still so once the pair is stated, which says that nothing ran.
        assert_eq!(
            handler.prepared(&good).await["refused"]["code"],
            "displaced"
        );
        let halves = turns(&p);
        assert_eq!(halves.len(), 2);
        for half in &halves {
            assert_eq!(half.body["can_write"], false);
            assert_eq!(half.body["binding"], 1);
            assert!(half.body.get("start_head").is_none());
        }
        assert!(doc(&handler).await["turns"][0].get("owed").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_displaced_after_the_save_keeps_its_pair_and_is_never_accepted() {
        let (p, handler) = begun("impl", None).await;
        let key = seat::document(&handler.cfg.name);
        let says_it = says(true, Some(H1), "new");
        let gate = p.hub.gate(&format!("wrote:{key}"));
        let moved = async {
            gate.reached().await;
            over(&handler).await;
            gate.open();
        };
        let good = line(&says_it);
        let (reply, ()) = tokio::join!(handler.prepared(&good), moved);
        assert!(reply["error"].is_string(), "{reply}");
        state(&handler).await;
        state(&handler).await;
        let halves = turns(&p);
        assert_eq!(halves.len(), 2);
        assert_eq!(
            (halves[0].env.id.as_str(), halves[1].env.id.as_str()),
            (T2, "e2")
        );
        for half in &halves {
            assert_eq!(half.body["can_write"], says_it["writes"]);
            assert_eq!(half.body["binding"], says_it["binding"]);
            assert_eq!(half.body["start_head"], says_it["start_head"]);
            assert_eq!(half.body["model"], "model-a");
        }
        let end = &halves[1].body;
        assert_eq!(end["outcome"], "displaced");
        // A link of no length, and nothing shows that the forge has its head.
        assert_eq!(end["end_head"], H1);
        assert_eq!(end["forge_has"], false);
        let row = doc(&handler).await;
        assert_eq!(
            row["turns"][0]["owed"],
            json!({"host":PLAYED_HOST,"committed":H1})
        );
        assert_eq!(row["bindings"][1]["left_work"], PLAYED_HOST);
        // Asked again it grants no launch.
        assert!(handler.prepared(&line(&says_it)).await["error"].is_string());
    }

    fn checkpoint(head: &str, pushed: bool) -> Value {
        let mut role = json!({"turn":T1,"head":if pushed { head } else { H1 },"asked":[]});
        if !pushed {
            role["owed"] = json!(true);
        }
        let mut cp = json!({"turn":"e1","head":head,"committed":head,"commits":[],
            "pushed":pushed,"handoff":{"role":role}});
        if !pushed {
            cp["refusal"] = json!("hook");
        }
        cp
    }

    fn after(head: &str, pushed: bool) -> Value {
        let mut says = says(true, Some(head), "new");
        says["checkpoint"] = checkpoint(head, pushed);
        says
    }

    /// The save alone lets nothing act: while its start is not stated, no
    /// request, message or result of the command is taken. The same
    /// preparation again opens it (review 12577 item 2).
    #[tokio::test(start_paused = true)]
    async fn a_saved_preparation_that_was_not_accepted_lets_nothing_act() {
        let (p, handler) = begun("impl", None).await;
        let good = line(&says(true, Some(H1), "new"));
        let (examples, _) = p.contracts.examples("req.forge.write.v1").unwrap();
        let write = json!({"kind":"req.forge.write","about":{"repo":"demo","issue":12},
            "body":examples[0].value["body"]});
        let draft = json!({"kind":"evt.roles.done","about":{"repo":"demo","issue":12},
            "body":{"text":"done"}});
        let ran = json!({"outcome":"clean","messages":[],"run":{"result_ok":true}});
        let quiet = json!({"outcome":"clean","messages":[]});
        let stopped = json!({"outcome":"failed","messages":[]});
        p.hub.cut("evt.bridge.turn", 0);
        assert!(handler.prepared(&good).await["error"].is_string());
        assert!(doc(&handler).await["turn"]["prepared"].is_object());
        for _ in 0..2 {
            let relayed = handler.send(&write).await.unwrap_err().to_string();
            let sent = handler.send_as(&draft, None).await.unwrap_err();
            for why in [relayed, sent.to_string()] {
                assert_eq!(why, "the turn's preparation is not accepted");
            }
            for result in [&ran, &quiet] {
                assert!(matches!(handler.taken(result).await, Taken::Unknown(_)));
            }
            assert_eq!(handler.taken(&stopped).await, Taken::Alone(json!({})));
            // Another preparation of the turn is an error, and opens nothing.
            let other = line(&says(true, Some(H2), "new"));
            assert!(handler.prepared(&other).await["error"].is_string());
        }
        assert!(p.hub.stored().is_empty());
        let reply = handler.prepared(&good).await;
        assert_eq!(reply["accepted"]["repeat"], true, "{reply}");
        handler.send_as(&draft, None).await.unwrap();
        assert!(handler.send(&write).now_or_never().is_none());
        assert_eq!(handler.taken(&ran).await, Taken::Whole);
    }

    /// Without a preparation only the round end of the debt that the command
    /// was given counts, with roles' own handoff of it (review 12577 item 3).
    #[tokio::test(start_paused = true)]
    async fn an_unprepared_result_recovers_its_debt_alone() {
        let role = |head: &str| json!({"turn":T2,"head":head,"asked":[]});
        let paid = json!({"turn":"e1","head":H2,"pushed":true,"committed":H2});
        let good = json!({"outcome":"clean","messages":[],"owed_end":paid,
            "handoff":{"role":role(H2)}});
        let evidence = json!({"owed_end":paid,"handoff":{"role":role(H2)}});
        let owed = json!({"host":PLAYED_HOST,"committed":H2});
        let (_p, handler) = begun("impl", Some(owed)).await;
        assert_eq!(handler.taken(&good).await, Taken::Alone(evidence.clone()));
        let with = |edit: &dyn Fn(&mut Value)| {
            let mut result = good.clone();
            edit(&mut result);
            result
        };
        // The predecessor's own handoff is of the same round end.
        let before = with(&|r| r["handoff"]["role"]["turn"] = json!(T1));
        let Taken::Alone(kept) = handler.taken(&before).await else {
            panic!("a crash")
        };
        assert_eq!(kept["handoff"], before["handoff"]);
        // What a model gave is of work that was not prepared.
        for more in [
            with(&|r| r["messages"] = json!([{"kind":"evt.roles.done"}])),
            with(&|r| r["layers"] = json!({"core":H1})),
            with(&|r| r["handoff"]["model"] = json!({"turn":T2,"done":"x"})),
            with(&|r| r["run"] = json!({"result_ok":true})),
        ] {
            let taken = handler.taken(&more).await;
            assert_eq!(taken, Taken::Crash(evidence.clone()), "{more}");
        }
        // A pair that is not of the debt, or not of each other, is no proof.
        for wrong in [
            with(&|r| r["owed_end"]["turn"] = json!("e0")),
            with(&|r| r["handoff"]["role"]["turn"] = json!("another")),
            with(&|r| r["handoff"]["role"]["head"] = json!(H1)),
            with(&|r| r["handoff"]["role"]["owed"] = json!(true)),
            with(&|r| {
                r["owed_end"]["head"] = json!(H1);
                r["owed_end"]["committed"] = json!(H1);
                r["handoff"]["role"]["head"] = json!(H1);
            }),
            with(&|r| drop(r.as_object_mut().unwrap().remove("owed_end"))),
        ] {
            let taken = handler.taken(&wrong).await;
            assert_eq!(taken, Taken::Alone(json!({})), "{wrong}");
        }
        // With no debt there is nothing to recover.
        let (_p, handler) = begun("impl", None).await;
        assert_eq!(handler.taken(&good).await, Taken::Alone(json!({})));
    }

    /// A later bind that repeats half of what the task was carried from does
    /// not hide the pair (review 12577 item 4).
    #[test]
    fn a_partial_rebind_does_not_hide_the_complete_carry() {
        let whole = json!({"number":1,"void":true,"carried":H1,"wrote":["claude","kimi"]});
        for later in [
            json!({"number":2,"carried":H1}),
            json!({"number":2,"carried":H1,"wrote":[]}),
            json!({"number":2,"wrote":["claude"]}),
            json!({"number":2}),
        ] {
            let value = json!({"bindings":[whole, later]});
            assert_eq!(carry(&value, &json!(H1)), Some(&whole), "{later}");
        }
        // A later pair of the same head is the later word on it.
        let other = json!({"number":2,"carried":H1,"wrote":["gpt"]});
        let value = json!({"bindings":[whole, other]});
        assert_eq!(carry(&value, &json!(H1)), Some(&other));
        let half = json!({"number":2,"carried":H2});
        let value = json!({"bindings":[whole, half]});
        assert_eq!(carry(&value, &json!(H2)), Some(&half));
    }

    /// The debt is settled in the write that saves its successor, under its
    /// own end id, and the handoff of its turn is kept first. An empty list
    /// of commits is no matter where the head is named committed.
    #[tokio::test(start_paused = true)]
    async fn a_checkpoint_pins_the_debt_or_states_it_done() {
        let owed = || Some(json!({"host":PLAYED_HOST}));
        for pushed in [false, true] {
            let (p, handler) = begun("impl", owed()).await;
            let reply = handler.prepared(&line(&after(H2, pushed))).await;
            assert!(reply["accepted"].is_object(), "{reply}");
            assert!(reply["accepted"].get("checkpoint").is_none());
            let doc = doc(&handler).await;
            assert_eq!(doc["turns"][0]["owed"]["committed"], H2);
            assert_eq!(doc["handoff"]["turn"], T1);
            let at = Revision(doc["handoff"]["revision"].as_u64().unwrap());
            let key = "doc.bridge.handoff.worker.impl.demo.12";
            let record = handler.bus.hub.doc_get_at(key, at).await.unwrap().unwrap();
            assert_eq!(record.value, checkpoint(H2, pushed)["handoff"]);
            assert_eq!(doc["turn"]["proved"], pushed);
            let done = &doc["turns"][0]["owed"]["done"];
            let stated = turns(&p);
            if pushed {
                assert_eq!(done["published"], true);
                assert_eq!(done["body"]["end_head"], H2);
                assert_eq!(done["body"]["from_turn"], "e1");
                assert_eq!(done["body"]["id"], T1);
                assert_eq!(done["body"]["family"], "gpt");
                assert_eq!(stated.len(), 2);
            } else {
                assert!(done.is_null());
                assert_eq!(doc["turns"][0]["owed"]["refusal"], "hook");
                assert_eq!(stated.len(), 1);
            }
        }
        // Where the handoff cannot be written, nothing is saved.
        let (p, handler) = begun("impl", owed()).await;
        p.hub.cut("doc.bridge.handoff.worker.impl.demo.12", 0);
        let reply = handler.prepared(&line(&after(H2, true))).await;
        assert!(reply["error"].is_string());
        assert!(doc(&handler).await["turn"].get("prepared").is_none());
    }

    /// A Ready pass after the same worker's recovery reads the head that the
    /// forge has now. It settles the debt and leaves none.
    #[tokio::test(start_paused = true)]
    async fn a_read_only_turn_settles_a_debt_only_where_the_forge_has_it() {
        let (p, handler) = begun("impl", Some(json!({"host":PLAYED_HOST}))).await;
        let pass = |pushed: bool| {
            let mut says = says(false, Some(H2), "none");
            says["checkpoint"] = checkpoint(H2, pushed);
            line(&says)
        };
        let reply = handler.prepared(&pass(false)).await;
        assert_eq!(reply["refused"]["code"], "shape", "{reply}");
        assert!(turns(&p).is_empty());
        let reply = handler.prepared(&pass(true)).await;
        assert!(reply["accepted"].is_object(), "{reply}");
        let doc = doc(&handler).await;
        assert_eq!(doc["turns"][0]["owed"]["done"]["body"]["end_head"], H2);
        assert_eq!(doc["turn"]["round"], false);
        let start = &turns(&p)[0].body;
        assert_eq!(start["can_write"], false);
        assert_eq!(start["start_head"], H2);
        assert!(start["family"].is_null());
    }

    /// A bind over a turn that took up the debt of the one before it, on
    /// either side of the save. Before it the debt is as it was. After it the
    /// checkpoint and the old turn's handoff stand under the debt's own end
    /// id, the displaced pair is a writer's at the committed head, and the
    /// same preparation again starts nothing (#2489 comment 106151).
    #[tokio::test(start_paused = true)]
    async fn a_displaced_successor_leaves_its_predecessors_debt_or_its_checkpoint() {
        let record = "doc.bridge.handoff.worker.impl.demo.12";
        for (kept, pushed) in [(false, false), (true, false), (true, true)] {
            let owed = json!({"host":PLAYED_HOST});
            let (p, handler) = begun("impl", Some(owed.clone())).await;
            let key = seat::document(&handler.cfg.name);
            let point = if kept { "wrote" } else { "put" };
            let gate = p.hub.gate(&format!("{point}:{key}"));
            let good = line(&after(H2, pushed));
            let moved = async {
                gate.reached().await;
                over(&handler).await;
                gate.open();
            };
            let (reply, ()) = tokio::join!(handler.prepared(&good), moved);
            if kept {
                assert!(reply["error"].is_string(), "{reply}");
            } else {
                assert_eq!(reply["refused"]["code"], "displaced", "{reply}");
            }
            state(&handler).await;
            state(&handler).await;
            let row = doc(&handler).await;
            let debt = &row["turns"][0];
            assert_eq!(debt["id"], "e1");
            let halves: Vec<_> = turns(&p)
                .into_iter()
                .filter(|t| t.body["id"] == T2)
                .collect();
            assert_eq!(halves.len(), 2);
            for half in &halves {
                assert_eq!(half.body["can_write"], kept);
                assert_eq!(half.body["binding"], 1);
                let head = kept.then(|| json!(H2));
                assert_eq!(half.body.get("start_head"), head.as_ref());
            }
            assert_eq!(row["turns"][1]["id"], "e2");
            assert_eq!(halves[1].body["outcome"], "displaced");
            assert_eq!(
                row["bindings"][1].get("left_work").is_some(),
                !(kept && pushed)
            );
            let live = handler.bus.hub.doc_get(record).await.unwrap();
            if kept {
                assert_eq!(debt["owed"]["committed"], H2);
                assert_eq!(debt["owed"].get("done").is_some(), pushed);
                assert_eq!(row["handoff"]["turn"], T1);
                let live = live.unwrap();
                assert_eq!(row["handoff"]["revision"], live.revision.0);
                assert_eq!(live.value, checkpoint(H2, pushed)["handoff"]);
                assert_eq!(halves[1].body["end_head"], H2);
                assert_eq!(halves[1].body["forge_has"], pushed);
                assert_eq!(row["turns"][1].get("owed").is_some(), !pushed);
            } else {
                assert_eq!(debt["owed"], owed);
                assert!(row.get("handoff").is_none() && live.is_none());
                assert!(row["turns"][1].get("owed").is_none());
            }
            let done: Vec<_> = turns(&p)
                .into_iter()
                .filter(|t| t.body["phase"] == "round-end-done")
                .collect();
            assert_eq!(done.len(), usize::from(kept && pushed));
            for done in done {
                assert_eq!(done.body["from_turn"], "e1");
                assert_eq!(
                    (&done.body["id"], &done.body["end_head"]),
                    (&json!(T1), &json!(H2))
                );
            }
            // The replay changes nothing and grants no launch.
            let writes = p.hub.writes().len();
            let stated = turns(&p).len();
            let again = handler.prepared(&good).await;
            assert!(again.get("accepted").is_none(), "{again}");
            assert_eq!(doc(&handler).await, row);
            assert_eq!((p.hub.writes().len(), turns(&p).len()), (writes, stated));
        }
    }

    /// The round end of a debt whose every path is refused selects the head
    /// that the forge had before it, and commits nothing. Its repair starts
    /// there and proves nothing of it. A commit that the forge refused is
    /// another case: the handoff cannot name it as the forge's.
    #[tokio::test(start_paused = true)]
    async fn an_unpushed_checkpoint_at_the_debts_own_start_is_its_prior_head() {
        let at = |head: &str| {
            let mut says = after(head, false);
            says["checkpoint"]["handoff"]["role"]["head"] = json!(head);
            says
        };
        let (p, handler) = begun("impl", Some(json!({"host":PLAYED_HOST}))).await;
        let mut commits = at(H1);
        commits["checkpoint"]["commits"] = json!([H1]);
        for wrong in [at(H2), commits] {
            let reply = handler.prepared(&line(&wrong)).await;
            assert!(reply["error"].is_string(), "{wrong}: {reply}");
        }
        // Another open debt committed that head: the forge refused it.
        let key = seat::document(&handler.cfg.name);
        let hub = &handler.bus.hub;
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let mut other = live.value["turns"][0].clone();
        other["id"] = json!("e0");
        other["owed"]["committed"] = json!(H1);
        other["body"]["start_head"] = json!(H2);
        let mut both = live.value.clone();
        both["turns"].as_array_mut().unwrap().insert(0, other);
        let moved = hub
            .doc_update(&key, both.clone(), live.revision)
            .await
            .unwrap();
        let reply = handler.prepared(&line(&at(H1))).await;
        assert!(reply["error"].is_string(), "{reply}");
        assert!(turns(&p).is_empty());
        // A repair before this one stayed there too, and is no bar.
        both["turns"][0]["body"]["start_head"] = json!(H1);
        hub.doc_update(&key, both, moved).await.unwrap();
        let reply = handler.prepared(&line(&at(H1))).await;
        assert!(reply["accepted"].is_object(), "{reply}");
        let doc = doc(&handler).await;
        assert_eq!(doc["turn"]["proved"], false);
        let owed = &doc["turns"][1]["owed"];
        assert!(owed["committed"] == H1 && owed.get("done").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkpoint_that_does_not_match_its_debt_is_not_taken() {
        let edit = |change: &dyn Fn(&mut Value)| {
            let mut says = after(H2, false);
            change(&mut says);
            says
        };
        let stale = |change: &dyn Fn(&mut Value)| {
            let mut says = after(H2, true);
            change(&mut says["checkpoint"]["handoff"]["role"]);
            says
        };
        let wrong = [
            edit(&|s| s["checkpoint"]["turn"] = json!("e0")),
            edit(&|s| s["checkpoint"]["head"] = json!(H1)),
            edit(&|s| s["start_head"] = json!(H1)),
            edit(&|s| s["checkpoint"]["handoff"]["role"]["turn"] = json!(T2)),
            edit(&|s| s["checkpoint"]["handoff"]["role"]["owed"] = json!(false)),
            edit(&|s| s["checkpoint"]["handoff"]["role"]["head"] = json!(H2)),
            // A turn after a debt with no word of it: a writer, and a pass.
            says(true, Some(H2), "new"),
            says(false, Some(H2), "none"),
            // Pushed, and the handoff is still from before the push.
            stale(&|role| role["head"] = json!(H1)),
            stale(&|role| role["owed"] = json!(true)),
        ];
        let (p, handler) = begun("impl", Some(json!({"host":PLAYED_HOST}))).await;
        for says in &wrong {
            let reply = handler.prepared(&line(says)).await;
            assert!(reply["error"].is_string(), "{says}: {reply}");
        }
        // The first commit is fixed: no other head is its checkpoint.
        let pinned = json!({"host":PLAYED_HOST,"committed":H1});
        let (other, held) = begun("impl", Some(pinned)).await;
        let reply = held.prepared(&line(&after(H2, true))).await;
        assert!(reply["error"].is_string(), "{reply}");
        // A turn without a debt has none to settle.
        let (free, none) = begun("impl", None).await;
        let reply = none.prepared(&line(&after(H2, true))).await;
        assert!(reply["error"].is_string(), "{reply}");
        for (p, handler) in [(&p, &handler), (&other, &held), (&free, &none)] {
            assert!(turns(p).is_empty());
            assert!(doc(handler).await["turn"].get("prepared").is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_role_prepares_only_what_it_may_do() {
        let refuses = async |role: &str, says: Value| {
            let (p, handler) = begun(role, None).await;
            let reply = handler.prepared(&line(&says)).await;
            assert!(reply["error"].is_string(), "{role} {says}: {reply}");
            assert!(turns(&p).is_empty());
        };
        refuses("review", says(true, Some(H1), "new")).await;
        refuses("debug", says(true, Some(H1), "new")).await;
        refuses("pin", says(true, Some(H1), "new")).await;
        refuses("impl", says(true, Some(H1), "none")).await;
        refuses("impl", says(true, Some(H1), "resume")).await;
        // A pin writes with no model: no family, login or model is stated.
        let (p, handler) = begun("pin", None).await;
        let reply = handler.prepared(&line(&says(true, Some(H1), "none"))).await;
        assert!(reply["accepted"].is_object(), "{reply}");
        let start = &turns(&p)[0];
        assert_eq!(start.body["can_write"], true);
        assert_eq!(start.body["start_head"], H1);
        assert_eq!(start.body["role"], "pin-updater");
        assert_eq!(start.body.get("family"), Some(&Value::Null));
        for key in ["account", "model", "runtime"] {
            assert!(start.body.get(key).is_none(), "{key}");
        }
        assert!(start.env.account.is_none() && start.env.model.is_none());
        // A reviewer reads a head, and one that has none leaves it out.
        for head in [Some(H1), None] {
            let (p, handler) = begun("review", None).await;
            let reply = handler.prepared(&line(&says(false, head, "new"))).await;
            assert_eq!(reply["accepted"]["start_head"], json!(head), "{reply}");
            let start = &turns(&p)[0].body;
            assert_eq!(start["can_write"], false);
            assert_eq!(start.get("start_head"), head.map(|h| json!(h)).as_ref());
            assert!(doc(&handler).await["turn"]["round"] == false);
        }
    }
}
