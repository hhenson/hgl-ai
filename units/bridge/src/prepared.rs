//! `prepared`: what a bound turn may do, saved and stated before it does it
//! (cmd.bridge.prepared.v1).
use super::*;
use bindings::list;
use note_send::Handler;
use std::sync::atomic::Ordering;

const CONTRACT: &str = "cmd.bridge.prepared.v1";

const OPERATIONS: [&str; 8] = [
    "prepared",
    "draft",
    "resolve_thread",
    "review_recipe",
    "pr_review",
    "send",
    "read",
    "list",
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
    let by = turn.get("override").is_some();
    let mend = turn.get("mend").is_some();
    if list(turn, "notes").is_empty() && turn.get("again").is_none() && !by && !mend {
        return Err("a round end alone prepares nothing");
    }
    if writes
        && (closes || by || mend || !matches!(cfg.role.as_str(), "implementor" | "pin-updater"))
    {
        return Err("this turn may not write");
    }
    let worker = value["seat"]["kind"] == "worker";
    if session != "none" && (!model || mend || (closes && worker)) {
        return Err("this turn runs no model");
    }
    if session == "none" && writes && model {
        return Err("a writer of this binding runs a model");
    }
    if session == "resume" && !cfg.binding["session"].is_string() {
        return Err("no session is saved");
    }
    let owing = owing(value, turn);
    if let Some(head) = work::required_head(value, turn)
        && start != head
    {
        return Err("the checkout is not at the last pushed head of the reassigned task");
    }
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
    let (committed, role) = (&cp["committed"], &cp["handoff"]["role"]);
    if cp["head"] != *committed || start != committed {
        return Err("the checkpoint is not the head it starts at");
    }
    if work::pinned(owing).is_some_and(|head| head != committed) {
        return Err("the debt was committed at another head");
    }
    if role["turn"] != owing["body"]["id"] {
        return Err("the handoff is another turn's");
    }
    if cp["pushed"] == true {
        if role["owed"] == true || role["head"] != *committed {
            return Err("the handoff is not at the pushed head");
        }
    } else if role["owed"] != true
        || (role["head"] == *committed && !prior(value, owing, committed, list(cp, "commits")))
    {
        return Err("the handoff names a head that the forge lacks");
    }
    Ok(())
}

/// Whether an unpushed round end at `head` is at the debt's own start: the round end
/// committed nothing, as where the forge refuses every path that is left, so
/// the head is the one that the forge had before it. A head that another
/// open debt committed is not: the forge refused that one. A debt that only
/// stayed at it, as of a repair before this one, says nothing against it.
fn prior(value: &Value, owing: &Value, head: &Value, commits: &[Value]) -> bool {
    commits.is_empty()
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
/// one that carried it need not say it again, nor say all of it: the newest
/// binding whose carried head is the start and that names who wrote it has
/// it, void or not. Without one, the newest at that head is stated, or else
/// the newest that carries anything, and the readers see what is wrong.
fn carry<'a>(value: &'a Value, start_head: &Value) -> Option<&'a Value> {
    let carries = |b: &&Value| b.get("carried").is_some() || b.get("wrote").is_some();
    let newest = || list(value, "bindings").iter().rev().filter(carries);
    let here = |b: &&Value| b["carried"] == *start_head;
    newest()
        .find(|b| here(b) && !list(b, "wrote").is_empty())
        .or_else(|| newest().find(here))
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
        let life = bindings::life(value);
        let turns = next["turns"].as_array_mut().context("no turns")?;
        work::pay(turns, life, &host, cp)?;
        let revision = handoff.context("no handoff record")?.0;
        next["handoff"] = json!({"revision":revision,"turn":cp["handoff"]["role"]["turn"]});
    }
    // The preparation is required even if its result snapshot used the remaining room.
    let has_matches = next["turn"]["matched"].is_object();
    if has_matches && !recovery::seat_write_fits(&next, Revision(u64::MAX))? {
        if let Some(matches) = next["turn"]["matched"].as_object_mut() {
            for matched in matches.values_mut().filter_map(Value::as_object_mut) {
                matched.remove("result");
            }
        }
        // A topic can still retain its claim while retiring the parent's wait.
        if let Some(claimed) = next
            .pointer_mut("/turn/claim/match")
            .and_then(Value::as_object_mut)
        {
            claimed.remove("result");
        }
    }
    Ok(next)
}

/// The handoff that stands of a turn whose preparation does not. `turn` is the
/// command's own. It is taken only beside the recovery of the debt that the
/// turn took up, as [`work::pay`] would take that, and only where it is this
/// turn's word on it. No model ran, so the model's part stays as it was. The
/// handoff of a debt that is paid already was kept with its checkpoint.
fn recovered(value: &Value, turn: &Value, result: &Value) -> Option<Value> {
    let (end, role) = (result.get("owed_end")?, result["handoff"].get("role")?);
    let id = turn.get("owed").filter(|id| **id == end["turn"])?;
    // The run alone of a turn that a restart cut short pays that turn, whose
    // own end is decided after it.
    let cut = &value["turn"];
    let own = (cut["end_id"] == *id).then(|| json!({"id":id,"body":cut["start"],"owed":{}}));
    let mut rows = list(value, "turns").iter();
    let debt = rows
        .find(|t| t["id"] == *id && t["owed"].is_object())
        .or(own.as_ref())
        .filter(|t| t["owed"].get("done").is_none())?;
    let (head, commits) = (&role["head"], list(end, "commits"));
    let at = if end["pushed"] == true {
        role["owed"] != true && *head == end["head"]
    } else {
        // What the forge refused is no head that it has.
        let refused = [work::pinned(debt), end.get("committed"), end.get("head")];
        role["owed"] == true
            && (!refused.contains(&Some(head)) || prior(value, debt, head, commits))
    };
    let ours = role["turn"] == turn["id"] && list(role, "commits") == commits;
    (at && ours && work::fits(debt, end)).then(|| json!({ "role": role }))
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
            seat::read(bus, &mut doc).await?;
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
        // From here on the command may act, and what it sends goes out.
        self.confirmed.store(true, Ordering::Release);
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

    /// Whether the command prepares for itself and no preparation of it was
    /// accepted.
    pub fn unconfirmed(&self) -> bool {
        seat::is_bound(&self.cfg.name)
            && self.turn == self.job
            && !self.confirmed.load(Ordering::Acquire)
    }

    /// [`recovered`], by the document as [`Self::beyond`] read it.
    pub async fn recovered(&self, turn: &Value, result: &Value) -> Option<Value> {
        recovered(&self.doc.lock().await.value, turn, result)
    }

    /// Whether the command says more than its turn was accepted to do. The
    /// recovery of a debt alone, its handoff too, prepares nothing.
    pub async fn beyond(&self, result: &Value) -> Option<Beyond> {
        let ran = result.get("run").is_some();
        let acted = ran
            || result["round_end"].is_object()
            || result["place_removed"] == true
            || !list(result, "messages").is_empty();
        let states = ["handoff", "layers", "record"]
            .iter()
            .any(|key| result.get(*key).is_some());
        if !seat::is_bound(&self.cfg.name) || !(acted || states) {
            return None;
        }
        let mut doc = self.doc.lock().await;
        if let Err(why) = doc.reload(&self.bus).await {
            tracing::warn!("the document of {} is not read: {why:#}", self.job);
        }
        let turn = &doc.value["turn"];
        if turn["id"] != self.turn {
            // A bind decided the end: nothing of this result is taken.
            return None;
        }
        if !self.prepared_turn(turn) {
            return Some(if acted {
                Beyond::Unprepared
            } else {
                Beyond::Stated
            });
        }
        if self.unconfirmed() {
            return Some(if acted {
                Beyond::Unconfirmed
            } else {
                Beyond::Stated
            });
        }
        (ran && turn["prepared"]["session"] == "none").then_some(Beyond::Model)
    }

    /// Whether `turn` is this command's own, and its preparation is saved.
    pub(super) fn prepared_turn(&self, turn: &Value) -> bool {
        self.turn == self.job && work::accepted(turn)
    }
}

/// What a command did past its preparation.
#[derive(Debug, PartialEq)]
pub(super) enum Beyond {
    /// It acted, and prepared nothing.
    Unprepared,
    /// It acted, and its preparation is saved and was not confirmed.
    Unconfirmed,
    /// Without an accepted preparation it did nothing, and states a handoff,
    /// layers or a record.
    Stated,
    /// It ran a model, and prepared to run none.
    Model,
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::testing::player::{PLAYED_HOST, Player};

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
            senders: Default::default(),
            link: None,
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
            lease: None,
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

    #[tokio::test(start_paused = true)]
    async fn a_reassigned_writer_cannot_prepare_at_main() {
        let (player, handler) = begun("impl", Some(json!({"host":PLAYED_HOST}))).await;
        let hub = &handler.bus.hub;
        let key = seat::document(&handler.cfg.name);
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let mut value = live.value;
        value["turn"].as_object_mut().unwrap().remove("owed");
        let row = &mut value["turns"][0];
        row.as_object_mut().unwrap().remove("owed");
        let body = &mut row["body"];
        body.as_object_mut().unwrap().remove("owed_host");
        body["host"] = json!("previous");
        body["end_head"] = json!(H1);
        body["forge_has"] = json!(true);
        hub.doc_update(&key, value, live.revision).await.unwrap();
        let wrong = line(&says(true, Some(H2), "new"));
        assert!(handler.prepared(&wrong).await["error"].is_string());
        assert!(turns(&player).is_empty());
        assert!(doc(&handler).await["turn"].get("prepared").is_none());
        let right = line(&says(true, Some(H1), "new"));
        assert_eq!(handler.prepared(&right).await["accepted"]["start_head"], H1);
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_keeps_the_match_when_its_result_no_longer_fits() {
        let (_player, handler) = begun("impl", None).await;
        let mut value = doc(&handler).await;
        let limit = Revision(u64::MAX);
        let p = says(false, None, "none");
        let matched = json!({"id":"ask-a","kind":"build","ref":"build-a"});
        value["turn"]["matched"]["one"] = matched.clone();
        value["turn"]["matched"]["one"]["result"] =
            json!({"build":{"steps":[{"name":"","status":"pass"}]}});
        let small = saved(&value, &handler.cfg, &p, None, false).unwrap();
        assert_eq!(small["turn"]["matched"], value["turn"]["matched"]);

        let size = serde_json::to_vec(&value).unwrap().len();
        let header = b"NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: \r\n\r\n".len()
            + u64::MAX.to_string().len();
        let room = kit::hub::nats::MAX_DOC_BYTES - header - size;
        let step = &mut value["turn"]["matched"]["one"]["result"]["build"]["steps"][0];
        step["name"] = json!("x".repeat(room));
        assert!(recovery::seat_write_fits(&value, limit).unwrap());
        let next = saved(&value, &handler.cfg, &p, None, false).unwrap();
        assert!(recovery::seat_write_fits(&next, limit).unwrap());
        assert_eq!(next["turn"]["prepared"], p);
        assert_eq!(next["turn"]["matched"]["one"], matched);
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

    crate::integration_items!("src_prepared_tests.rs");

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

    /// A preparation that is saved and not confirmed lets nothing out. It
    /// stays saved, for the recovery, and the repeat that confirms it opens
    /// the way.
    #[tokio::test(start_paused = true)]
    async fn nothing_is_sent_between_the_save_and_its_confirmation() {
        let (p, handler) = begun("impl", None).await;
        let good = line(&says(true, Some(H1), "new"));
        let done = json!({"kind":"evt.roles.done","body":{"text":"done"}});
        let sent = || {
            let stored = p.hub.stored().into_iter();
            stored.filter(|s| s.subject == "evt.roles.done").count()
        };
        p.hub.cut("evt.bridge.turn", 0);
        let reply = handler.prepared(&good).await;
        assert!(reply["error"].is_string(), "{reply}");
        let saved = doc(&handler).await["turn"].clone();
        assert_eq!(saved["prepared"], good["prepared"]);
        let refused = handler.send(&done).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the turn's preparation is not confirmed"
        );
        assert_eq!(sent(), 0);
        assert_eq!(doc(&handler).await["turn"], saved);
        let reply = handler.prepared(&good).await;
        assert_eq!(reply["accepted"]["repeat"], true, "{reply}");
        handler.send(&done).await.unwrap();
        assert_eq!(sent(), 1);
    }

    /// The handoff of a turn that prepared nothing stands only beside the
    /// recovery of the debt that it took up, as that debt can be paid, and
    /// only as this turn's own word on it.
    #[test]
    fn an_unprepared_handoff_needs_the_recovery_of_its_own_debt() {
        let turn = json!({"id":T2,"owed":"e1"});
        let value = |pin: Option<&str>| {
            let mut value = json!({"turn":turn,"turns":[{"id":"e1","owed":{"host":"one"},
                "body":{"id":T1,"can_write":true,"start_head":H1}}]});
            if let Some(head) = pin {
                value["turns"][0]["owed"]["committed"] = json!(head);
            }
            value
        };
        let result = |pushed: bool| {
            let mut role = json!({"turn":T2,"head":if pushed { H2 } else { H1 },"commits":[H2]});
            if !pushed {
                role["owed"] = json!(true);
            }
            json!({"owed_end":{"turn":"e1","head":H2,"committed":H2,"commits":[H2],
                "pushed":pushed},"handoff":{"role":role,"model":{"turn":T2,"done":"said"}}})
        };
        for pin in [None, Some(H2)] {
            for pushed in [false, true] {
                let result = result(pushed);
                let kept = recovered(&value(pin), &turn, &result).unwrap();
                assert_eq!(kept, json!({"role":result["handoff"]["role"]}));
            }
        }
        let refuses = |value: &Value, pushed: bool, path: &str, change: Value| {
            let mut wrong = result(pushed);
            *wrong.pointer_mut(path).unwrap() = change;
            let kept = recovered(value, &turn, &wrong);
            assert!(kept.is_none(), "{wrong}");
        };
        let owes = value(Some(H2));
        for pushed in [false, true] {
            refuses(&owes, pushed, "/owed_end", Value::Null);
            refuses(&owes, pushed, "/owed_end/turn", json!("e0"));
            refuses(&owes, pushed, "/handoff/role/turn", json!(T1));
            refuses(&owes, pushed, "/handoff/role/commits", json!([H1]));
            refuses(&owes, pushed, "/owed_end/committed", json!(H1));
        }
        refuses(&owes, true, "/handoff/role/head", json!(H1));
        // The forge refused this commit.
        for owes in [&owes, &value(None)] {
            refuses(owes, false, "/handoff/role/head", json!(H2));
        }
        refuses(&owes, false, "/handoff/role/owed", json!(false));
        // The debt is pinned at another head than the one pushed.
        assert!(recovered(&value(Some(H1)), &turn, &result(true)).is_none());
        // No debt was taken up, or the document has none of that id.
        assert!(recovered(&owes, &json!({"id":T2}), &result(true)).is_none());
        assert!(recovered(&json!({}), &turn, &result(true)).is_none());

        // The debt is paid, and its handoff is kept.
        let mut paid = value(Some(H2));
        paid["turns"][0]["owed"]["done"] = json!({"id":"done"});
        for pushed in [false, true] {
            assert!(recovered(&paid, &turn, &result(pushed)).is_none());
        }

        // Nothing was committed: the forge has the head it had before.
        let mut still = result(false);
        still["owed_end"] = json!({"turn":"e1","head":H1,"commits":[],"pushed":false});
        still["handoff"]["role"]["commits"] = json!([]);
        assert!(recovered(&value(None), &turn, &still).is_some());

        // The run alone of a cut turn pays that turn itself.
        let cut =
            json!({"turn":{"id":T1,"end_id":"e1","start":{"can_write":true,"start_head":H1}}});
        assert!(recovered(&cut, &turn, &result(true)).is_some());
        refuses(&cut, true, "/owed_end/head", json!(H1));
    }

    /// The job of the turn that the document shows.
    async fn job(handler: &Handler) -> Job {
        Job {
            id: T2.into(),
            turn: doc(handler).await["turn"].clone(),
            request: json!({}),
            delivered: false,
            ready: false,
            read: None,
            tree: None,
            undo: Default::default(),
        }
    }

    /// The published end has the refused Ready whole, though `error` is cut, at the head
    /// that its reader checks it against, also where a message of the turn is not sent.
    /// A plain crash states none.
    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_turn_states_its_refused_ready_whole() {
        let reason = format!("Ready refused: {}", "é".repeat(4000));
        for (writes, refused, lost) in [
            (true, true, false),
            (true, true, true),
            (false, true, false),
            (true, false, false),
            (true, false, true),
        ] {
            let head = if writes { H2 } else { H1 };
            let (p, handler) = begun("impl", None).await;
            let session = if writes { "new" } else { "none" };
            let good = line(&says(writes, Some(H1), session));
            let reply = handler.prepared(&good).await;
            assert!(reply["accepted"].is_object(), "{reply}");
            let mut result = json!({"outcome":"failed","messages":[],
                "failure":{"turn_id":T2,"why":reason,"ending":{"kind":"crashed","why":"why"}}});
            // Roles states a pushed round end for a kept Ready too, with no commit.
            let commits = if writes { json!([H2]) } else { json!([]) };
            result["round_end"] =
                json!({"head":head,"branch":"task","pushed":true,"commits":commits});
            if writes {
                result["run"] = json!({"session":"new","result_ok":true});
            }
            if lost {
                result["messages"] = json!([{"kind":"evt.roles.done","body":{"text":"Finished."}}]);
                p.hub.cut("evt.roles.done", 0);
            }
            let stated = json!({"head":head,"reason":reason});
            if refused {
                result["failure"]["ready_refused"] = stated.clone();
            }
            let job = job(&handler).await;
            let out = role_service::finish_result(&job, &handler, result).await;
            let out = out.unwrap();
            let done = work::finish(&handler.bus, &handler.doc, (T2, T2), &out, false).await;
            assert!(done.unwrap());
            let halves = turns(&p);
            assert_eq!(halves.len(), 2);
            let end = &halves[1].body;
            assert_eq!(end["phase"], "failed");
            assert_eq!(end["role"], "implementor");
            assert_eq!(end["can_write"], writes);
            let error = end["error"].as_str().unwrap();
            if lost {
                // The crash is that of the message.
                assert_eq!(error, "the hub did not carry out the command");
            } else {
                assert_eq!(error.chars().count(), 512);
            }
            assert_eq!(end.get("ready_refused"), refused.then_some(&stated));
            let at = if writes { "end_head" } else { "start_head" };
            assert_eq!(end[at], head, "{end}");
            assert_eq!(end.get("end_head").is_some(), writes, "{end}");
        }
    }

    /// A real command that says more after its result is refused, and so is a played one.
    #[tokio::test(start_paused = true)]
    async fn a_played_turn_says_nothing_after_its_result() {
        let (_p, handler) = begun("impl", None).await;
        let job = job(&handler).await;
        let result = json!({"outcome":"clean","messages":[]});
        let prepared = line(&says(false, Some(H1), "none"));
        for more in [result.clone(), prepared] {
            let said = vec![result.clone(), more];
            let error = role_service::take_played(said, &job, &handler).await;
            assert_eq!(error.unwrap_err().to_string(), "output after result");
        }
    }

    /// Roles says of a close that was not accepted, or whose acceptance it
    /// missed, that the place is not removed. The task is not over: the close
    /// comes again.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_roles_did_not_run_comes_again() {
        for confirmed in [false, true] {
            let (p, handler) = begun("impl", None).await;
            let key = seat::document(&handler.cfg.name);
            let hub = &handler.bus.hub;
            let live = hub.doc_get(&key).await.unwrap().unwrap();
            let mut closes = live.value;
            closes["turn"]["ends_task"] = json!(7);
            hub.doc_update(&key, closes, live.revision).await.unwrap();
            let job = job(&handler).await;
            if !confirmed {
                p.hub.cut("evt.bridge.turn", 0);
            }
            let good = line(&says(false, None, "none"));
            let reply = handler.prepared(&good).await;
            assert_eq!(reply["accepted"].is_object(), confirmed, "{reply}");
            let value = doc(&handler).await;
            assert!(value["turn"]["prepared"].is_object());
            let failed = |kind: &str| {
                json!({"outcome":"failed","place_removed":false,"messages":[],
                    "failure":{"turn_id":T2,"why":"why","ending":{"kind":kind,"reason":"why"}}})
            };
            let denied = json!({"outcome":"prep-failed","why":"no answer","place_removed":false,
                "messages":[]});
            // With `again` it comes again though the bridge accepted: roles
            // may have missed the reply. The others did run, once accepted.
            for (result, again) in [
                (denied, true),
                (failed("controller-ended"), true),
                (failed("crashed"), false),
                (
                    json!({"outcome":"clean","place_removed":true,"messages":[]}),
                    false,
                ),
            ] {
                let (out, _) = role_service::take(&job, &handler, &result).await.unwrap();
                let now = hub.clock().now();
                let next = work::ended(&value, &out, None, false, now).unwrap();
                let again = again || !confirmed;
                assert_eq!(next.get("closing").is_some(), again, "{result}");
                assert_eq!(next.get("ended").is_some(), !again, "{result}");
            }
        }
    }

    /// The save paid the debt and kept its handoff, and its confirmation
    /// failed. A later word that the same debt was refused replaces neither.
    #[tokio::test(start_paused = true)]
    async fn a_saved_checkpoint_keeps_its_handoff_against_a_later_statement() {
        let (p, handler) = begun("impl", Some(json!({"host":PLAYED_HOST}))).await;
        let job = job(&handler).await;
        p.hub.cut("evt.bridge.turn", 0);
        let reply = handler.prepared(&line(&after(H2, true))).await;
        assert!(reply["error"].is_string(), "{reply}");
        let value = doc(&handler).await;
        assert!(value["turns"][0]["owed"]["done"].is_object());
        assert_eq!(value["handoff"]["turn"], T1);
        let result = json!({"outcome":"prep-failed","why":"no answer","messages":[],
            "owed_end":{"turn":"e1","head":H2,"committed":H2,"commits":[H2],"pushed":false,
                "refusal":"hook"},
            "handoff":{"role":{"turn":T2,"head":H1,"commits":[H2],"owed":true}}});
        let (out, _) = role_service::take(&job, &handler, &result).await.unwrap();
        assert!(out.result.get("handoff").is_none(), "{}", out.result);
        let now = handler.bus.hub.clock().now();
        let next = work::ended(&value, &out, None, false, now).unwrap();
        assert_eq!(next["handoff"], value["handoff"]);
        assert_eq!(next["turns"][0], value["turns"][0]);
    }

    /// What a command says of its own work after a preparation that was only
    /// saved proves no binding and keeps no session. The saved start stands,
    /// and the turn owes its tree.
    #[tokio::test(start_paused = true)]
    async fn a_result_after_an_unconfirmed_preparation_proves_nothing() {
        for confirmed in [false, true] {
            let (p, handler) = begun("impl", None).await;
            let job = job(&handler).await;
            if !confirmed {
                p.hub.cut("evt.bridge.turn", 0);
            }
            let good = line(&says(true, Some(H1), "new"));
            let reply = handler.prepared(&good).await;
            assert_eq!(reply["accepted"].is_object(), confirmed, "{reply}");
            let value = doc(&handler).await;
            let now = handler.bus.hub.clock().now();
            let end = async |result: Value| {
                let (out, _) = role_service::take(&job, &handler, &result).await.unwrap();
                work::ended(&value, &out, None, false, now).unwrap()
            };
            let next = end(json!({"outcome":"clean","messages":[],
                "layers":{"core":H1,"project":H1,"role":H1},
                "round_end":{"head":H2,"commits":[H2],"pushed":true},
                "run":{"session":"model-a-[impl-demo#12]","result_ok":true}}))
            .await;
            let bound = &next["bindings"][0];
            assert_eq!(bound["proven"] == true, confirmed);
            for key in ["session", "layers"] {
                assert_eq!(bound.get(key).is_some(), confirmed, "{key}");
            }
            let row = &next["turns"][0];
            assert_eq!(row["body"]["can_write"], true);
            assert_eq!(row["body"]["start_head"], H1);
            assert_eq!(row["body"]["forge_has"], confirmed);
            assert_eq!(row["owed"].is_object(), !confirmed);
            // Nor does its record alone say where the task's branch is.
            let next = end(json!({"outcome":"clean","messages":[],
                "record":{"end_head":H2,"forge_has":true}}))
            .await;
            let head = if confirmed { H2 } else { H1 };
            assert_eq!(next["turns"][0]["body"]["end_head"], head);
            assert_eq!(next["turns"][0]["body"]["forge_has"], confirmed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_statement_alone_needs_a_preparation() {
        let (_p, handler) = begun("impl", None).await;
        let handoff = checkpoint(H1, true)["handoff"].clone();
        for (result, beyond) in [
            (json!({}), None),
            (json!({"owed_end":{}}), None),
            (json!({"handoff":handoff}), Some(Beyond::Stated)),
            (json!({"layers":[]}), Some(Beyond::Stated)),
            (
                json!({"handoff":handoff,"place_removed":true}),
                Some(Beyond::Unprepared),
            ),
        ] {
            assert_eq!(handler.beyond(&result).await, beyond, "{result}");
        }
        let good = line(&says(true, Some(H1), "new"));
        assert!(handler.prepared(&good).await["accepted"].is_object());
        assert_eq!(handler.beyond(&json!({"handoff":handoff})).await, None);
    }

    /// A bind that repeats half of what was carried does not hide the binding
    /// that has all of it.
    #[test]
    fn the_first_writer_states_the_whole_of_what_was_carried() {
        let whole =
            |n: u64, head: &str, wrote: &str| json!({"number":n,"carried":head,"wrote":[wrote]});
        let half = |n: u64, head: &str| json!({"number":n,"carried":head});
        let empty = json!({"number":2,"carried":H1,"wrote":[]});
        for (bindings, stated) in [
            (json!([whole(1, H1, "kimi"), half(2, H1)]), 1),
            (json!([whole(1, H1, "kimi"), empty]), 1),
            (
                json!([whole(1, H1, "kimi"), {"number":2,"wrote":["gpt"]}]),
                1,
            ),
            (json!([whole(1, H1, "kimi"), whole(2, H1, "gpt")]), 2),
            (json!([whole(1, H1, "kimi"), whole(2, H2, "gpt")]), 1),
            // None has all of it at this head: the readers are to see that.
            (json!([whole(1, H2, "kimi"), half(2, H1)]), 2),
            (json!([half(1, H2), whole(2, H2, "gpt")]), 2),
        ] {
            let value = json!({ "bindings": bindings });
            let found = carry(&value, &json!(H1)).unwrap();
            assert_eq!(found["number"], stated, "{value}");
        }
        assert!(carry(&json!({"bindings":[{"number":1}]}), &json!(H1)).is_none());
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

    /// Five moves each end a wait between the handoff's write and the save: each try finds
    /// its own handoff there, and writes no other.
    #[tokio::test(start_paused = true)]
    async fn a_preparation_that_moves_hold_up_writes_its_handoff_once() {
        let (p, handler) = begun("impl", Some(json!({"host":PLAYED_HOST}))).await;
        let (hub, key) = (&handler.bus.hub, seat::document(&handler.cfg.name));
        let asks = |value: &mut Value, from: usize| {
            let ids = (from..5).map(|n| json!({"kind":"build","id":format!("ask-{n}")}));
            value["asks"] = ids.collect();
        };
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let mut waits = live.value;
        asks(&mut waits, 0);
        let handoff = "doc.bridge.handoff.worker.impl.demo.12";
        let mut record = checkpoint(H1, true)["handoff"].clone();
        record["role"]["turn"] = json!(T2);
        let first = hub.doc_create(handoff, record).await.unwrap();
        waits["handoff"] = json!({"revision":first.0,"turn":T2});
        hub.doc_update(&key, waits, live.revision).await.unwrap();
        let mut gate = p.hub.gate(&format!("put:{key}"));
        let moves = async {
            for n in 1..=5 {
                gate.reached().await;
                let live = hub.doc_get(&key).await.unwrap().unwrap();
                let mut next = live.value;
                asks(&mut next, n);
                // The move's own write goes on. The next try is held again.
                let own = p.hub.gate(&format!("put:{key}"));
                own.open();
                hub.doc_update(&key, next, live.revision).await.unwrap();
                let held = std::mem::replace(&mut gate, p.hub.gate(&format!("put:{key}")));
                held.open();
            }
            gate.reached().await;
            gate.open();
        };
        let good = line(&after(H2, true));
        let (reply, ()) = tokio::join!(handler.prepared(&good), moves);
        assert!(reply["accepted"].is_object(), "{reply}");
        let doc = doc(&handler).await;
        assert_eq!(doc["asks"], json!([]));
        let writes = p.hub.writes();
        let wrote: Vec<_> = writes.iter().filter(|w| w.name == handoff).collect();
        assert_eq!(wrote.len(), 2, "the first, and its own");
        assert_eq!(doc["handoff"]["revision"], wrote[1].revision.0);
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

    /// The turn T2, begun and admitted by its note: what a restart finds.
    async fn left(owed: Option<Value>) -> (Player, Handler) {
        let (p, handler) = begun("impl", owed).await;
        let end = json!({"kind":"turn","turn":T2,"at":"20261218T000100Z"});
        let note = json!({"seat":doc(&handler).await["seat"],"note":"one","end":end});
        let hub = &handler.bus.hub;
        hub.doc_create(&dispatch::note_key("one"), note)
            .await
            .unwrap();
        (p, handler)
    }

    async fn restart(handler: &Handler) -> Result<()> {
        work::recover(&handler.bus, &handler.doc, &json!({})).await
    }

    /// The start of T2 as a writer's, at H1.
    fn writes(value: &Value) -> Value {
        let mut start = value["turn"]["start"].clone();
        for (key, value) in [
            ("can_write", json!(true)),
            ("start_head", json!(H1)),
            ("family", json!("gpt")),
        ] {
            start[key] = value;
        }
        start
    }

    async fn publish(p: &Player, kind: &str, body: &Value) {
        let draft = Draft::new(kind, body.clone()).v(3).id(T2);
        p.connect(&p.identity("bridge"))
            .publish(draft)
            .await
            .unwrap();
    }

    /// T1 pushed, and its handoff was lost: the next turn is told who wrote it.
    #[tokio::test(start_paused = true)]
    async fn a_debt_names_its_writer_beside_its_end() {
        let (_p, handler) = begun("impl", Some(json!({"host":PLAYED_HOST,"committed":H2}))).await;
        let value = doc(&handler).await;
        let document = Value::Null;
        let order = work::Order {
            cfg: &handler.cfg,
            value: &value,
            control: None,
            note: None,
            owing: Some(&value["turns"][0]),
            ready: None,
            mend: None,
            again: false,
            rules: 1,
            document: &document,
        };
        let job = order.job(&handler.bus).await.unwrap().unwrap();
        let owed = json!({"turn":"e1","writer":T1,"committed":H2});
        assert_eq!(job.request["owed"], owed);
        assert_eq!(job.turn["owed"], "e1");
        assert_eq!(job.turn["start"]["from_turn"], "e1");
        // The handoff is taken under that name alone.
        let mut wrong = after(H2, true);
        for other in [&owed["turn"], &json!(T2)] {
            wrong["checkpoint"]["handoff"]["role"]["turn"] = other.clone();
            let reply = handler.prepared(&line(&wrong)).await;
            assert!(reply.get("accepted").is_none(), "{reply}");
        }
        let mut right = after(H2, true);
        right["checkpoint"]["handoff"]["role"]["turn"] = owed["writer"].clone();
        let reply = handler.prepared(&line(&right)).await;
        assert!(reply["accepted"].is_object(), "{reply}");
        let done = &doc(&handler).await["turns"][0]["owed"]["done"]["body"];
        assert_eq!(
            (&done["from_turn"], &done["id"]),
            (&json!("e1"), &json!(T1))
        );
    }

    /// The start that the hub has is the turn's, though the document has no word of it: it
    /// is a writer's, whose round end runs alone first.
    #[tokio::test(start_paused = true)]
    async fn a_restart_takes_the_retained_start_and_names_the_cut_writer() {
        let (p, handler) = left(None).await;
        let start = writes(&doc(&handler).await);
        publish(&p, "evt.bridge.turn", &start).await;
        for _ in 0..2 {
            restart(&handler).await.unwrap();
            let turn = doc(&handler).await["turn"].clone();
            assert_eq!(
                (&turn["retained"], &turn["round"]),
                (&json!(true), &json!(true))
            );
            assert_eq!(turn["start"], start);
            assert_eq!(turns(&p).len(), 1);
        }
        let (cfg, free) = (&handler.cfg, Default::default());
        let first = work::first(&handler.bus, &handler.doc, cfg, 1, &free).await;
        let (id, job) = first.unwrap().unwrap();
        assert_eq!(id, T2);
        assert_eq!(job.request["owed"], json!({"turn":"e2","writer":T2}));
        assert_eq!(job.turn["start"]["from_turn"], "e2");
        assert_ne!(job.id, T2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_stops_at_a_message_that_is_not_the_turns_start() {
        let debt = || Some(json!({"host":PLAYED_HOST,"committed":H2}));
        let edits: [(&str, Value); 7] = [
            ("phase", json!("ended")),
            ("binding", json!(2)),
            ("id", json!(T1)),
            (
                "seat",
                json!({"kind":"worker","role":"impl","repo":"demo","issue":13}),
            ),
            ("notes", json!([])),
            ("notes", json!([{"id":"other"}])),
            ("notes", json!([{"id":"one"},{"id":"two"}])),
        ];
        let mut cases = Vec::new();
        for (key, value) in edits {
            cases.push(("evt.bridge.turn", Some((key, value)), false));
        }
        cases.push(("evt.bridge.note", None, false));
        // A saved preparation is of its own start alone.
        let other = Some(("start_head", json!(H2)));
        cases.push(("evt.bridge.turn", other, true));
        for (kind, edit, prepared) in cases {
            let (p, handler) = left(debt()).await;
            let mut value = doc(&handler).await;
            let mut start = writes(&value);
            if prepared {
                value["turn"]["start"] = start.clone();
                value["turn"]["prepared"] = says(true, Some(H1), "new");
                let key = seat::document(&handler.cfg.name);
                let hub = &handler.bus.hub;
                let at = hub.doc_get(&key).await.unwrap().unwrap().revision;
                hub.doc_update(&key, value.clone(), at).await.unwrap();
            }
            if let Some((key, value)) = &edit {
                start[*key] = value.clone();
            }
            publish(&p, kind, &start).await;
            let events = p.hub.stored().len();
            for _ in 0..2 {
                let error = restart(&handler).await.unwrap_err();
                let held = seat::Unread::of(&error).expect("a conflict");
                assert!(held.conflicts() && held.name == handler.cfg.name, "{held}");
            }
            // Nor does a bind from another host decide the turn.
            let cut = work::cut(&handler.bus, &value, &json!({}), false).await;
            assert!(cut.is_err(), "{kind} {edit:?}");
            assert_eq!(doc(&handler).await, value, "{kind} {edit:?}");
            assert_eq!(p.hub.stored().len(), events);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_notes_of_a_retained_start_are_the_turns_in_their_order() {
        let (p, handler) = left(None).await;
        let mut value = doc(&handler).await;
        let mut start = writes(&value);
        start["notes"] = json!([{"id":"one"},{"id":"two"}]);
        publish(&p, "evt.bridge.turn", &start).await;
        for (notes, ours) in [
            (json!(["one", "two"]), true),
            (json!(["two", "one"]), false),
            (json!(["one"]), false),
        ] {
            // The first note's end names the turn in either order.
            let first = notes[0].as_str().unwrap().to_owned();
            if first == "two" {
                let end = json!({"kind":"turn","turn":T2,"at":"20261218T000100Z"});
                let note = json!({"seat":value["seat"],"note":"two","end":end});
                let key = dispatch::note_key("two");
                handler.bus.hub.doc_create(&key, note).await.unwrap();
            }
            value["turn"]["notes"] = notes;
            let cut = work::cut(&handler.bus, &value, &json!({}), false).await;
            assert_eq!(cut.is_ok(), ours, "{}", value["turn"]["notes"]);
        }
    }

    /// The restart comes between the save and the statement, and roles asks for nothing
    /// again. Without a saved or a stated start the turn did nothing.
    #[tokio::test(start_paused = true)]
    async fn a_restart_states_the_saved_start_before_the_end() {
        for saves in [false, true] {
            let (p, handler) = left(None).await;
            let mut value = doc(&handler).await;
            if saves {
                let says = says(false, None, "none");
                value = saved(&value, &handler.cfg, &says, None, false).unwrap();
                let key = seat::document(&handler.cfg.name);
                let hub = &handler.bus.hub;
                let at = hub.doc_get(&key).await.unwrap().unwrap().revision;
                hub.doc_update(&key, value.clone(), at).await.unwrap();
            }
            for _ in 0..2 {
                restart(&handler).await.unwrap();
            }
            let halves = turns(&p);
            let ids: Vec<_> = halves.iter().map(|m| m.env.id.as_str()).collect();
            assert_eq!(ids, [T2, "e2"]);
            assert_eq!(halves[0].body, value["turn"]["start"]);
            assert_eq!(halves[1].body["ending"]["kind"], "restart");
            assert_eq!(halves[1].body["can_write"], false);
            assert!(halves[1].body["family"].is_null());
            assert!(doc(&handler).await["turns"][0].get("owed").is_none());
        }
    }

    /// A topic whose turn conflicts is held alone, and its control seat goes on.
    #[test]
    fn a_conflict_holds_the_topic_and_not_its_seat() {
        let name = "topic.desk.demo.12";
        let seat = json!(seat::parts(name).unwrap());
        let error = seat::Unread::conflict(&seat, T2).unwrap();
        let mut held = BTreeMap::new();
        topics::hold(&mut held, error).unwrap();
        assert!(held[name].conflicts());
        let check = json!(seat::health(&[held[name].clone()], "one")).to_string();
        assert!(
            check.contains(T2) && !check.contains("seat renew"),
            "{check}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_mend_turn_prepares_without_writing_or_model_and_publishes_its_start() {
        let (p, handler) = begun("impl", None).await;
        let hub = &handler.bus.hub;
        let key = seat::document(&handler.cfg.name);
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let mut value = live.value;
        value["turn"]["notes"] = json!([]);
        value["turn"]["mend"] = json!("refused-8865-7c1e");
        value["turn"]["start"]["notes"] = json!([]);
        value["turn"]["start"]["mend"] = json!("refused-8865-7c1e");
        hub.doc_update(&key, value, live.revision).await.unwrap();

        // A mend turn may neither write nor run a model.
        for forbidden in [says(true, Some(H1), "none"), says(false, Some(H1), "new")] {
            let reply = handler.prepared(&line(&forbidden)).await;
            assert!(reply["error"].is_string(), "{reply}");
        }
        assert!(turns(&p).is_empty());

        // Non-writing, no-model preparation succeeds and publishes a valid mend start event.
        let ok = says(false, Some(H1), "none");
        let reply = handler.prepared(&line(&ok)).await;
        assert_eq!(reply["accepted"]["writes"], false);
        assert_eq!(reply["accepted"]["session"], "none");
        assert_eq!(reply["accepted"]["start_head"], H1);
        let stated = turns(&p);
        assert_eq!(stated.len(), 1);
        let body = &stated[0].body;
        assert_eq!(body["phase"], "started");
        assert_eq!(body["mend"], "refused-8865-7c1e");
        assert_eq!(body["notes"], json!([]));
        assert_eq!(body["can_write"], false);
        assert!(body["family"].is_null());
        assert_eq!(body["start_head"], H1);
        assert!(body.get("runtime").is_none());
        assert!(body.get("model").is_none());
        assert!(body.get("override").is_none());
        assert!(body.get("from_turn").is_none());
    }
}
