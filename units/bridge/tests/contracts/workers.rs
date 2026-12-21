//! Workers bound to a task and the topics of a control seat, on the memory
//! hub. A shell script stands in for `roles` and for a seat adaptor.
use super::*;
use hgl_ai_kit::hub::{Answer, Seat};

const DOC: &str = "doc.bridge.seat.worker.impl.demo.12";
const HANDOFF: &str = "doc.bridge.handoff.worker.impl.demo.12";
const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";

/// Keeps each request, and answers run N from `answer.N`, else from `answer`.
/// With `hold.N` it first waits for a decision on its stdin.
const SCRIPT: &str = r#"#!/bin/sh
cd "DIR" || exit 1
file=$3
{ echo; cat "$file"; echo; } >> runs
n=$(grep -c '}$' runs)
turn=$(sed 's/.*"turn_id":"\([^"]*\)".*/\1/' "$file")
owed=$(sed 's/.*"owed":{[^}]*"turn":"\([^"]*\)".*/\1/' "$file")
if [ -f "hold.$n" ]; then read -r line || exit 1; fi
from=answer
if [ -f "answer.$n" ]; then from="answer.$n"; fi
sed "s/TURN_ID/$turn/g; s/OWED_ID/$owed/g" "$from"
"#;

struct Script(PathBuf);

impl Script {
    fn new(dir: PathBuf, answer: Value) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&dir).unwrap();
        let text = SCRIPT.replace("DIR", dir.to_str().unwrap());
        std::fs::write(dir.join("program"), text).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.join("program"), mode).unwrap();
        let script = Self(dir);
        script.answers(answer);
        script
    }
    fn program(&self) -> PathBuf {
        self.0.join("program")
    }
    fn answers(&self, answer: Value) {
        std::fs::write(self.0.join("answer"), format!("{answer}\n")).unwrap();
    }
    fn answer(&self, run: usize, answer: Value) {
        std::fs::write(self.0.join(format!("answer.{run}")), format!("{answer}\n")).unwrap();
    }
    fn hold(&self, run: usize) {
        std::fs::write(self.0.join(format!("hold.{run}")), "").unwrap();
    }
    fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.0.join("runs"))
            .unwrap_or_default()
            .lines()
            // A stopped bridge can cut the line of a run short.
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

/// A writer's turn that commits `head`, which the forge takes.
fn wrote(head: &str) -> Value {
    json!({"outcome":"clean","messages":[],
        "handoff":{"model":{"turn":"TURN_ID","done":"written"},
            "role":{"turn":"TURN_ID","head":head,"commits":[head],"asked":[]}},
        "round_end":{"head":head,"branch":"task","pushed":true,"commits":[head]},
        "run":{"session":"model-a-[impl-demo#12]","result_ok":true}})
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
        "run":{"session":"model-a-[impl-demo#12]","result_ok":true}}),
    )
}

/// The owed round end, as a run alone or a note's turn states it.
fn paid(head: &str, pushed: bool) -> Value {
    let mut end = json!({"turn":"OWED_ID","head":head,"pushed":pushed,"commits":[head]});
    if !pushed {
        end["refusal"] = json!("hook declined again");
    }
    end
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

fn worker_rules() -> Value {
    let mut rules = rules(json!([]));
    rules["accounts"]["other"] = json!({"host":"second","user":"user","runtime":"claude"});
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
        let thread = json!({"repo":"demo","issue":12,"parts":2,
            "issue_text":{"title":"Fix drain","author":"owner"},"comments":[]});
        let comment = json!({"id":7,"author":"owner","body":"Keep the flag."});
        let state = h.p.connect(&h.p.identity("state"));
        for (key, value) in [
            ("doc.state.thread.demo.12", thread),
            (
                "doc.state.thread.demo.12.2",
                json!({"repo":"demo","issue":12,"part":2,"comments":[comment]}),
            ),
        ] {
            state.doc_create(key, value).await.unwrap();
        }
        let roles = Script::new(h.opts.data_dir.join("roles"), wrote(H1));
        let adaptor = Script::new(h.opts.data_dir.join("adaptor"), json!({"forgotten":true}));
        h.opts.roles = roles.program();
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
        Bridge::start(std::sync::Arc::new(hub), opts, self.h.p.clock.now())
            .await
            .unwrap()
    }

    /// The bridge of the other host, with a `roles` of its own.
    async fn second(&self) -> (Running, Script) {
        let mut opts = self.h.opts.clone();
        opts.host = "second".into();
        opts.data_dir.push("second");
        let roles = Script::new(opts.data_dir.join("roles"), wrote(H2));
        opts.roles = roles.program();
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

    /// Wait for the newest write of a document that `ready` takes.
    async fn until(&self, name: &str, ready: impl Fn(&Value) -> bool) -> Value {
        self.h
            .p
            .hub
            .until(|hub| {
                hub.writes()
                    .iter()
                    .rev()
                    .find(|w| w.name == name)
                    .is_some_and(|w| ready(&w.value))
            })
            .await;
        self.h.doc(name).await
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
        assert!(self.h.p.hub.refused_reads().is_empty());
    }
}

fn here(role: &str, number: u64) -> Value {
    json!({"worker":worker(role),"number":number,"account":"login","model":"model-a",
        "host":PLAYED_HOST,"step":format!("dec-{role}-{number}")})
}

fn there(role: &str, number: u64) -> Value {
    json!({"worker":worker(role),"number":number,"account":"other","model":"model-b",
        "host":"second","step":format!("dec-{role}-{number}")})
}

#[tokio::test(start_paused = true)]
async fn a_bind_writes_only_the_next_number_and_a_login_that_fits() {
    let mut w = W::new().await;
    let running = w.start().await;
    let refused = |reply: Value, why: &str| {
        assert_eq!(reply["state"], "refused");
        let reason = reply["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
    };
    refused(w.ask(here("impl", 2)).await, "next binding is 1");
    let with = |key: &str, value: Value| {
        let mut body = here("impl", 1);
        body[key] = value;
        body
    };
    refused(w.ask(with("account", json!("other"))).await, "not on");
    refused(w.ask(with("model", json!("model-x"))).await, "no family");
    refused(w.ask(with("model", json!("model-b"))).await, "the mix");
    let mut login = here("impl", 1);
    login.as_object_mut().unwrap().remove("account");
    refused(w.ask(login).await, "invalid bind");
    let control = with("worker", json!({"kind":"control","name":"desk"}));
    refused(w.ask(control).await, "invalid bind");
    let pin = json!({"worker":worker("pin"),"number":1,"host":PLAYED_HOST,"step":"dec-pin"});
    let mut with_login = pin.clone();
    with_login["account"] = json!("login");
    with_login["model"] = json!("model-a");
    refused(w.ask(with_login).await, "invalid bind");
    let bound = |hub: &MemoryHub| hub.writes().iter().any(|w| w.name.contains(".worker."));
    assert!(!bound(&w.h.p.hub));

    w.bind("impl", 1).await;
    let doc = w.h.doc(DOC).await;
    let binding = &doc["bindings"][0];
    assert_eq!(binding["account"], "login");
    assert_eq!(binding["model"], "model-a");
    assert_eq!(binding["level"], "task-only");
    assert_eq!(
        binding["level_reason"],
        "first binding: no session before it"
    );
    assert_eq!(binding["proven"], false);
    // Asked again for the step, it writes nothing twice.
    let writes = |w: &W| w.h.p.hub.writes().iter().filter(|x| x.name == DOC).count();
    let before = writes(&w);
    w.bind("impl", 1).await;
    assert_eq!(writes(&w), before);
    // A number made void is never written, and the next bind skips it.
    let void = json!({"worker":worker("impl"),"number":2,"host":PLAYED_HOST,"step":"dec-void",
        "void":true});
    assert_eq!(w.ask(void.clone()).await["state"], "done");
    assert_eq!(w.ask(void).await["state"], "done");
    refused(w.ask(here("impl", 2)).await, "void");
    w.bind("impl", 3).await;
    // The unproven binding is written over, and the document says so.
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["voided"], json!([2]));
    assert_eq!(doc["bindings"][0]["void"], true);

    assert_eq!(w.ask(pin).await["state"], "done");
    let doc = w.h.doc("doc.bridge.seat.worker.pin.demo.12").await;
    let binding = &doc["bindings"][0];
    assert_eq!(binding["proven"], true);
    for key in ["account", "model", "level", "session"] {
        assert!(binding.get(key).is_none(), "{key}");
    }
    let bound = w.seats("bound");
    assert_eq!(bound.len(), 3);
    assert_eq!(bound[0]["binding"]["number"], 1);
    assert_eq!(bound[0]["binding"]["level"], "task-only");
    assert_eq!(bound[0]["family"], "gpt");
    assert_eq!(bound[2]["role"], "pin-updater");
    assert!(bound[2].get("account").is_none() && bound[2].get("family").is_none());
    // Its turn has no login either, and still writes the task's branch.
    let mut pinned = wrote(H1);
    pinned.as_object_mut().unwrap().remove("run");
    pinned["handoff"].as_object_mut().unwrap().remove("model");
    w.roles.answers(pinned);
    let place = w
        .note("pin", "bump", "note.assign", json!({"text":"bump"}))
        .await;
    w.h.ack(&place).await;
    let request = &w.roles.runs()[0];
    assert_eq!(request["role"], "pin-updater");
    assert_eq!(request["binding"]["number"], 1);
    let end = w.turns("ended").pop().unwrap().body;
    assert_eq!(end["family"], Value::Null);
    assert_eq!(end["can_write"], true);
    assert_eq!(end["end_head"], H1);
    for key in ["account", "model"] {
        assert!(request["binding"].get(key).is_none() && end.get(key).is_none());
    }
    assert!(request.get("thread").is_none());
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_workers_turns_run_under_its_binding_and_hand_over_by_record() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.roles.answers(wrote(H2));
    let next = w.assign("next").await;
    w.h.ack(&next).await;

    let runs = w.roles.runs();
    assert_eq!(runs.len(), 2);
    let request = &runs[0];
    assert_eq!(request["seat"], json!(worker("impl")));
    assert_eq!(request["role"], "implementor");
    assert_eq!(
        request["target"],
        json!({"kind":"tree","repo":"demo","issue":12})
    );
    assert_eq!(request["binding"]["number"], 1);
    assert_eq!(request["binding"]["account"], "login");
    assert_eq!(request["binding"]["family"], "gpt");
    // A new session starts from the task's text, whole though it has parts.
    assert_eq!(
        request["thread"]["text"]["comments"][0]["body"],
        "Keep the flag."
    );
    for key in ["history", "handoff", "owed"] {
        assert!(request.get(key).is_none(), "{key}");
    }
    let request = &runs[1];
    assert_eq!(request["binding"]["session"], "model-a-[impl-demo#12]");
    assert!(request.get("thread").is_none() && request.get("history").is_none());
    assert_eq!(request["handoff"]["record"]["role"]["head"], H1);

    let (started, ended) = (w.turns("started"), w.turns("ended"));
    assert_eq!((started.len(), ended.len()), (2, 2));
    assert_eq!(started[1].body["start_head"], H1);
    let (one, two) = (&ended[0].body, &ended[1].body);
    for (key, value) in [
        ("family", json!("gpt")),
        ("binding", json!(1)),
        ("account", json!("login")),
        ("can_write", json!(true)),
        ("end_head", json!(H1)),
        ("forge_has", json!(true)),
        ("task", json!({"repo":"demo","issue":12})),
    ] {
        assert_eq!(one[key], value, "{key}");
    }
    assert_eq!(one["notes"][0]["from"], "coordinator");
    assert_eq!(two["start_head"], H1);
    assert_eq!(two["end_head"], H2);

    let doc = w.h.doc(DOC).await;
    let binding = &doc["bindings"][0];
    assert_eq!(binding["proven"], true);
    assert_eq!(binding["proven_by"], doc["turns"][0]["id"]);
    assert_eq!(doc["handoff"]["turn"], two["id"]);
    // The record is written before the write that ends the turn names it.
    let writes = w.h.p.hub.writes();
    let at =
        |ready: &dyn Fn(&kit::hub::memory::Write) -> bool| writes.iter().position(ready).unwrap();
    let record = at(&|x| x.name == HANDOFF && x.value["role"]["head"] == H2);
    let end = at(&|x| x.name == DOC && x.value["handoff"] == doc["handoff"]);
    assert!(record < end);
    for note in w.h.events("evt.bridge.note") {
        assert_eq!(note.body["kind"], "note.assign");
        assert_eq!(note.body["sender"], "coordinator");
    }
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_start_and_a_bind_cannot_both_be_written() {
    // The bind's write comes between the read and the write of the start.
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let start = w.h.p.hub.gate(&format!("put:{DOC}"));
    let place = w.assign("raced").await;
    start.reached().await;
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    start.open();
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert!(w.roles.runs().is_empty());
    assert_eq!(theirs.runs().len(), 1);
    assert_eq!(doc["turns"].as_array().unwrap().len(), 1);
    assert_eq!(doc["turns"][0]["body"]["binding"], 2);
    assert_eq!(doc["turns"][0]["body"]["host"], "second");
    assert!(!w.h.p.hub.events(&place).is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();

    // The start comes between the read and the write of the bind.
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    let bind = w.h.p.hub.gate(&format!("put:{DOC}"));
    let answer = w.ask(there("impl", 2));
    let race = async {
        bind.reached().await;
        w.assign("raced").await;
        let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
        bind.open();
        doc
    };
    let (reply, doc) = tokio::join!(answer, race);
    assert_eq!(reply["state"], "refused");
    let turn = &doc["turn"]["id"];
    let why = reply["reason"].as_str().unwrap();
    assert!(why.contains(turn.as_str().unwrap()), "{why}");
    w.end_turn(turn).await;
    w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert!(theirs.runs().is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_later_binding_is_proven_by_a_model_result_before_the_first_copy_goes() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][1]["level"], "task-only");
    assert!(doc["bindings"][1]["level_reason"].is_string());
    assert!(doc["bindings"][1].get("session").is_none());

    // No result of the model: the binding stays unproven.
    let mut empty = wrote(H2);
    empty["run"]["result_ok"] = json!(false);
    theirs.answer(1, empty);
    w.assign("unproven").await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert_eq!(doc["bindings"][1]["proven"], false);
    assert!(w.adaptor.runs().is_empty());
    let request = &theirs.runs()[0];
    // The hub still holds the first turn's note, and gives it whole.
    assert_eq!(request["history"].as_array().unwrap().len(), 1);
    assert_eq!(request["history"][0]["env"]["id"], "first");
    assert_eq!(request["handoff"]["record"]["model"]["done"], "written");
    assert!(request["thread"].is_object());
    assert_eq!(request["binding"]["level"], "task-only");

    w.assign("proven").await;
    let doc = w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    assert_eq!(doc["bindings"][1]["proven"], true);
    assert_eq!(doc["bindings"][1]["proven_by"], doc["turns"][2]["id"]);
    assert_eq!(doc["bindings"][1]["released"], false);
    assert_eq!(
        w.adaptor.runs(),
        [json!({"account":"login","binding":{"seat":worker("impl"),"number":1}})]
    );
    let released = w.seats("released");
    assert_eq!(released.len(), 1);
    assert_eq!(
        released[0]["binding"],
        json!({"number":1,"host":PLAYED_HOST})
    );
    // No note of the second binding started a turn on the first host.
    assert_eq!(w.roles.runs().len(), 1);
    for turn in w.turns("started") {
        let host = if turn.body["binding"] == 1 {
            PLAYED_HOST
        } else {
            "second"
        };
        assert_eq!(turn.body["host"], host);
    }
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn an_owed_round_end_runs_alone_and_holds_the_tree() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, _theirs) = w.second().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    w.roles.answer(1, refused(H1));
    w.roles
        .answer(2, failed(json!({"owed_end":paid(H2, false)})));
    w.roles.hold(2);
    w.assign("owing").await;
    let doc = w.until(DOC, |d| d["turn"].get("owed").is_some()).await;
    let end = &doc["turns"][0];
    assert_eq!(end["body"]["forge_has"], false);
    assert_eq!(end["body"]["owed_host"], PLAYED_HOST);
    assert_eq!(end["body"]["end_head"], H1);
    assert_eq!(
        end["owed"],
        json!({"host":PLAYED_HOST,"refusal":"hook declined","committed":H1})
    );
    // Another worker of the task waits for the tree.
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    w.until("doc.bridge.seat.worker.review.demo.12", |d| {
        d.get("turn").is_none()
    })
    .await;
    w.end_turn(&doc["turn"]["id"]).await;
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert_eq!(doc["turns"][0]["owed"]["committed"], H2);
    assert_eq!(doc["turns"][0]["owed"]["refusal"], "hook declined again");
    assert!(doc["turns"][0]["owed"].get("done").is_none());
    let request = &w.roles.runs()[1];
    assert!(request.get("notes").is_none());
    assert_eq!(request["owed"]["turn"], end["id"]);
    assert_eq!(request["owed"]["refusal"], "hook declined");
    let alone = &doc["turns"][1]["body"];
    assert_eq!(alone["notes"], json!([]));
    assert_eq!(alone["family"], Value::Null);
    assert_eq!(alone["can_write"], false);
    assert_eq!(alone["from_turn"], end["id"]);
    for key in ["model", "account", "runtime", "owed_host"] {
        assert!(alone.get(key).is_none(), "{key}");
    }
    // Refused, it is stated by nobody, holds the tree and the host.
    assert!(w.turns("round-end-done").is_empty());
    let reply = w.ask(there("impl", 2)).await;
    let why = reply["reason"].as_str().unwrap();
    assert!(why.contains(PLAYED_HOST), "{why}");
    assert_eq!(w.roles.runs().len(), 2);

    // The next note's turn runs it first. Then the reviewer has the tree.
    let mut both = wrote(H3);
    both["owed_end"] = paid(H2, true);
    w.roles.answer(3, both);
    w.roles.answers(quiet());
    let next = w.assign("next").await;
    w.h.ack(&next).await;
    w.h.ack(&review).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[2]["owed"]["refusal"], "hook declined again");
    assert_eq!(runs[3]["seat"], json!(worker("review")));
    let done = w.turns("round-end-done");
    assert_eq!(done.len(), 1);
    let body = &done[0].body;
    assert_eq!(body["id"], end["body"]["id"]);
    assert_eq!(body["from_turn"], end["id"]);
    assert_eq!(body["end_head"], H2);
    assert_eq!(body["family"], "gpt");
    let doc = w.h.doc(DOC).await;
    let owed = &doc["turns"][0]["owed"];
    assert_eq!(owed["done"]["id"], done[0].env.id);
    assert_eq!(owed["done"]["body"], *body);
    assert_eq!(owed["done"]["published"], true);
    let reply = w.ask(there("impl", 2)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_restart_ends_the_cut_turn_and_runs_its_round_end_first() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.assign("cut").await;
    w.until(DOC, |d| d.get("turn").is_some()).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();
    // The script counts a run once it has the request. Either way the next
    // run is the round end alone.
    for run in [1, 2] {
        w.roles.answer(
            run,
            json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)}),
        );
    }
    let _ = std::fs::remove_file(w.roles.0.join("hold.1"));
    let running = w.start().await;
    let doc = w
        .until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == true)
        .await;
    let cut = &doc["turns"][0]["body"];
    assert_eq!(cut["ending"]["kind"], "restart");
    assert_eq!(cut["notes"][0]["id"], "cut");
    assert_eq!(cut["family"], "gpt");
    assert_eq!(cut["forge_has"], false);
    assert_eq!(cut["owed_host"], PLAYED_HOST);
    assert!(cut.get("end_head").is_none());
    let doc = w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 2);
    let runs = w.roles.runs();
    assert_eq!(runs.last().unwrap()["owed"]["turn"], doc["turns"][0]["id"]);
    assert_eq!(w.turns("round-end-done").len(), 1);
    assert_eq!(w.turns("started").len(), 2);
    assert_eq!(w.turns("failed").len(), 1);
    running.stop().await.unwrap();
    // Another restart states nothing again.
    let mut running = w.start().await;
    w.h.check_loop(&mut running).await;
    assert_eq!(w.h.events("evt.bridge.turn").len(), 5);
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_bind_over_a_silent_host_displaces_its_turn_once() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.assign("lost").await;
    let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
    let turn = doc["turn"].clone();
    let mut over = here("impl", 2);
    over["over"] = json!(true);
    // The bridge that runs the turn answers, so its own turn is not written over.
    assert_eq!(w.ask(over).await["state"], "refused");
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();

    let (second, theirs) = w.second().await;
    assert_eq!(w.ask(there("impl", 2)).await["state"], "refused");
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["bindings"][1]["over"], turn["id"]);
    assert_eq!(doc["bindings"][0]["void"], true);
    let displaced = w.turns("ended");
    assert_eq!(displaced.len(), 1);
    assert_eq!(displaced[0].body["outcome"], "displaced");
    assert_eq!(displaced[0].env.id, turn["end_id"]);
    assert_eq!(displaced[0].env.sender, "bridge.second");
    assert_eq!(displaced[0].body["host"], PLAYED_HOST);

    // The silent bridge comes back. It states no end, and forgets its copy.
    let running = w.start().await;
    w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    let next = w.assign("next").await;
    w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    assert!(!w.h.p.hub.events(&next).is_empty());
    assert_eq!(theirs.runs().len(), 1);
    assert_eq!(w.turns("ended").len(), 2);
    assert!(w.turns("failed").is_empty());
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_worker_is_cleared_after_its_landed_turn() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    assert_eq!(w.h.doc(HANDOFF).await["role"]["head"], H1);
    let mut last = quiet();
    last["messages"] = json!([{"kind":"note.distil","to":{"kind":"control","name":"desk"},
        "body":{"layer":"project","repo":"demo",
            "lines":[{"line":"Drain once.","rests_on":"demo#12"}]}}]);
    w.roles.answers(last);
    let landed = w
        .note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    let doc = w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    w.h.ack(&landed).await;
    assert_eq!(doc["cleared"], true);
    assert_eq!(doc["ended"]["seq"], landed.seq);
    assert_eq!(doc["bindings"][0]["released"], true);
    let last = &doc["turns"][1]["body"];
    assert_eq!(last["family"], Value::Null);
    assert_eq!(last["can_write"], false);
    assert_eq!(last["outcome"], "clean");
    assert_eq!(w.adaptor.runs().len(), 1);
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    assert!(hub.doc_get(HANDOFF).await.unwrap().is_none());
    let cleared = w.seats("cleared");
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0]["pending"], json!([]));
    assert_eq!(w.seats("released").len(), 1);

    // The lines of its record went on to the control seat, naming no task.
    let distil =
        w.h.p
            .hub
            .stored()
            .into_iter()
            .filter_map(|s| s.decode().ok())
            .find(|m| m.env.kind == "note.distil")
            .unwrap();
    assert_eq!(distil.env.from_seat(), Some(worker("impl")));
    assert_eq!(distil.env.role.as_deref(), Some("implementor"));
    assert_eq!(distil.env.account.as_deref(), Some("login"));
    assert_eq!(distil.env.about.as_ref().and_then(|a| a.issue), None);
    w.h.ack(&distil.place).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    assert!(runs[2].get("topic").is_none());

    let late = w.assign("late").await;
    w.h.ack(&late).await;
    let end = &w.h.doc("doc.bridge.note.late").await["end"];
    assert_eq!(end["kind"], "drop");
    let at = end["cleared"]["revision"].as_u64().unwrap();
    let marked = hub
        .doc_get_at(DOC, kit::Revision(at))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marked.value["cleared"], true);
    let dropped = w.h.events("evt.bridge.note").pop().unwrap();
    assert_eq!(dropped.body["note"], "late");
    assert_eq!(dropped.body["end"], "drop");
    assert_eq!(dropped.body["kind"], "note.assign");
    let reply = w.ask(here("impl", 2)).await;
    assert_eq!(reply["state"], "refused");
    assert_eq!(w.roles.runs().len(), 3);
    running.stop().await.unwrap();

    // A restarted bridge drops the later notes too.
    let running = w.start().await;
    let later = w.assign("later").await;
    w.h.ack(&later).await;
    assert_eq!(w.roles.runs().len(), 3);
    assert_eq!(w.seats("cleared").len(), 1);
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_clearing_names_the_copy_that_another_host_still_has() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (second, theirs) = w.second().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    // The first host is down from here on.
    running.stop().await.unwrap();
    assert_eq!(w.ask(there("impl", 2)).await["state"], "done");
    theirs.answers(quiet());
    w.note("impl", "closed", "note.closed", json!({"text":"Closed"}))
        .await;
    w.until(DOC, |d| d.get("cleared_by").is_some()).await;
    let cleared = w.seats("cleared");
    assert_eq!(
        cleared[0]["pending"],
        json!([{"number":1,"host":PLAYED_HOST}])
    );
    assert!(w.seats("released").iter().all(|r| r["host"] == "second"));
    // It forgets its copy when it is back, and says so.
    let running = w.start().await;
    w.until(DOC, |d| d["bindings"][0]["released"] == true).await;
    assert!(
        w.seats("released")
            .iter()
            .any(|r| r["binding"] == json!({"number":1,"host":PLAYED_HOST}))
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_workers_ask_carries_its_parts_and_its_answer_comes_back_to_it() {
    use futures::StreamExt;
    let mut w = W::new().await;
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let mut requests = builder.requests("builder").await.unwrap();
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.bind("review", 1).await;
    let mut asks = wrote(H1);
    asks["messages"] = json!([{"kind":"req.builder.run","body":{"id":"20261219-085000-4c2a19",
        "repo":"demo","issue":12,"head":H1,"purpose":"ready","unit":"demo",
        "test":{"release":true}}}]);
    w.roles.answer(1, asks);
    w.assign("asks").await;
    let lost = requests.next().await.unwrap().unwrap();
    let sent = lost.message.clone().unwrap();
    assert_eq!(sent.env.from_seat(), Some(worker("impl")));
    assert!(sent.env.seat.is_none() && sent.body.get("notify").is_none());
    assert_eq!(sent.env.role.as_deref(), Some("implementor"));
    assert_eq!(sent.env.account.as_deref(), Some("login"));
    assert_eq!(sent.env.model.as_deref(), Some("model-a"));
    let about = sent.env.about.clone().unwrap();
    assert_eq!(about.ask.as_deref(), Some(sent.env.id.as_str()));
    assert_eq!((about.repo, about.issue), (demo().repo, demo().issue));
    // The reply is lost with the bridge. It asks again as the same worker.
    lost.ack().await.unwrap();
    running.stop().await.unwrap();
    // The turn that the restart cut short owes its round end.
    let mut alone = quiet();
    alone["owed_end"] = paid(H1, true);
    w.roles.answer(2, alone);
    w.roles.answers(quiet());
    let running = w.start().await;
    let again = requests.next().await.unwrap().unwrap();
    let m = again.message.as_ref().unwrap();
    assert_eq!(m.env.fixed(), sent.env.fixed());
    assert_eq!(m.body, sent.body);
    let reply = json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}});
    builder.answer(m, reply).await.unwrap();
    again.ack().await.unwrap();
    let doc = w
        .until(DOC, |d| {
            d["asks"][0]["id"] == json!(sent.env.id) && d["asks"][0].get("request").is_none()
        })
        .await;
    assert_eq!(doc["asks"][0]["kind"], "build");

    // While it waits, no turn of the task starts in the tree but its answer's.
    let review = w
        .note("review", "look", "note.review", json!({"text":"look"}))
        .await;
    let (examples, _) = w.h.p.contracts.examples("note.test.v1").unwrap();
    w.until(DOC, |d| d["turns"][1]["published"] == true).await;
    let before = w.roles.runs().len();
    let tester = w.h.p.connect(&w.h.p.identity("tester"));
    let answer = Draft::new("note.test", examples[0].value["body"].clone())
        .id("answer")
        .about(kit::About {
            ask: Some(sent.env.id.clone()),
            ..demo()
        });
    let place = tester
        .send_note_to(&worker("impl"), answer)
        .await
        .unwrap()
        .place;
    w.h.ack(&place).await;
    w.h.ack(&review).await;
    let runs = w.roles.runs();
    let first = |run: &Value| run["notes"][0]["note"]["env"]["id"].clone();
    assert_eq!(first(&runs[before]), "answer");
    assert_eq!(first(&runs[before + 1]), "look");
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_control_seats_topic_has_its_own_session_and_ends_with_its_task() {
    let mut w = W::new().await;
    let talked = |session: &str| {
        json!({"outcome":"clean","messages":[],
            "run":{"session":session,"result_ok":true}})
    };
    w.roles.answers(talked("model-a-[desk-demo#12]"));
    let running = w.start().await;
    for id in ["open", "again"] {
        let place = w.h.send_task(id).await;
        w.h.ack(&place).await;
    }
    w.roles.answers(quiet());
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    let runs = w.roles.runs();
    let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let desk = json!({"kind":"control","name":"desk"});
    assert_eq!(runs[0]["seat"], desk);
    assert_eq!(runs[0]["topic"], json!({"seat":topic}));
    assert_eq!(runs[0]["topics"], json!([topic]));
    assert_eq!(runs[0]["binding"]["number"], 1);
    assert_eq!(runs[0]["target"], json!({"kind":"inbox"}));
    assert!(runs[0]["thread"].is_object());
    assert_eq!(runs[1]["topic"]["session"], "model-a-[desk-demo#12]");
    assert!(runs[1].get("thread").is_none());
    // A note that names no task has no topic and no binding.
    assert!(runs[2].get("topic").is_none());
    assert!(runs[2]["binding"].get("number").is_none());

    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 2);
    let end = &doc["turns"][0]["body"];
    assert_eq!(end["seat"], topic);
    assert_eq!(end["role"], "designer");
    assert_eq!(end["binding"], 1);
    assert_eq!(end["can_write"], false);
    let binding = &doc["bindings"][0];
    assert_eq!(binding["proven"], true);
    assert!(binding["rules"]["revision"].as_u64().unwrap() > 0);
    assert!(binding.get("step").is_none());
    let own = w.h.record().await;
    assert_eq!(own["topics"], json!([topic]));
    assert_eq!(own["turns"].as_array().unwrap().len(), 1);

    // A designer does not distil, so the task's end starts no turn.
    let note = Draft::new("note.landed", json!({"text":"Landed"}))
        .id("landed")
        .about(demo());
    let hub = w.h.p.connect("coordinator");
    let landed = hub.send_note("desk", note).await.unwrap().place;
    w.h.ack(&landed).await;
    assert_eq!(w.roles.runs().len(), 3);
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["cleared"], true);
    assert_eq!(w.adaptor.runs().len(), 1);
    assert_eq!(
        w.h.doc("doc.bridge.note.landed").await["end"]["kind"],
        "drop"
    );
    assert_eq!(w.h.record().await["topics"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_distilling_role_has_a_last_turn_and_a_moved_topic_a_new_binding() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config.clone()).await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let place = w.h.send_task("open").await;
    w.h.ack(&place).await;
    // The seat's row moves it to the other host. The topic follows with its
    // next note, in a new session.
    config["seat"][0]["account"] = json!("other");
    config["seat"][0]["model"] = json!("model-b");
    w.h.change(config).await;
    w.until(SEAT, |d| d.get("serving").is_none()).await;
    let (second, theirs) = w.second().await;
    theirs.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-b-[desk-demo#12]","result_ok":true}}));
    assert_eq!(
        w.h.doc(TOPIC).await["bindings"].as_array().unwrap().len(),
        1
    );
    w.h.send_task("moved").await;
    let doc = w
        .until(TOPIC, |d| d["bindings"][0]["released"] == true)
        .await;
    assert_eq!(doc["bindings"][1]["host"], "second");
    assert_eq!(doc["bindings"][1]["proven"], true);
    let runs = theirs.runs();
    assert_eq!(runs[0]["binding"]["number"], 2);
    assert!(runs[0]["topic"].get("session").is_none());
    assert_eq!(runs[0]["history"][0]["env"]["id"], "open");
    let note = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let hub = w.h.p.connect("coordinator");
    hub.send_note("desk", note).await.unwrap();
    let doc = w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(doc["turns"].as_array().unwrap().len(), 3);
    assert_eq!(theirs.runs().len(), 2);
    assert_eq!(
        w.h.doc("doc.bridge.note.closed").await["end"]["kind"],
        "turn"
    );
    running.stop().await.unwrap();
    second.stop().await.unwrap();
    w.check();
}
