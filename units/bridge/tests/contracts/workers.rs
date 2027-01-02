//! Workers bound to a task and the topics of a control seat, on the memory
//! hub. In the gate a function plays `roles` and a seat adaptor, and in the integration
//! tier a shell script does.
use super::*;
use hgl_ai_kit::hub::{Answer, Seat};
use std::collections::BTreeMap;

crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/deputy.rs"]
    mod deputy;
}
crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/gather.rs"]
    mod gather;
}
crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/given_up.rs"]
    mod given_up;
}
#[path = "handover.rs"]
pub(super) mod handover;
#[path = "idle.rs"]
mod idle;
crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/logins.rs"]
    mod logins;
}
crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/owner_ways.rs"]
    mod owner_ways;
}
#[path = "settling.rs"]
mod settling;
crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/unread.rs"]
    mod unread;
}
crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../integration/workers/unreported.rs"]
    mod unreported;
}
#[path = "ways.rs"]
mod ways;

const DOC: &str = "doc.bridge.seat.worker.impl.demo.12";
const HANDOFF: &str = "doc.bridge.handoff.worker.impl.demo.12";
const THREAD: &str = "doc.state.thread.demo.12";
const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";

/// The task's base: the head of a first writer's tree.
const H0: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Script(
    PathBuf,
    std::sync::Mutex<BTreeMap<usize, std::net::TcpListener>>,
);

impl Script {
    #[cfg_attr(not(feature = "integration"), allow(unused_variables))]
    fn new(dir: PathBuf, head: PathBuf, answer: Value) -> Self {
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(feature = "integration")]
        stand_ins::write_script(&dir, &head, H0);
        let script = Self(dir, Default::default());
        script.answers(answer);
        script
    }
    fn program(&self) -> PathBuf {
        self.0.join("program")
    }
    /// What plays this `roles`, and each adaptor, in the gate. It reads and keeps the files
    /// that the shell script does, for a turn that runs no writer.
    fn plays(&self) -> Option<PlayedCommand> {
        if cfg!(feature = "integration") {
            return None;
        }
        let dir = self.0.clone();
        let runs = std::sync::atomic::AtomicUsize::new(0);
        Some(std::sync::Arc::new(move |command, request| {
            match command {
                "turn" => (),
                "forget" => return Ok(vec![json!({"forgotten":true})]),
                _ => return Err(std::io::ErrorKind::NotFound.into()),
            }
            let run = runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            std::fs::write(dir.join(format!("run.{run}")), request.to_string())?;
            let answer = std::fs::read(dir.join(format!("answer.{run}")))
                .or_else(|_| std::fs::read(dir.join("answer")))?;
            let prepared = json!({"token":"played","prepared":{"turn_id":request["turn_id"],
                "binding":request["binding"]["number"],"writes":false,"start_head":H0,
                "session":"new"}});
            Ok(vec![prepared, serde_json::from_slice(&answer)?])
        }))
    }
    fn answers(&self, answer: Value) {
        std::fs::write(self.0.join("answer"), format!("{answer}\n")).unwrap();
    }
    fn answer(&self, run: usize, answer: Value) {
        std::fs::write(self.0.join(format!("answer.{run}")), format!("{answer}\n")).unwrap();
    }
    /// What each run of the desk answers, whatever its number.
    fn desk_answers(&self, answer: Value) {
        std::fs::write(self.0.join("answer.desk"), format!("{answer}\n")).unwrap();
    }
    /// Run N stops before it prepares.
    fn stops(&self, run: usize) {
        std::fs::write(self.0.join(format!("stops.{run}")), "").unwrap();
    }
    /// Each run claims the tree for itself.
    fn claims(&self) {
        std::fs::write(self.0.join("claims"), "").unwrap();
    }
    /// The reply to what run N prepared, once that run has ended.
    fn reply(&self, run: usize) -> Value {
        let reply = std::fs::read_to_string(self.0.join(format!("reply.{run}"))).unwrap();
        serde_json::from_str(&reply).unwrap()
    }
    /// Run N's reply goes into a pipe, for [`Self::replied`].
    fn pipes_reply(&self, run: usize) {
        let path = self.0.join(format!("reply.{run}"));
        let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `path` is a C string that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    /// The reply to what run N prepared, while that run still goes on: this waits until the
    /// run has written it, and fails at once if a turn crashes without a result.
    async fn replied(&self, hub: &MemoryHub, run: usize) -> Value {
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            net::unix::pipe,
        };
        let path = self.0.join(format!("reply.{run}"));
        let rx = pipe::OpenOptions::new().open_receiver(&path).unwrap();
        // Keep a write handle open so reading waits instead of seeing EOF before the run opens it.
        let _keep = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut reader = BufReader::new(rx);
        let mut line = String::new();
        tokio::select! {
            biased;
            read = reader.read_line(&mut line) => {
                read.unwrap();
                serde_json::from_str(&line).unwrap()
            }
            () = hub.until(|h| turn_crashed(h).is_some()) => {
                panic!("{}", turn_crashed(hub).unwrap());
            }
        }
    }
    fn hold(&self, run: usize) {
        std::fs::write(self.0.join(format!("hold.{run}")), "").unwrap();
    }
    /// Hold run N after preparation until [`Self::release`] opens its gate.
    #[cfg(feature = "integration")]
    fn gate(&self, run: usize) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        std::fs::write(
            self.0.join(format!("gate.{run}")),
            format!("{}/{}\n", addr.ip(), addr.port()),
        )
        .unwrap();
        self.1.lock().unwrap().insert(run, listener);
    }
    async fn release(&self, hub: &MemoryHub, run: usize) {
        use tokio::io::AsyncWriteExt;
        let mut stream = self.at_gate(hub, run).await;
        let _ = stream.write_all(b"\n").await;
    }
    async fn at_gate(&self, hub: &MemoryHub, run: usize) -> tokio::net::TcpStream {
        let listener = self
            .1
            .lock()
            .unwrap()
            .remove(&run)
            .expect("missing gate listener");
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::select! {
            biased;
            accepted = listener.accept() => accepted.unwrap().0,
            () = hub.until(|h| turn_crashed(h).is_some()) => {
                panic!("{}", turn_crashed(hub).unwrap());
            }
        }
    }
    /// Run N has the bridge send `message` while it runs.
    fn sends(&self, run: usize, message: Value) {
        std::fs::write(self.0.join(format!("sends.{run}")), message.to_string()).unwrap();
    }
    /// The requests in run order. Overlapping runs take separate slots
    /// (review 12329 item 13); a stopped bridge can leave one unwritten.
    fn runs(&self) -> Vec<Value> {
        let mut slots: Vec<(u64, PathBuf)> = std::fs::read_dir(&self.0)
            .unwrap()
            .filter_map(|e| {
                let path = e.ok()?.path();
                let n = path
                    .file_name()?
                    .to_str()?
                    .strip_prefix("run.")?
                    .parse()
                    .ok()?;
                Some((n, path))
            })
            .collect();
        slots.sort();
        slots
            .into_iter()
            .filter_map(|(_, request)| {
                serde_json::from_str(&std::fs::read_to_string(request).ok()?).ok()
            })
            .collect()
    }
}

/// A writer's turn that commits `head`, which the forge takes.
fn wrote(head: &str) -> Value {
    json!({"outcome":"clean","messages":[],
        "handoff":{"model":{"turn":"TURN_ID","done":"written"},
            "role":{"turn":"TURN_ID","head":head,"commits":[head],"asked":[]}},
        "round_end":{"head":head,"branch":"task","pushed":true,"commits":[head]},
        "record":record(head, true),
        "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})
}

/// The versions of the context layers that a turn's result names.
fn versions() -> Value {
    json!({"core":H1,"project":H2,"role":H3})
}

/// `result`, of a session that has those versions.
fn layered(mut result: Value) -> Value {
    result["layers"] = versions();
    result
}

/// Roles' record of a writer's run that committed `head` (roles, record).
fn record(head: &str, pushed: bool) -> Value {
    let mut record = json!({"phase":"ended","id":"TURN_ID","host":PLAYED_HOST,
        "seat":worker("impl"),"started_at":"20261218T000000Z","notes":[],
        "ended_at":"20261218T000000Z","duration_ms":0,
        "outcome":if pushed { "clean" } else { "failed" },
        "start_head":"START_HEAD","can_write":true,"family":"gpt",
        "account":"login","runtime":"codex","model":"model-a","end_head":head,
        "forge_has":pushed});
    if !pushed {
        record["owed_host"] = json!(PLAYED_HOST);
    }
    record
}

fn failed(mut result: Value) -> Value {
    result["outcome"] = json!("failed");
    result["messages"] = json!([]);
    result["failure"] = json!({"turn_id":"TURN_ID","why":"push refused",
        "ending":{"kind":"crashed","why":"push refused"}});
    result
}

/// A writer's turn that commits `head`, which the forge refuses.
fn refused(head: &str) -> Value {
    failed(
        json!({"round_end":{"head":head,"pushed":false,"refusal":"hook declined","commits":[head]},
        "record":record(head, false),
        "run":{"session":"model-a-[impl-demo#12]","result_ok":true}}),
    )
}

/// The owed round end, as a run alone or a note's turn states it.
fn paid(head: &str, pushed: bool) -> Value {
    let mut end = json!({"turn":"OWED_ID","head":head,"pushed":pushed,"commits":[head],
        "committed":head});
    if !pushed {
        end["refusal"] = json!("hook declined again");
    }
    end
}

const ASK: &str = "req-0104-7c1e";

/// An accepted build of the task that is awaited.
fn build(id: &str) -> Value {
    json!({"id":id,"kind":"build","turn":"20261217T000000Z-gone",
        "task":{"repo":"demo","issue":12}})
}

/// A run alone that pays the debt it was given.
fn alone(head: &str) -> Value {
    json!({"outcome":"clean","messages":[],"owed_end":paid(head, true)})
}

/// The note that each run was started with, none for a run alone.
fn notes_of(runs: &[Value]) -> Vec<Value> {
    let id = |r: &Value| r["notes"][0]["note"]["env"]["id"].clone();
    runs.iter().map(id).collect()
}

/// A turn that ran no model and wrote nothing.
fn quiet() -> Value {
    json!({"outcome":"clean","messages":[]})
}

fn worker(role: &str) -> Seat {
    Seat::Worker {
        role: role.into(),
        repo: "demo".into(),
        issue: 12,
    }
}

/// What the notifier wakes the deputy with (note.wake.v1).
fn wake() -> Value {
    json!({"event":{"kind":"evt.deploy.rolled_back","id":"evt-1",
        "title":"The owner unit was rolled back","link":"https://console.example/deploy"},
        "stage":"beside"})
}

fn worker_rules() -> Value {
    let mut rules = rules(json!([]));
    rules["accounts"]["other"] = json!({"host":"second","user":own(),"runtime":"claude"});
    rules["models"] = json!({"model-a":{"family":"gpt"},"model-b":{"family":"claude"}});
    let models = json!([{"model":"model-a","accounts":["login"]},
        {"model":"model-b","accounts":["other"]}]);
    rules["mix"] = ["impl", "review", "debug", "test"]
        .into_iter()
        .map(|role| json!({"role":role,"class":"standard","models":models}))
        .collect();
    rules
}

struct W {
    h: H,
    roles: Script,
    adaptor: Script,
}

impl W {
    async fn new() -> Self {
        let mut h = H::new(json!([])).await;
        h.change(worker_rules()).await;
        let mut first = thread(12);
        first["parts"] = json!(2);
        let comment = json!({"id":7,"author":"owner","body":"Keep the flag."});
        let state = h.p.connect(&h.p.identity("state"));
        let at = state.doc_get(THREAD).await.unwrap().unwrap().revision;
        state.doc_update(THREAD, first, at).await.unwrap();
        let more = json!({"repo":"demo","issue":12,"part":2,"comments":[comment],
            "folded":thread(12)["folded"]});
        state
            .doc_create(&format!("{THREAD}.2"), more)
            .await
            .unwrap();
        let roles = Script::new(
            h.opts.data_dir.join("roles"),
            h.opts.data_dir.join("head"),
            wrote(H1),
        );
        let adaptor = Script::new(
            h.opts.data_dir.join("adaptor"),
            h.opts.data_dir.join("adaptor-head"),
            json!({"forgotten":true}),
        );
        h.opts.roles = roles.program();
        h.opts.played_command = roles.plays();
        h.opts.adaptors = ["codex", "claude"]
            .map(|runtime| (runtime.to_owned(), adaptor.program()))
            .into();
        Self { h, roles, adaptor }
    }

    /// A bridge on a plain connection, so a request goes to the host it names.
    async fn start(&self) -> Running {
        self.start_as(self.h.opts.clone()).await
    }
    async fn start_as(&self, opts: Options) -> Running {
        let hub = self.h.p.hub.connect(&format!("bridge.{}", opts.host));
        Bridge::start(std::sync::Arc::new(hub), opts, self.h.p.clock.now(), None)
            .await
            .unwrap()
    }

    /// The bridge of the other host, with a `roles` of its own.
    async fn second(&self) -> (Running, Script) {
        self.second_with_head(self.h.opts.data_dir.join("head"))
            .await
    }

    async fn second_with_head(&self, head: PathBuf) -> (Running, Script) {
        let mut opts = on(&self.h.opts, "second");
        opts.data_dir.push("second");
        let roles = Script::new(opts.data_dir.join("roles"), head, wrote(H2));
        opts.roles = roles.program();
        opts.played_command = roles.plays();
        (self.start_as(opts).await, roles)
    }

    async fn ask(&self, body: Value) -> Value {
        let hub = self.h.p.connect("coordinator");
        let until = self.h.p.clock.now() + chrono::Duration::seconds(60);
        match hub
            .request(Draft::new("req.bridge.bind", body), until)
            .await
            .unwrap()
        {
            Answer::Reply(m) => m.body,
            Answer::NoAnswer { .. } => panic!("no answer"),
        }
    }

    async fn bind(&self, role: &str, number: u64) {
        let reply = self.ask(here(role, number)).await;
        assert_eq!(reply["state"], "done", "{reply}");
    }

    async fn note(&self, role: &str, id: &str, kind: &str, body: Value) -> Place {
        let note = Draft::new(kind, body).id(id).about(demo());
        let hub = self.h.p.connect("coordinator");
        hub.send_note_to(&worker(role), note).await.unwrap().place
    }

    async fn assign(&self, id: &str) -> Place {
        self.note("impl", id, "note.assign", json!({"text":"work"}))
            .await
    }

    async fn end_turn(&self, turn: &Value) {
        let body = json!({"turn":turn,"decision":{"action":"end"},"reason":"go on"});
        let hub = self.h.p.connect("operator");
        let until = self.h.p.clock.now() + chrono::Duration::seconds(60);
        let Answer::Reply(m) = hub
            .request(Draft::new("req.bridge.run", body), until)
            .await
            .unwrap()
        else {
            panic!("no answer")
        };
        assert_eq!(m.body["state"], "accepted");
    }

    /// Step the clock `n` beats. Each beat writes the control seat's lease.
    async fn beats(&self, n: usize) {
        for _ in 0..n {
            let seen = self.h.p.hub.writes().len();
            self.h.p.clock.advance(chrono::Duration::seconds(31));
            let wrote = |hub: &MemoryHub| {
                all_started(hub);
                hub.writes().len() > seen
            };
            self.h.p.hub.until(wrote).await;
        }
    }

    /// Wait for the newest write of a document that `ready` takes.
    async fn until(&self, name: &str, ready: impl Fn(&Value) -> bool) -> Value {
        self.h
            .p
            .hub
            .until(|hub| {
                all_started(hub);
                hub.writes()
                    .iter()
                    .rev()
                    .find(|w| w.name == name)
                    .is_some_and(|w| ready(&w.value))
            })
            .await;
        self.h.doc(name).await
    }

    /// Wait for each host's own copy of a note to be acknowledged: their
    /// inboxes are separate durables.
    async fn acked_by(&self, place: &Place, hosts: usize) {
        let acks = |hub: &MemoryHub| hub.events(place).iter().filter(|e| **e == Ev::Ack).count();
        let done = |hub: &MemoryHub| {
            all_started(hub);
            acks(hub) >= hosts
        };
        self.h.p.hub.until(done).await;
        assert_eq!(acks(&self.h.p.hub), hosts);
    }

    /// The bridge of `host` as a writer of a document, between two of the
    /// bridge's own writes.
    async fn amend(&self, host: &str, name: &str, change: impl FnOnce(&mut Value)) {
        use hgl_ai_kit::Hub;
        let hub = self.h.p.hub.connect(&format!("bridge.{host}"));
        let live = hub.doc_get(name).await.unwrap().unwrap();
        let mut next = live.value;
        change(&mut next);
        hub.doc_update(name, next, live.revision).await.unwrap();
    }

    /// The builder's answer to the ask `ask` of a seat.
    async fn built(&self, to: &Seat, id: &str, ask: &str) -> Place {
        let about = kit::About {
            ask: Some(ask.into()),
            ..demo()
        };
        let body = self.build_of(to, ask).await;
        let note = Draft::new("note.build", body).id(id).about(about);
        let hub = self.h.p.connect("builder");
        hub.send_note_to(to, note).await.unwrap().place
    }

    /// The record of the build that answers `ask`, and its note's body.
    async fn build_of(&self, to: &Seat, ask: &str) -> Value {
        let name = match to {
            Seat::Control { name } => format!("doc.bridge.seat.control.{name}"),
            _ => format!("doc.bridge.seat.{}", to.key().unwrap()),
        };
        let hub = self.h.p.connect(&self.h.p.identity("bridge"));
        let doc = hub.doc_get(&name).await.unwrap();
        let row = doc
            .and_then(|d| {
                let rows = d.value["asks"].as_array()?;
                rows.iter().find(|a| a["id"] == ask).cloned()
            })
            .unwrap_or_else(|| json!({}));
        builder_wrote(&self.h.p, &json!(to), ask, &row, "pass").await
    }

    /// The implementor's first turn, cut by a stop of the bridge, with the
    /// build `ASK` awaited. Its slot is run 1.
    async fn cut_waiting(&self, running: Running) -> Value {
        self.roles.hold(1);
        self.assign("cut").await;
        self.h
            .p
            .hub
            .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
            .await;
        running.stop().await.unwrap();
        // The command may not have taken its slot before the stop.
        std::fs::write(self.roles.0.join("run.1"), "{}").unwrap();
        std::fs::remove_file(self.roles.0.join("hold.1")).unwrap();
        self.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([build(ASK)]))
            .await;
        self.h.doc(DOC).await["turn"].clone()
    }

    /// The pushes that State shows the task waiting for: an end that says the
    /// forge lacks its head opens one, whatever the turn may write, and its
    /// done closes it (units/state/src/tasks.rs `Wait::Push`).
    fn push_waits(&self) -> std::collections::BTreeSet<String> {
        let mut waits = std::collections::BTreeSet::new();
        for turn in self.h.events("evt.bridge.turn") {
            match turn.body["phase"].as_str() {
                Some("ended" | "failed") if turn.body["forge_has"] == false => {
                    waits.insert(turn.env.id.clone());
                }
                Some("round-end-done") => {
                    waits.remove(turn.body["from_turn"].as_str().unwrap());
                }
                _ => {}
            }
        }
        waits
    }

    fn turns(&self, phase: &str) -> Vec<Message> {
        let mut turns = self.h.events("evt.bridge.turn");
        turns.retain(|t| t.body["phase"] == phase);
        turns
    }

    fn seats(&self, state: &str) -> Vec<Value> {
        self.h
            .events("evt.bridge.seat")
            .into_iter()
            .filter(|e| e.body["state"] == state)
            .map(|e| e.body)
            .collect()
    }

    fn check(&mut self) {
        self.h.check();
        self.check_turns();
    }

    fn check_turns(&self) {
        assert!(self.h.p.hub.refused_reads().is_empty());
        let turns = self.h.events("evt.bridge.turn");
        for turn in &turns {
            assert!(state_reads(&turn.body), "{}", turn.body);
        }
        let pairs: Vec<_> = turns
            .iter()
            .map(|t| (t.env.id.clone(), t.body.clone()))
            .collect();
        if let Err(why) = writer_pairs(&pairs) {
            panic!("the coordinator refuses the writer events: {why}");
        }
    }
}

/// The coordinator's pair rules for writer evidence
/// (units/coordinator/src/writers.rs `record` and `chain`): a writing start
/// and its end agree, each writing end has a start head and a resolved end
/// head, and a writing start has a writing end. A round end still owed at
/// the end of a test is no conflict.
fn writer_pairs(events: &[(String, Value)]) -> Result<(), String> {
    let mut starts = BTreeMap::new();
    let mut ends = BTreeMap::new();
    let mut done = BTreeMap::new();
    for (event, b) in events {
        let (table, key) = if b["phase"] == "round-end-done" {
            (&mut done, b["from_turn"].as_str().unwrap().to_owned())
        } else if b["can_write"] != true {
            continue;
        } else if b["phase"] == "started" {
            (&mut starts, b["id"].as_str().unwrap().to_owned())
        } else {
            (&mut ends, event.clone())
        };
        if let Some(previous) = table.insert(key, b.clone())
            && &previous != b
        {
            return Err(format!("conflicting turn evidence: {previous} and {b}"));
        }
    }
    if let Some(id) = done.keys().find(|id| !ends.contains_key(*id)) {
        return Err(format!("missing owing turn {id}"));
    }
    let field = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    let mut completed = std::collections::BTreeSet::new();
    let mut tips = BTreeMap::new();
    for (id, turn) in &ends {
        let began = starts.get(turn["id"].as_str().unwrap());
        if !completed.insert(turn["id"].clone().to_string()) {
            return Err(format!("two ends of {}", turn["id"]));
        }
        if let Some(s) = began {
            for k in [
                "task",
                "host",
                "model",
                "role",
                "seat",
                "family",
                "binding",
                "start_head",
            ] {
                if field(s, k) != field(turn, k) {
                    return Err(format!("conflicting writer turn on {k}: {s} and {turn}"));
                }
            }
            if s["from_turn"].is_string()
                && turn["from_turn"].is_string()
                && s["from_turn"] != turn["from_turn"]
            {
                return Err(format!("conflicting writer turn on from_turn: {turn}"));
            }
        }
        if turn["task"].is_null() || turn["binding"].as_u64().unwrap_or(0) == 0 {
            return Err(format!("missing turn task or binding: {turn}"));
        }
        if !turn["start_head"].is_string() {
            return Err(format!("missing turn start head: {turn}"));
        }
        let end = match (turn["forge_has"].as_bool(), done.get(id)) {
            (Some(true), None) => turn["end_head"].clone(),
            (Some(false), Some(d))
                if turn["end_head"].is_string() && turn["end_head"] != d["end_head"] =>
            {
                return Err(format!("changed committed tip: {turn} and {d}"));
            }
            (Some(false), Some(d))
                if ["id", "host", "seat", "binding", "family", "task"]
                    .iter()
                    .all(|k| field(turn, k) == field(d, k)) =>
            {
                d["end_head"].clone()
            }
            (Some(false), None) => continue,
            _ => return Err(format!("missing or conflicting round end: {turn}")),
        };
        if !end.is_string() {
            return Err(format!("missing turn end head: {turn}"));
        }
        tips.insert(id.clone(), end);
        if turn["seat"]["role"] == "pin" && turn["family"].is_null() && turn["model"].is_null() {
            continue;
        }
        if !turn["family"].is_string() || !turn["model"].is_string() {
            return Err(format!("unknown writer family or model: {turn}"));
        }
    }
    let open: Vec<_> = starts
        .iter()
        .filter(|(id, _)| !completed.contains(&json!(id).to_string()))
        .map(|(id, _)| id.clone())
        .collect();
    let running = |id: &String| {
        events
            .iter()
            .all(|(_, b)| b["id"] != id.as_str() || b["phase"] == "started")
    };
    if let Some(id) = open.iter().find(|id| !running(id)) {
        return Err(format!("missing writer end of {id}"));
    }
    // Each writer that takes up a predecessor starts at the head that the
    // predecessor's link left. One still owed at the end of a test is open.
    for turn in ends.values() {
        let began = starts.get(turn["id"].as_str().unwrap());
        let Some(from) = turn["from_turn"]
            .as_str()
            .or_else(|| began.and_then(|s| s["from_turn"].as_str()))
        else {
            continue;
        };
        match tips.get(from) {
            Some(tip) if *tip == turn["start_head"] => {}
            Some(tip) => return Err(format!("stale successor of {from} at {tip}: {turn}")),
            // Still owed: a successor starts at its committed head, where
            // there is one.
            None if ends.get(from).is_some_and(|p| {
                !done.contains_key(from)
                    && (!p["end_head"].is_string() || p["end_head"] == turn["start_head"])
            }) => {}
            _ => return Err(format!("missing prior writer turn {from}: {turn}")),
        }
    }
    Ok(())
}

/// The mirror refuses what the reader refuses: a done that moves an owing
/// end's committed head, and a successor that starts elsewhere than its
/// predecessor's tip (review 12329 item 10).
#[test]
fn the_writer_mirror_refuses_a_moved_tip_and_a_stale_successor() {
    let turn = |id: &str, start: &str, end: Option<&str>, forge: bool, from: Option<&str>| {
        let mut b = json!({"phase":"ended","id":id,"host":"h","seat":worker("impl"),
            "task":{"repo":"demo","issue":12},"binding":1,"family":"gpt","model":"m",
            "can_write":true,"start_head":start,"forge_has":forge});
        if let Some(end) = end {
            b["end_head"] = json!(end);
        }
        if let Some(from) = from {
            b["from_turn"] = json!(from);
        }
        b
    };
    let done = |from: &str, head: &str| {
        json!({"phase":"round-end-done","id":"a","host":"h","seat":worker("impl"),
            "task":{"repo":"demo","issue":12},"binding":1,"family":"gpt",
            "end_head":head,"forge_has":true,"from_turn":from})
    };
    let owing = ("ea".to_owned(), turn("a", H0, Some(H1), false, None));
    let at = |head: &str| ("eb".to_owned(), turn("b", head, Some(H3), true, Some("ea")));
    let paid = |head: &str| ("da".to_owned(), done("ea", head));
    assert_eq!(writer_pairs(&[owing.clone(), paid(H1), at(H1)]), Ok(()));
    let moved = writer_pairs(&[owing.clone(), paid(H2), at(H2)]).unwrap_err();
    assert!(moved.starts_with("changed committed tip"), "{moved}");
    let stale = writer_pairs(&[owing.clone(), paid(H1), at(H0)]).unwrap_err();
    assert!(stale.starts_with("stale successor"), "{stale}");
    // Still owed: a successor at another head than the committed one.
    let early = writer_pairs(&[owing.clone(), at(H2)]).unwrap_err();
    assert!(early.starts_with("missing prior writer turn"), "{early}");
    // An uncommitted debt has no head until its done states one.
    let open = ("ea".to_owned(), turn("a", H0, None, false, None));
    assert_eq!(writer_pairs(&[open.clone(), paid(H2), at(H2)]), Ok(()));
    let stale = writer_pairs(&[open, paid(H2), at(H0)]).unwrap_err();
    assert!(stale.starts_with("stale successor"), "{stale}");
}

/// The reader's rule for a turn event (units/state/src/lib.rs `valid_turn`):
/// a run with no note emits only its end.
/// A close run again has none either, and its start is stated all the same,
/// since it prepared (cmd.bridge.prepared.v1): State sets that start aside and
/// takes the end.
fn state_reads(b: &Value) -> bool {
    let rows = |v: &Value| v.as_array().map_or(0, Vec::len);
    if b["phase"] == "started" && b["can_write"] == false && rows(&b["notes"]) == 0 {
        return b["family"].is_null() || b["seat"]["kind"] == "topic";
    }
    if rows(&b["notes"]) == 0 {
        return b["note"].is_null()
            && rows(&b["trigger"]) == 0
            && matches!(
                b["phase"].as_str(),
                Some("ended" | "failed" | "round-end-done")
            )
            && !(b["override"].is_string() && b["from_turn"].is_string());
    }
    !b["override"].is_string() && b["phase"] != "round-end-done"
}

fn here(role: &str, number: u64) -> Value {
    json!({"worker":worker(role),"number":number,"account":"login","model":"model-a",
        "host":PLAYED_HOST,"step":format!("dec-{role}-{number}")})
}

fn there(role: &str, number: u64) -> Value {
    json!({"worker":worker(role),"number":number,"account":"other","model":"model-b",
        "host":"second","step":format!("dec-{role}-{number}")})
}

crate::integration_items!("tests_contracts_workers.rs");

/// `hgl-ai tree free`, played: these answers, and then each tree is freed. What it is
/// asked comes by the channel.
fn frees(
    first: Vec<(i32, Value)>,
) -> (
    hgl_ai_bridge::PlayedTree,
    tokio::sync::watch::Receiver<Vec<Value>>,
) {
    let (asked, asks) = tokio::sync::watch::channel(Vec::<Value>::new());
    let tree: hgl_ai_bridge::PlayedTree = std::sync::Arc::new(move |words| {
        let request = freeing(words);
        let key = request["key"].clone();
        let at = asked.borrow().len();
        asked.send_modify(|all| all.push(request));
        let freed = (0, json!({"key":key,"freed":true}));
        first.get(at).cloned().unwrap_or(freed)
    });
    (tree, asks)
}

/// A turn that no document names still has the reviewer's tree, and no listing tells it: it
/// can wait for the place of any task of the host. Here it never comes, as the host file has
/// no work root. The start asks for its own tree alone, and again where tree did not tell
/// (hgl-ai#8586).
#[tokio::test(start_paused = true)]
async fn a_turn_starts_while_no_listing_says_who_has_its_tree() {
    let mut w = W::new().await;
    let file = w.h.opts.data_dir.join("host.toml");
    std::fs::write(&file, "[tree]\nhost = 'one'\n").unwrap();
    w.h.opts.file = Some(file);
    let dead = json!({"kind":"turn","seat":worker("review"),
        "turn":format!("20261216T220800Z-{PLAYED_HOST}-review-demo-12-1-1")});
    let held = json!({"code":"in-use","error":"another turn has it","holder":dead});
    let failed = json!({"code":"tree","error":"no space"});
    let (tree, mut asks) = frees(vec![(1, failed), (1, held)]);
    w.h.opts.played_tree = Some(tree);
    let running = w.start().await;
    w.bind("review", 1).await;
    for (note, ends) in [("first", 1), ("second", 2)] {
        w.note("review", note, "note.assign", json!({"text":"read"}))
            .await;
        if ends == 1 {
            asks.wait_for(|asks| asks.len() == 1).await.unwrap();
            assert!(w.roles.runs().is_empty(), "a turn beside an unknown holder");
            w.beats(2).await;
        }
        w.until("doc.bridge.seat.worker.review.demo.12", |d| {
            d.get("turn").is_none()
                && d["turns"].as_array().is_some_and(|all| all.len() == ends)
                && d["turns"][ends - 1]["published"] == true
        })
        .await;
    }
    running.stop().await.unwrap();
    // Two questions, in the name of no turn that ever was, one free, and one re-probe
    // confirming the reader's other tree has no second stale claim (hgl-ai#8711).
    let asks = asks.borrow().clone();
    let [unknown, asked, freed, again] = asks.as_slice() else {
        panic!("{asks:?}");
    };
    assert_eq!(unknown["key"], asked["key"]);
    let key = json!(format!("{PLAYED_HOST}=demo=12"));
    assert_eq!(
        (&asked["key"], &asked["user"]["seat"]),
        (&key, &dead["seat"])
    );
    assert!(asked["user"]["turn"].as_str().unwrap().contains("-nobody-"));
    assert_eq!(*freed, json!({"key":key,"user":dead}));
    assert_eq!(
        (&again["key"], &again["user"]["seat"]),
        (&key, &dead["seat"])
    );
    assert!(again["user"]["turn"].as_str().unwrap().contains("-nobody-"));
}

/// hgl-ai#8711: while no listing answers, reviewer 12 holds the task tree and reviewer 13
/// holds the separate review tree at the same key (`units/tree/integration/live/reading.rs`).
/// Neither is in a seat document. The bridge frees 12, probes again, frees 13, and probes
/// once more before starting 12's turn.
#[tokio::test(start_paused = true)]
async fn a_readers_probe_frees_a_second_stale_claim_before_starting() {
    let mut w = W::new().await;
    let file = w.h.opts.data_dir.join("host.toml");
    std::fs::write(&file, "[tree]\nhost = 'one'\n").unwrap();
    w.h.opts.file = Some(file);
    let key = format!("{PLAYED_HOST}=demo=12");
    let seat12 = json!(worker("review"));
    let mut seat13 = seat12.clone();
    seat13["issue"] = json!(13);
    let dead12 = json!({"kind":"turn","seat":seat12,
        "turn":format!("20261216T220800Z-{PLAYED_HOST}-review-demo-12-1-1")});
    let dead13 = json!({"kind":"turn","seat":seat13,
        "turn":format!("20261216T220801Z-{PLAYED_HOST}-review-demo-13-1-1")});
    let trees = std::sync::Arc::new(std::sync::Mutex::new((
        Some(dead12.clone()),
        Some(dead13.clone()),
    )));
    let state = trees.clone();
    let (asked, asks) = tokio::sync::watch::channel(Vec::<Value>::new());
    w.h.opts.played_tree = Some(std::sync::Arc::new(move |words| {
        let request = freeing(words);
        asked.send_modify(|all| all.push(request.clone()));
        let user = &request["user"];
        let mut trees = state.lock().unwrap();
        let target = if trees.1.as_ref() == Some(user) {
            &mut trees.1
        } else if trees
            .0
            .as_ref()
            .is_some_and(|first| first["seat"] == user["seat"])
        {
            &mut trees.0
        } else if trees.1.is_some() {
            &mut trees.1
        } else {
            &mut trees.0
        };
        match target {
            Some(owner) if owner == user => {
                *target = None;
                (0, json!({"key":request["key"],"freed":true}))
            }
            Some(owner) => (
                1,
                json!({"code":"in-use","error":"another turn has it","holder":owner}),
            ),
            None => (0, json!({"key":request["key"],"freed":false})),
        }
    }));
    let running = w.start().await;
    w.bind("review", 1).await;
    w.note("review", "first", "note.assign", json!({"text":"read"}))
        .await;
    w.until("doc.bridge.seat.worker.review.demo.12", |d| {
        d.get("turn").is_none()
            && d["turns"].as_array().is_some_and(|all| all.len() == 1)
            && d["turns"][0]["published"] == true
    })
    .await;
    running.stop().await.unwrap();
    assert_eq!(*trees.lock().unwrap(), (None, None));
    assert_eq!(w.roles.runs().len(), 1);
    let asks = asks.borrow().clone();
    let [probe1, free12, probe2, free13, probe3] = asks.as_slice() else {
        panic!("{asks:?}");
    };
    for probe in [probe1, probe2, probe3] {
        assert_eq!(
            (&probe["key"], &probe["user"]["seat"]),
            (&json!(key), &seat12)
        );
        assert!(probe["user"]["turn"].as_str().unwrap().contains("-nobody-"));
    }
    assert_eq!(*free12, json!({"key":key,"user":dead12}));
    assert_eq!(*free13, json!({"key":key,"user":dead13}));
}

/// The place in EVT at which the task's issue was opened again.
const LIFE: u64 = 118204;

/// The bind that starts the worker's next life.
fn again(mut body: Value) -> Value {
    body["again"] = json!(true);
    body["life"] = json!(LIFE);
    body
}

impl W {
    /// The implementor's first life: one turn under `bind`, then the closure
    /// `id` of its task, and its clearing.
    async fn live_and_clear(&self, bind: Value, id: &str) -> Value {
        assert_eq!(self.ask(bind).await["state"], "done");
        self.h.ack(&self.assign(&format!("{id}-work")).await).await;
        self.roles.answers(quiet());
        let closed = json!({"text":"Closed"});
        let place = self.note("impl", id, "note.closed", closed).await;
        let doc = self.until(DOC, |d| d.get("cleared_by").is_some()).await;
        self.h.ack(&place).await;
        doc
    }
}

/// The issue is closed and opened again (hgl-ai#3785). `restart`: the bridge
/// stops between the bind's write and the first turn under it.
async fn opened_again(restart: bool) {
    let mut w = W::new().await;
    let mut running = w.start().await;
    w.live_and_clear(here("impl", 1), "closed").await;
    w.beats(11).await;
    let old = w.until(DOC, |d| d["cleared_by"]["drained"] == true).await;
    // A bind of the old life that comes late.
    let late = w.ask(here("impl", 2)).await;
    assert_eq!(late["state"], "refused");
    assert_eq!(late["reason"], "the worker's task is over");
    let writes = |w: &W| w.h.p.hub.writes().iter().filter(|x| x.name == DOC).count();
    let before = writes(&w);
    for _ in 0..2 {
        let reply = w.ask(again(here("impl", 2))).await;
        assert_eq!(reply["state"], "done", "{reply}");
    }
    assert_eq!(writes(&w), before + 1);
    let doc = w.h.doc(DOC).await;
    for key in ["cleared", "cleared_by", "ended", "closing", "handoff"] {
        assert!(doc.get(key).is_none(), "{key}");
    }
    assert_eq!(doc["turns"], old["turns"]);
    assert_eq!(doc["bindings"][0], old["bindings"][0]);
    if restart {
        running.stop().await.unwrap();
        running = w.start().await;
    }

    w.roles.answers(wrote(H2));
    let first = w.assign("again").await;
    w.h.ack(&first).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    let request = &runs[2];
    assert_eq!(request["binding"]["number"], 2);
    assert_eq!(request["binding"]["level"], "task-only");
    // Tree makes the task's place again only for its new life.
    assert_eq!(request["life"], LIFE);
    assert!(runs[..2].iter().all(|r| r.get("life").is_none()));
    assert!(request["thread"].is_object());
    assert!(request["binding"].get("session").is_none());
    for key in ["handoff", "history", "owed"] {
        assert!(request.get(key).is_none(), "{key}");
    }
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 3);
    assert_eq!(doc["turns"][2]["body"]["binding"], 2);
    // Each life states its binding and its clearing, once.
    let doc = w
        .live_and_clear(again(here("impl", 2)), "closed-again")
        .await;
    assert_eq!(doc["bindings"][1]["released"], true);
    assert_eq!(doc["bindings"][1]["life"], LIFE);
    // The closing turn takes the place too.
    assert_eq!(w.roles.runs().last().unwrap()["life"], LIFE);
    let numbers = |state: &str| -> Vec<_> {
        let of = |s: Value| s["binding"]["number"].clone();
        w.seats(state).into_iter().map(of).collect()
    };
    assert_eq!(numbers("bound"), [1, 2]);
    assert_eq!(numbers("released"), [1, 2]);
    assert_eq!(w.seats("cleared").len(), 2);
    running.stop().await.unwrap();
    w.check();
}

/// The issue is closed and opened again: a control seat's topic has a part in the
/// new life once the implementor is bound in it (hgl-ai#4612). `had`: it had a topic
/// in the first life, which was cleared.
async fn topic_opened_again(had: bool) {
    let mut w = W::new().await;
    let running = w.start().await;
    w.live_and_clear(here("impl", 1), "closed").await;
    let coordinator = w.h.p.connect("coordinator");
    let close = async |id: &str| {
        let note = Draft::new("note.closed", json!({"text":"Closed"}));
        let note = note.id(id).about(demo());
        let place = coordinator.send_note("desk", note).await.unwrap().place;
        w.h.ack(&place).await;
        w.until(TOPIC, |d| d.get("cleared_by").is_some()).await
    };
    let end = async |id: &str| {
        let note = w.h.doc(&format!("doc.bridge.note.{id}")).await;
        note["end"]["kind"].clone()
    };
    if had {
        w.h.ack(&w.h.send_task("open").await).await;
        assert!(w.roles.runs().last().unwrap().get("life").is_none());
        close("desk-closed").await;
        // Until the implementor is bound again, nothing says that the task goes on.
        w.h.ack(&w.h.send_task("early").await).await;
        assert_eq!(end("early").await, "drop");
    }
    let ran = w.roles.runs().len();
    let reply = w.ask(again(here("impl", 2))).await;
    assert_eq!(reply["state"], "done", "{reply}");

    let sign = Draft::new("note.signoff", json!({"text":"Sign-off asked."}));
    let of = kit::About {
        pr: Some(40),
        head: Some(H1.into()),
        ..demo()
    };
    let sign = coordinator
        .send_note("desk", sign.id("sign").about(of))
        .await;
    w.h.ack(&sign.unwrap().place).await;
    assert_eq!(end("sign").await, "turn");
    let number = if had { 2 } else { 1 };
    let runs = w.roles.runs();
    assert_eq!(runs.len(), ran + 1);
    let request = &runs[ran];
    assert_eq!(request["life"], LIFE);
    assert_eq!(request["binding"]["number"], number);
    assert_eq!(request["topic"]["seat"]["issue"], 12);
    assert!(request["thread"].is_object());
    for key in ["history", "owed"] {
        assert!(request.get(key).is_none(), "{key}");
    }
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["life"], LIFE);
    assert!(doc.get("cleared").is_none() && doc.get("ended").is_none());
    // The next note goes on in the same life.
    w.h.ack(&w.h.send_task("more").await).await;
    let runs = w.roles.runs();
    assert_eq!(runs[ran + 1]["life"], LIFE);
    assert_eq!(runs[ran + 1]["binding"]["number"], number);

    // Its closure ends that life too, and no later note of it opens another.
    close("desk-closed-again").await;
    w.h.ack(&w.h.send_task("late").await).await;
    assert_eq!(end("late").await, "drop");
    assert_eq!(w.roles.runs().len(), ran + 2);
    let cleared = w.seats("cleared");
    let topics = cleared.iter().filter(|s| s["seat"]["kind"] == "topic");
    assert_eq!(topics.count(), number);
    running.stop().await.unwrap();
    w.check();
}

/// The worker's reply turn is admitted and cut short, so it leaves no handoff:
/// the bridge is restarted, or another host's bind takes the turn.
async fn cut_after_a_reply(over: bool) {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, wrote(H1));
    w.roles.answers(quiet());
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.until(DOC, |d| d.get("turn").is_none() && d["handoff"].is_object())
        .await;
    let row = json!({"kind":"build","id":"ask-a","ref":"20261217-000000-aaaaaa","head":H1,
        "purpose":"iterate","task":{"repo":"demo","issue":12},"expected":"build"});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let mut record = bridge.doc_get(HANDOFF).await.unwrap().unwrap();
    record.value["role"]["asked"] = json!(["ask-a"]);
    let revision = bridge
        .doc_update(HANDOFF, record.value.clone(), record.revision)
        .await
        .unwrap();
    let mut seat = bridge.doc_get(DOC).await.unwrap().unwrap();
    seat.value["asks"] = json!([row]);
    seat.value["handoff"]["revision"] = json!(revision.0);
    bridge
        .doc_update(DOC, seat.value, seat.revision)
        .await
        .unwrap();
    let body = builder_wrote(&w.h.p, &json!(worker("impl")), "ask-a", &row, "pass").await;
    w.roles.hold(2);
    let note = Draft::new("note.build", body)
        .id("built")
        .about(kit::About {
            ask: Some("ask-a".into()),
            ..demo()
        });
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    builder.send_note_to(&worker("impl"), note).await.unwrap();
    w.until(DOC, |d| d["asks"] == json!([]) && d.get("turn").is_some())
        .await;
    running.stop().await.unwrap();
    std::fs::remove_file(w.roles.0.join("hold.2")).unwrap();
    let mut other = None;
    let running = if over {
        let (second, roles) = w.second().await;
        roles.answers(quiet());
        other = Some(roles);
        let mut over = there("impl", 2);
        over["over"] = json!(true);
        let reply = w.ask(over).await;
        assert_eq!(reply["state"], "done", "{reply}");
        second
    } else {
        w.start().await
    };
    let doc = w.until(DOC, |d| d.get("turn").is_none()).await;
    // Nothing is written there. The next turn is told that the ask is over.
    assert_eq!(doc["handoff"]["revision"], revision.0);
    let live = bridge.doc_get(HANDOFF).await.unwrap().unwrap();
    assert_eq!(live.revision, revision);
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    let runs = other.as_ref().unwrap_or(&w.roles).runs();
    let run = runs.last().unwrap();
    assert_eq!(run["notes"][0]["note"]["env"]["id"], "next");
    let told = &run["handoff"]["record"];
    assert_eq!(told["role"]["asked"], json!([]), "{over} {told}");
    // The rest of the record stays.
    assert_eq!(told["role"]["head"], record.value["role"]["head"]);
    assert_eq!(told.get("model"), record.value.get("model"));
    running.stop().await.unwrap();
    w.check();
}

/// What `roles` gives for a writer's turn that ran a model and asks for its
/// Ready build: its usage first, then the build (units/roles/src/turn.rs).
fn with_usage(head: &str) -> Value {
    let mut result = wrote(head);
    let usage = json!({"kind":"evt.roles.run","about":{"repo":"demo","issue":12},"body":{
        "kind":"provider_turn","runtime":"codex","account":"0123456789ab","host":PLAYED_HOST,
        "seat":worker("impl"),"task":{"repo":"demo","issue":12},"binding":1,"provider":"gpt",
        "family":"gpt","model":"model-a","at":"20261219T120000Z","input_tokens":10,
        "output_tokens":5}});
    let ready = json!({"kind":"req.builder.run","body":{"id":"20261219-085000-4c2a19",
        "repo":"demo","issue":12,"head":head,"purpose":"ready","unit":"demo",
        "test":{"release":true}},"about":{"repo":"demo","issue":12,"head":head}});
    result["messages"] = json!([usage, ready]);
    result
}

/// The contracts' running worker, bound to this host, with its note's end.
/// `retained`: a writing start of it is on the hub, which no private field of
/// the document shows (review 12311 item 3).
async fn running_worker(w: &W, retained: bool) -> (Value, Value) {
    let path = contracts().join("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    doc["bindings"][0]["host"] = json!(PLAYED_HOST);
    doc["bindings"][0]["account"] = json!("login");
    doc["bindings"][0]["model"] = json!("model-a");
    doc.as_object_mut().unwrap().remove("handoff");
    // No build is awaited: a wait would hold the recovery (review 12329 item 7).
    doc["asks"] = json!([]);
    let turn = doc["turn"].clone();
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    hub.doc_create(DOC, doc.clone()).await.unwrap();
    let note = format!("doc.bridge.note.{}", turn["notes"][0].as_str().unwrap());
    let end = json!({"kind":"turn","turn":turn["id"],"at":turn["started_at"]});
    let end = json!({"seat":worker("impl"),"note":turn["notes"][0],"end":end});
    hub.doc_create(&note, end).await.unwrap();
    if retained {
        retain(w, &turn, &doc["turns"][0]["body"]["end_head"]).await;
    }
    (turn, doc)
}

/// State a writing start of `turn` at `head`.
async fn retain(w: &W, turn: &Value, head: &Value) {
    let start = json!({"account":"login","binding":turn["binding"],"can_write":true,
        "family":"gpt","host":PLAYED_HOST,"id":turn["id"],"model":"model-a",
        "notes":[{"id":turn["notes"][0]}],"phase":"started","role":"implementor",
        "runtime":"codex","seat":worker("impl"),"start_head":head,
        "started_at":turn["started_at"],"target":{"issue":12,"kind":"tree","repo":"demo"},
        "task":{"issue":12,"repo":"demo"}});
    let id = turn["id"].as_str().unwrap();
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let start = Draft::new("evt.bridge.turn", start).v(2).id(id);
    hub.publish(start).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_running_worker_with_no_start_is_displaced_by_a_remote_bind() {
    remote_displacement(None, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_remote_bind_recovers_effort_without_a_start() {
    remote_displacement(Some("high"), false).await;
}

#[tokio::test(start_paused = true)]
async fn a_remote_bind_preserves_the_displaced_turns_effort() {
    remote_displacement(Some("high"), true).await;
}

async fn remote_displacement(effort: Option<&str>, retained: bool) {
    let mut w = W::new().await;
    let path = contracts().join("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    // Its host is gone. In both cases its note admits the turn.
    let last = doc["bindings"].as_array().unwrap().len() - 1;
    doc["bindings"][last]["host"] = json!("third");
    doc["bindings"][last]["account"] = json!("login");
    doc["bindings"][last]["model"] = json!("model-a");
    if let Some(effort) = effort {
        doc["bindings"][last]["effort"] = json!(effort);
    }
    doc.as_object_mut().unwrap().remove("handoff");
    let number = doc["bindings"][last]["number"].as_u64().unwrap() + 1;
    let turn = doc["turn"].clone();
    assert!(turn.get("start").is_none());
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    hub.doc_create(DOC, doc).await.unwrap();
    let note = format!("doc.bridge.note.{}", turn["notes"][0].as_str().unwrap());
    hub.doc_create(
        &note,
        json!({"seat":worker("impl"),"note":turn["notes"][0],
        "end":{"kind":"turn","turn":turn["id"],"at":turn["started_at"]}}),
    )
    .await
    .unwrap();
    if retained {
        // The original bridge published the start after preparation.
        let start = json!({"id":turn["id"],"phase":"started","host":"third",
            "seat":worker("impl"),"role":"implementor","started_at":turn["started_at"],
            "task":{"repo":"demo","issue":12},"binding":turn["binding"],
            "account":"login","model":"model-a","runtime":"codex","family":"gpt",
            "effort":effort.unwrap(),"can_write":false,"start_head":H1,
            "target":{"kind":"tree","repo":"demo","issue":12},
            "notes":[{"id":turn["notes"][0]}]});
        hub.publish(
            Draft::new("evt.bridge.turn", start)
                .v(3)
                .id(turn["id"].as_str().unwrap()),
        )
        .await
        .unwrap();
    }
    let (second, _theirs) = w.second().await;
    let mut over = there("impl", number);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("turn").is_none());
    let end = doc["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(end["id"], turn["end_id"]);
    assert_eq!(end["body"]["outcome"], "displaced");
    let start = &w.turns("started")[0].body;
    assert_eq!(start["id"], turn["id"]);
    for half in [start, &end["body"]] {
        assert_eq!(half["host"], "third");
        assert_eq!(half["binding"], turn["binding"]);
        assert_eq!(half["can_write"], false);
        assert_eq!(half["effort"].as_str(), effort);
        assert_eq!(half["family"].as_str(), retained.then_some("gpt"));
    }
    assert!(doc["bindings"][last + 1].get("effort").is_none());
    assert!(end.get("owed").is_none());
    second.stop().await.unwrap();
    w.check();
}

async fn bind_after_the_note_write(cut_end: bool) {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    // The worker waits on a build. Its answer is the note that races.
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(DOC).await.unwrap().unwrap();
    let mut asked = live.value.clone();
    asked["asks"] = json!([{"id":"req-0104-7c1e","kind":"build",
        "turn":"20261217T000000Z-gone","task":{"repo":"demo","issue":12}}]);
    bridge.doc_update(DOC, asked, live.revision).await.unwrap();
    let start = w.h.p.hub.gate(&format!("put:{DOC}"));
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        ..demo()
    };
    let note = Draft::new(
        "note.build",
        w.build_of(&worker("impl"), "req-0104-7c1e").await,
    )
    .id("built")
    .about(about);
    let builder = w.h.p.connect("builder");
    let place = builder
        .send_note_to(&worker("impl"), note)
        .await
        .unwrap()
        .place;
    // Held before the start's write, then before the write that settles the
    // answer, after the note's end.
    start.reached().await;
    let settle = w.h.p.hub.gate(&format!("put:{DOC}"));
    start.open();
    settle.reached().await;
    let lost = w.h.doc(DOC).await["turn"].clone();
    assert_eq!(
        w.h.doc("doc.bridge.note.built").await["end"]["turn"],
        lost["id"]
    );
    if cut_end {
        // The bind states the lost turn's start, then fails on the end.
        w.h.p.hub.cut("evt.bridge.turn", 1);
    }
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    settle.open();
    if cut_end {
        // The old host has moved off, and the end is not out: the note waits.
        let moved = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
        assert_ne!(moved["turns"][0]["published"], true);
        assert!(w.turns("ended").is_empty());
        assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack));
        // At a beat the end goes out; then the note is acknowledged.
        w.beats(1).await;
    }
    w.acked_by(&place, 2).await;
    assert_eq!(w.turns("ended").len(), 1);
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["asks"], json!([]), "{doc:#}");
    assert_eq!(doc["turns"][0]["id"], lost["end_id"]);
    assert_eq!(doc["turns"][0]["body"]["outcome"], "displaced");
    assert!(w.roles.runs().is_empty());
    assert!(theirs.runs().is_empty());
    assert!(w.turns("failed").is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn without_the_rules_a_stored_pin_with_a_login_is_not_stated_bound() {
    let w = W::new().await;
    let rules = w.h.p.connect("rules");
    let at = rules.doc_get(RULES).await.unwrap().unwrap().revision;
    rules.doc_delete(RULES, at).await.unwrap();
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let name = "doc.bridge.seat.worker.pin.demo.12";
    let stored = json!({"seat":worker("pin"),"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-pin","request":"r"}]});
    bridge.doc_create(name, stored).await.unwrap();
    let running = w.start().await;
    // The loop answers requests only after it has taken every seat here.
    w.ask(here("review", 1)).await;
    let pin: Vec<_> = messages(&w.h.p.hub, "evt.bridge.seat")
        .into_iter()
        .filter(|e| e.body["seat"]["role"] == "pin")
        .map(|e| e.body["state"].clone())
        .collect();
    assert!(pin.is_empty(), "{pin:?}");
    running.stop().await.unwrap();
}

/// The topic's turn asked for a build of the task, which was accepted.
async fn topic_asks(w: &W) {
    let bridge: std::sync::Arc<dyn hgl_ai_kit::Hub> =
        std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host)));
    let live = bridge.doc_get(TOPIC).await.unwrap().unwrap();
    let mut asked = live.value.clone();
    let turn = asked["turns"][0]["body"]["id"].clone();
    asked["asks"] = json!([{"id":"req-0104-7c1e","kind":"build","turn":turn,
        "task":{"repo":"demo","issue":12}}]);
    bridge
        .doc_update(TOPIC, asked, live.revision)
        .await
        .unwrap();
}

async fn topic_build_wait(after_scan: bool) {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    if !after_scan {
        topic_asks(&w).await;
    }
    w.bind("impl", 1).await;
    let lookup = after_scan.then(|| w.h.p.hub.gate(&format!("get:{THREAD}")));
    let work = w.assign("work").await;
    if let Some(lookup) = lookup {
        // The writer is past the scan, with the tree free, and reads its
        // thread. The ask is written now.
        lookup.reached().await;
        topic_asks(&w).await;
        lookup.open();
    }
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "work" && e.body["state"] == "taken")
        })
        .await;
    w.bind("review", 1).await;
    w.beats(1).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    assert!(!w.h.p.hub.events(&work).contains(&Ev::Ack));
    // The build's note answers the topic; then the writer runs.
    w.roles.answers(wrote(H1));
    let about = kit::About {
        ask: Some("req-0104-7c1e".into()),
        ..demo()
    };
    let built = Draft::new(
        "note.build",
        w.build_of(
            &Seat::Topic {
                name: "desk".into(),
                repo: "demo".into(),
                issue: 12,
            },
            "req-0104-7c1e",
        )
        .await,
    )
    .id("built")
    .about(about);
    let builder = w.h.p.connect("builder");
    let topic = Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let place = builder.send_note_to(&topic, built).await.unwrap().place;
    w.h.ack(&place).await;
    w.h.ack(&work).await;
    // Both ran, the topic's turn and then the writer's. The two can overlap:
    // each run has its own slot, so each request is kept once (review 12329
    // item 13).
    assert_eq!(w.h.doc(TOPIC).await["turns"].as_array().unwrap().len(), 2);
    assert_eq!(w.h.doc(DOC).await["turns"].as_array().unwrap().len(), 1);
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3, "{runs:#?}");
    let ids: std::collections::BTreeSet<_> =
        runs.iter().map(|r| r["turn_id"].to_string()).collect();
    assert_eq!(ids.len(), 3);
    let writer = runs.iter().filter(|r| r["seat"] == json!(worker("impl")));
    assert_eq!(writer.count(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The rules with one control seat, named as its role.
#[cfg(feature = "integration")]
fn control_rules(role: &str) -> Value {
    let mut config = worker_rules();
    config["seat"] = json!([{"name":role,"role":role,"model":"model-a","account":"login"}]);
    config
}

/// The coordinator's request `note-<step>` to the designer's topic, as its
/// `contract_read.rs` writes it.
#[cfg(feature = "integration")]
async fn ask_read(w: &W, step: &str) -> Place {
    let topic = Seat::Topic {
        name: "designer".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let about = kit::About {
        step: Some(step.into()),
        ..pull()
    };
    let note = Draft::new("note.assign", json!({"text":"Read the contract."}));
    let note = note.id(format!("note-{step}")).about(about);
    let hub = w.h.p.connect("coordinator");
    hub.send_note_to(&topic, note).await.unwrap().place
}

/// The pull request that is read.
#[cfg(feature = "integration")]
fn pull() -> kit::About {
    kit::About {
        pr: Some(40),
        head: Some(H1.into()),
        ..demo()
    }
}

#[cfg(feature = "integration")]
async fn two_readers(control: &str, control_first: bool) {
    const REVIEW: &str = "doc.bridge.seat.worker.review.demo.12";
    const STEP: &str = "read-41-7-demo-12";
    let topic = format!("doc.bridge.seat.topic.{control}.demo.12");
    let signs = control == "architect";
    let mut w = W::new().await;
    w.h.change(control_rules(control)).await;
    w.roles.claims();
    w.roles.hold(1);
    let running = w.start().await;
    w.bind("review", 1).await;
    // What each reader's run answers: its verdict on the asked head.
    let about = json!({"repo":"demo","issue":12,"pr":40,"head":H1});
    let read = {
        let mut read = about.clone();
        read["step"] = json!(STEP);
        read["ask"] = json!(format!("note-{STEP}"));
        read
    };
    let verdict = |of_control: bool| {
        let mut body = json!({"repo":"demo","pr":40,"head":H1,"main":H2,
            "verdict":"clean","evidence":"Read whole."});
        let (mut kind, mut of) = ("evt.roles.receipt", &about);
        if of_control && signs {
            kind = "evt.roles.signoff";
            body["kind"] = json!("signoff");
            body["limitations"] = json!("");
        } else if of_control {
            (kind, of) = ("evt.roles.done", &read);
            body = json!({"text":"The contract is right."});
        }
        json!({"outcome":"clean","messages":[{"kind":kind,"about":of,"body":body}],
            "run":{"session":format!("model-a-[{kind}]"),"result_ok":true}})
    };
    w.roles.answer(1, verdict(control_first));
    w.roles.answer(2, verdict(!control_first));
    let asked = if signs {
        "sign".to_owned()
    } else {
        format!("note-{STEP}")
    };
    let ask = async |of_control: bool| {
        let hub = w.h.p.connect("coordinator");
        if of_control && signs {
            let note = Draft::new("note.signoff", json!({"text":"Sign-off asked."}));
            let note = note.id("sign").about(pull());
            hub.send_note("architect", note).await.unwrap().place
        } else if of_control {
            ask_read(&w, STEP).await
        } else {
            let body = json!({"text":"Review asked.","review":{"round":1}});
            let note = Draft::new("note.review", body).id("look").about(pull());
            let to = worker("review");
            hub.send_note_to(&to, note).await.unwrap().place
        }
    };
    let (first, second, waits) = if control_first {
        (topic.as_str(), REVIEW, "look")
    } else {
        (REVIEW, topic.as_str(), asked.as_str())
    };
    let one = ask(control_first).await;
    // Prepared, so it has the tree.
    let doc = w.until(first, |d| d["turn"]["prepared"].is_object()).await;
    let two = ask(!control_first).await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == waits && e.body["state"] == "taken")
        })
        .await;
    w.beats(2).await;
    // It is kept, unspent, for as long as the first has the tree.
    assert_eq!(w.roles.runs().len(), 1);
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let note = hub.doc_get(&format!("doc.bridge.note.{waits}")).await;
    assert!(note.unwrap().is_none_or(|n| n.value.get("end").is_none()));
    assert!(!w.h.p.hub.events(&two).contains(&Ev::Ack));
    w.end_turn(&doc["turn"]["id"]).await;
    // The end of the first starts it, with no other note and no beat.
    w.h.ack(&one).await;
    w.h.ack(&two).await;
    assert_eq!(w.roles.runs().len(), 2);
    for name in [first, second] {
        let turns = w.h.doc(name).await["turns"].clone();
        assert_eq!(turns.as_array().unwrap().len(), 1, "{turns:#}");
    }
    let mut kinds = vec!["evt.roles.receipt"];
    kinds.extend(signs.then_some("evt.roles.signoff"));
    for kind in kinds {
        let given = messages(&w.h.p.hub, kind);
        assert_eq!(given.len(), 1, "{kind}");
        assert_eq!(given[0].body["head"], H1);
        assert_eq!(given[0].body["verdict"], "clean");
    }
    let done = messages(&w.h.p.hub, "evt.roles.done");
    assert_eq!(done.len(), usize::from(!signs));
    for done in done {
        assert_eq!(json!(done.env.about), read);
    }
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn review_effort_stays_with_its_binding_and_turn_across_handover() {
    const REVIEW: &str = "doc.bridge.seat.worker.review.demo.12";
    let mut w = W::new().await;
    let mut rules = worker_rules();
    let offers = rules["mix"][1]["models"].as_array_mut().unwrap();
    offers[0]["effort"] = json!("high");
    offers.push(json!({"model":"model-a","accounts":["login"],"effort":"xhigh"}));
    w.h.change(rules.clone()).await;

    let running = w.start().await;
    let mut high = here("review", 1);
    high["effort"] = json!("high");
    assert_eq!(w.ask(high.clone()).await["state"], "done");
    assert_eq!(w.h.doc(REVIEW).await["bindings"][0]["effort"], "high");
    let mut changed = high.clone();
    changed["effort"] = json!("xhigh");
    assert_eq!(w.ask(changed).await["state"], "refused");
    assert_eq!(w.ask(here("review", 1)).await["state"], "refused");
    running.stop().await.unwrap();

    // The saved binding stands when its offer disappears before a restart.
    rules["mix"][1]["models"].as_array_mut().unwrap().remove(0);
    w.h.change(rules).await;
    let running = w.start().await;
    assert_eq!(w.ask(high).await["state"], "done");
    w.roles.answer(1, quiet());
    let note = Draft::new(
        "note.review",
        json!({"text":"Review asked.","review":{"round":1}}),
    )
    .id("look-with-effort")
    .about(kit::About {
        pr: Some(40),
        head: Some(H1.into()),
        ..demo()
    });
    let coordinator = w.h.p.connect("coordinator");
    let place = coordinator
        .send_note_to(&worker("review"), note)
        .await
        .unwrap()
        .place;
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs()[0]["binding"]["effort"], "high");
    assert_eq!(w.turns("started")[0].body["effort"], "high");
    assert_eq!(w.turns("ended")[0].body["effort"], "high");

    let (second, _) = w.second().await;
    let omitted = there("review", 2);
    assert_eq!(w.ask(omitted.clone()).await["state"], "done");
    assert_eq!(w.ask(omitted.clone()).await["state"], "done");
    let mut added = omitted;
    added["effort"] = json!("high");
    assert_eq!(w.ask(added).await["state"], "refused");
    let doc = w.h.doc(REVIEW).await;
    assert_eq!(doc["bindings"].as_array().unwrap().len(), 2);
    assert_eq!(doc["bindings"][0]["effort"], "high");
    assert!(doc["bindings"][1].get("effort").is_none());
    assert_eq!(doc["turns"][0]["body"]["effort"], "high");
    w.h.until(|hub| {
        messages(hub, "evt.bridge.seat")
            .iter()
            .any(|e| e.body["state"] == "bound" && e.body["binding"]["number"] == 2)
    })
    .await;
    let bound = w.seats("bound");
    let event = |number: u64| {
        bound
            .iter()
            .find(|b| b["binding"]["number"] == number)
            .unwrap()
    };
    assert_eq!(event(1)["effort"], "high");
    assert!(event(2).get("effort").is_none());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_bound_statement_lost_before_a_bind_to_another_host_is_made_there() {
    lost_bound_statement(false).await;
}

/// The rules drop the first binding's account before the move: the
/// statement accepted at bind time is still made (review 12311 item 8).
#[tokio::test(start_paused = true)]
async fn a_bound_statement_lost_before_its_account_goes_is_still_made() {
    lost_bound_statement(true).await;
}

async fn lost_bound_statement(account_goes: bool) {
    let mut w = W::new().await;
    let mut rules = worker_rules();
    rules["seat"] = json!([]);
    w.h.change(rules.clone()).await;
    let running = w.start().await;
    let (second, _theirs) = w.second().await;
    w.h.p.hub.cut("evt.bridge.seat", 0);
    assert_eq!(w.ask(here("impl", 1)).await["state"], "done");
    assert!(w.seats("bound").is_empty());
    if account_goes {
        rules["accounts"].as_object_mut().unwrap().remove("login");
        for mix in rules["mix"].as_array_mut().unwrap() {
            mix["models"] = json!([{"model":"model-b","accounts":["other"]}]);
        }
        w.h.change(rules).await;
    }
    // The worker moves before this host tries again: the other states both.
    assert_eq!(w.ask(there("impl", 2)).await["state"], "done");
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .filter(|e| e.body["state"] == "bound")
                .count()
                == 2
        })
        .await;
    let bound: Vec<_> = w
        .seats("bound")
        .iter()
        .map(|b| (b["binding"]["number"].clone(), b["host"].clone()))
        .collect();
    assert_eq!(
        bound,
        [(json!(1), json!(PLAYED_HOST)), (json!(2), json!("second"))]
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

/// The seat lists a topic whose first tracking read fails: it has no loop
/// here, only its seat's record (review 12329 round 2, item 1).
async fn untracked_topic(after_scan: bool) {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    running.stop().await.unwrap();
    // The tracking read finds another seat's document and fails.
    w.amend(PLAYED_HOST, TOPIC, |d| d["seat"]["issue"] = json!(13))
        .await;
    let asks = |d: &mut Value| d["asks"] = json!([build(ASK)]);
    if !after_scan {
        w.amend(PLAYED_HOST, TOPIC, asks).await;
    }
    let running = w.start().await;
    w.bind("impl", 1).await;
    let lookup = after_scan.then(|| w.h.p.hub.gate(&format!("get:{THREAD}")));
    let work = w.assign("work").await;
    if let Some(lookup) = lookup {
        lookup.reached().await;
        w.amend(PLAYED_HOST, TOPIC, asks).await;
        lookup.open();
    }
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.note")
                .iter()
                .any(|e| e.body["note"] == "work" && e.body["state"] == "taken")
        })
        .await;
    w.beats(2).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    // Once it can be read, its answer comes, and then the writer runs.
    w.roles.answers(wrote(H1));
    w.amend(PLAYED_HOST, TOPIC, |d| d["seat"]["issue"] = json!(12))
        .await;
    w.beats(1).await;
    let topic = Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let place = w.built(&topic, "built", ASK).await;
    w.h.ack(&place).await;
    w.h.ack(&work).await;
    assert_eq!(w.roles.runs().len(), 3);
    running.stop().await.unwrap();
    w.check();
}

async fn wait_without_a_task(example: &str, closes: bool) {
    let mut w = W::new().await;
    let path = format!("bridge/doc.bridge.seat.v2.examples/ok/{example}.json");
    let mut doc: Value =
        serde_json::from_slice(&std::fs::read(contracts().join(path)).unwrap()).unwrap();
    doc["bindings"][0]["host"] = json!(PLAYED_HOST);
    doc["bindings"][0]["account"] = json!("login");
    doc["bindings"][0]["model"] = json!("model-a");
    doc.as_object_mut().unwrap().remove("handoff");
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    for turn in doc["turns"].as_array_mut().unwrap() {
        turn["body"]["host"] = json!(PLAYED_HOST);
        if turn["owed"].is_object() {
            turn["body"]["owed_host"] = json!(PLAYED_HOST);
            turn["owed"]["host"] = json!(PLAYED_HOST);
        }
        let end = Draft::new("evt.bridge.turn", turn["body"].clone()).v(2);
        hub.publish(end.id(turn["id"].as_str().unwrap()))
            .await
            .unwrap();
    }
    if let Some(turn) = doc.get("turn") {
        retain(&w, turn, &doc["turns"][0]["body"]["end_head"]).await;
        hub.doc_create(
            &format!("doc.bridge.note.{}", turn["notes"][0].as_str().unwrap()),
            json!({"seat":worker("impl"),"note":turn["notes"][0],
                "end":{"kind":"turn","turn":turn["id"],"at":turn["started_at"]}}),
        )
        .await
        .unwrap();
    }
    assert_eq!(doc["asks"][0]["id"], ASK);
    assert!(doc["asks"][0].get("task").is_none());
    // The round end pays the head that was committed, where one was.
    let owing = doc["turns"].as_array().unwrap().iter().rev();
    let committed = owing
        .filter(|t| t["owed"].is_object())
        .find_map(|t| {
            t["owed"]["committed"]
                .as_str()
                .or(t["body"]["end_head"].as_str())
        })
        .unwrap_or(H1)
        .to_owned();
    hub.doc_create(DOC, doc).await.unwrap();
    w.roles.answer(1, alone(&committed));
    w.roles
        .answers(json!({"outcome":"clean","messages":[],"place_removed":true}));
    let running = w.start().await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.seat")
                .iter()
                .any(|e| e.body["seat"] == json!(worker("impl")) && e.body["state"] == "waiting")
        })
        .await;
    w.beats(1).await;
    assert!(w.roles.runs().is_empty(), "{example}");
    if closes {
        let landed = w
            .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
            .await;
        w.h.ack(&landed).await;
        w.until(DOC, |d| d.get("cleared_by").is_some()).await;
        assert_eq!(notes_of(&w.roles.runs()), [Value::Null, json!("landed")]);
    } else {
        let body = json!({"wait":{"seat":worker("impl"),"task":{"repo":"demo","issue":12},
            "ask":ASK},"decision":{"action":"end"},"reason":"cancel"});
        let id = w.h.p.ask("bridge", "run", body).unwrap();
        w.h.p.hub.until(|_| w.h.p.reply(&id).is_some()).await;
        assert_eq!(w.h.p.reply(&id).unwrap().body["state"], "done", "{example}");
    }
    let doc = w
        .until(DOC, |d| {
            d["turns"][1]["owed"]["done"]["published"] == true && d["turns"][2]["published"] == true
        })
        .await;
    assert_eq!(doc["asks"], json!([]), "{example}");
    assert!(w.roles.runs()[0].get("notes").is_none());
    assert!(w.push_waits().is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// Hold the write that saves the first turn's preparation: the second write
/// of the document after its note is sent.
async fn hold_the_save(w: &W, point: &str, note: &str) -> hgl_ai_kit::hub::memory::Gate {
    let begins = w.h.p.hub.gate(&format!("{point}:{DOC}"));
    let saves = w.h.p.hub.gate(&format!("{point}:{DOC}"));
    w.assign(note).await;
    begins.reached().await;
    begins.open();
    saves.reached().await;
    saves
}

/// A worker's unpublished end and round-end-done that an earlier bridge already published
/// as v2 are not published a second time as v3 after a restart.
#[tokio::test(start_paused = true)]
async fn a_workers_v2_end_and_round_end_done_are_not_published_again_as_v3() {
    for prior in [None, Some(2), Some(3)] {
        let mut w = W::new().await;
        let hub = w.h.p.connect(&w.h.p.identity("bridge"));
        let id = format!("20261219T120000Z-{PLAYED_HOST}-impl-demo-12-1-1");
        let seat = json!(worker("impl"));
        let task = json!({"repo":"demo","issue":12});
        let end = json!({"phase":"failed","id":id,"host":PLAYED_HOST,"seat":seat,
            "role":"implementor","task":task,"binding":1,"family":"gpt","model":"model-a",
            "runtime":"codex","account":"login","can_write":true,"start_head":H0,"end_head":H1,
            "forge_has":false,"owed_host":PLAYED_HOST,"notes":[{"id":"work"}],
            "started_at":"20261219T120000Z","ended_at":"20261219T120100Z","duration_ms":60000,
            "outcome":"failed","ending":{"kind":"crashed","why":"push refused"}});
        let done = json!({"phase":"round-end-done","id":id,"host":PLAYED_HOST,"seat":seat,
            "task":task,"binding":1,"family":"gpt","end_head":H1,"forge_has":true,
            "from_turn":"evt-end"});
        let doc = json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
                "level":"task-only","proven":true,"step":"seeded"}],
            "turns":[{"id":"evt-end","body":end,"model_ran":true,"published":false,
                "owed":{"host":PLAYED_HOST,"committed":H1,
                    "done":{"id":"evt-done","body":done,"published":false}}}]});
        hub.doc_create(DOC, doc).await.unwrap();
        if let Some(v) = prior {
            for (event_id, body) in [("evt-end", &end), ("evt-done", &done)] {
                let draft = Draft::new("evt.bridge.turn", body.clone())
                    .v(v)
                    .id(event_id);
                hub.publish(draft).await.unwrap();
            }
        }
        let running = w.start().await;
        let published = |d: &Value| {
            let t = &d["turns"][0];
            t["published"] == true && t["owed"]["done"]["published"] == true
        };
        w.until(DOC, published).await;
        running.stop().await.unwrap();

        let running = w.start().await;
        w.beats(1).await;
        let events = w.h.events("evt.bridge.turn");
        assert_eq!(events.len(), 2, "{prior:?}");
        for event in &events {
            assert_eq!(event.env.v, prior.unwrap_or(3), "{prior:?}");
        }
        running.stop().await.unwrap();
        w.check();
    }
}
