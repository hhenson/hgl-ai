//! `coordinator why` on the kit's hub in memory: the contract's examples as
//! the hub would hold them, and what a read may not do.
use super::*;
use hgl_ai_coordinator::why;
use hgl_ai_kit::{HubError, command};

const DECISION: &str = "evt.coordinator.decision";
const EXAMPLES: &str = "coordinator/cmd.coordinator.why.v1.examples";
const REVIEW: &str = "coordinator/evt.coordinator.decision.v2.examples/ok/review.json";

/// The command as the program runs it, less the program's own connection.
struct Why {
    hub: Arc<dyn Hub>,
    runtime: tokio::runtime::Runtime,
    /// What the program says on standard error beside the last result.
    beside: std::cell::RefCell<Vec<String>>,
}

impl command::Command for Why {
    fn unit(&self) -> &str {
        "coordinator"
    }
    fn version(&self) -> &str {
        "test"
    }
    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        if let Some(place) = why::message_asked(ctx)? {
            return self
                .runtime
                .block_on(why::turn_message(self.hub.as_ref(), place));
        }
        let task = why::asked(ctx)?.expect("a question, not the service");
        // The only example with a host file names a hub that is not there.
        if ctx.host_file.is_some() {
            return Err(HubError::Unreachable {
                url: "nats://hub:4222".into(),
                reason: "connection refused".into(),
            }
            .into());
        }
        let (done, beside) =
            self.runtime
                .block_on(why::why(self.hub.as_ref(), &task, &Default::default()))?;
        self.beside.replace(beside);
        Ok(done)
    }
}

struct Rig {
    player: Player,
    cmd: Why,
}

impl Rig {
    fn new() -> Self {
        let player = Player::new(&contracts()).unwrap();
        // The command reads no more than the unit's contracts name.
        player.limit_reads(&UnitToml::load(&manifest()).unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let hub = player.connect("coordinator");
        Self {
            player,
            cmd: Why {
                hub,
                runtime,
                beside: Default::default(),
            },
        }
    }

    fn event(&self, event: &Value) -> Message {
        let bytes = serde_json::to_vec(event).unwrap();
        let place = self.player.hub.inject(DECISION, bytes.clone());
        Message::decode(&bytes, place).unwrap()
    }

    fn doc(&self, unit: &str, key: &str, value: Value) -> u64 {
        let hub = self.player.connect(unit);
        let written = self.cmd.runtime.block_on(hub.doc_create(key, value));
        written.unwrap().0
    }

    /// The task's timeline as state folds it through `events`.
    fn timeline(&self, issue: u64, events: &[&Message]) {
        let rows: Vec<_> = events
            .iter()
            .map(|m| {
                json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind,
                    "sender":m.env.sender,"at":"20261219T090000Z","state":"QUEUED"})
            })
            .collect();
        let last = events.last().unwrap();
        let doc = json!({"repo":"hgl-ai","issue":issue,"rows":rows,
            "folded":{"place":last.place.seq,"id":last.env.id}});
        self.doc("state", &format!("doc.state.timeline.hgl-ai.{issue}"), doc);
    }

    fn ask(&self, args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = command::run(&self.cmd, &args, &mut std::io::empty(), &mut out, &mut err);
        let text = |b| String::from_utf8(b).unwrap();
        (code, text(out), text(err))
    }

    fn json(&self, task: &str) -> Value {
        let (code, out, err) = self.ask(&["why", task, "--json"]);
        assert_eq!(code, 0, "{err}");
        serde_json::from_str(&out).unwrap()
    }
}

/// The event that a decision of a result was read from.
fn published(decision: &Value) -> Value {
    let mut body = decision.clone();
    let fields = body.as_object_mut().unwrap();
    let mut take = |name: &str| fields.remove(name).unwrap();
    let env = json!({"id":take("id"),"kind":DECISION,"v":2,"time":take("at"),
        "sender":take("by"),"about":take("task")});
    if body["action"] == "assign" {
        body["note"] = json!({"stream":"NOTE","seq":1,"id":"assign-1","time":env["time"]});
    }
    json!({"env":env,"body":body})
}

fn decision(id: &str, issue: u64, reason: &str) -> Value {
    let mut event = example(REVIEW);
    event["env"]["id"] = json!(id);
    event["env"]["about"]["issue"] = json!(issue);
    event["body"]["reason"] = json!(reason);
    event
}

fn reasons(result: &Value) -> Vec<&str> {
    let decisions = result["decisions"].as_array().unwrap();
    decisions
        .iter()
        .map(|d| d["reason"].as_str().unwrap())
        .collect()
}

#[test]
fn why_shows_paragraphs_and_turn_message_reads_a_remote_turn_record() {
    let rig = Rig::new();
    let reason = "Turn ended.\n\n> First paragraph.\n> \n> Second paragraph.\n";
    let decision = rig.event(&decision("paragraphs", 12, reason));
    rig.timeline(12, &[&decision]);
    let (code, shown, err) = rig.ask(&["why", "hgl-ai#12"]);
    assert_eq!(code, 0, "{err}");
    assert!(shown.contains("    > First paragraph.\n    > \n    > Second paragraph."));
    assert!(!shown.contains("    > Second paragraph.\n    \n"));
    assert_eq!(reasons(&rig.json("hgl-ai#12")), [reason]);

    let mut ended =
        example("bridge/evt.bridge.turn.v2.examples/ok/ended-idle-ready-build-refused.json");
    ended["env"]["id"] = json!("remote-end");
    ended["env"]["sender"] = json!("bridge.host-b");
    ended["body"]["host"] = json!("host-b");
    let words = "First paragraph.\n\nLast paragraph from the other host.";
    ended["body"]["summary"] = json!(hgl_ai_kit::redact::escape(words));
    let place = rig
        .player
        .hub
        .inject("evt.bridge.turn", serde_json::to_vec(&ended).unwrap());
    let (code, out, err) = rig.ask(&["turn-message", &place.seq.to_string(), "--json"]);
    assert_eq!(code, 0, "{err}");
    let value: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["message"], words);
}

#[test]
fn turn_message_rejects_control_reports_and_blank_worker_messages() {
    let rig = Rig::new();
    let mut control = example("roles/evt.roles.blocked.v1.examples/ok/blocked.json");
    control["env"].as_object_mut().unwrap().remove("seat");
    control["env"]["role"] = json!("controller");
    control["env"]["seat_parts"] =
        json!({"kind":"topic","name":"controller","repo":"demo","issue":12});
    let mut blocked = control.clone();
    blocked["env"]["id"] = json!("blank-block");
    blocked["env"]["role"] = json!("implementor");
    blocked["env"]["seat_parts"] = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    blocked["body"]["text"] = json!(" \n\t");
    let mut ended =
        example("bridge/evt.bridge.turn.v2.examples/ok/ended-idle-ready-build-refused.json");
    ended["body"]["summary"] = json!(r"\n\t");
    for event in [control, blocked, ended] {
        let kind = event["env"]["kind"].as_str().unwrap();
        let place = rig
            .player
            .hub
            .inject(kind, serde_json::to_vec(&event).unwrap());
        let (code, _, err) = rig.ask(&["turn-message", &place.seq.to_string()]);
        assert_ne!(code, 0);
        assert!(err.contains("has no worker message"), "{err}");
    }
}

#[test]
fn the_command_answers_the_contract_examples() {
    let rig = Rig::new();
    let build = example("builder/doc.builder.build.v2.examples/ok/ready-placed.json");
    let key = format!("doc.builder.build.{}", build["id"].as_str().unwrap());
    rig.doc("builder.host-b", &key, build);
    let expected = example(&format!("{EXAMPLES}/ok/ready-placed.json"));
    let issue = expected["result"]["task"]["issue"].as_u64().unwrap();
    rig.doc(
        "state",
        &format!("doc.state.timeline.demo.{issue}"),
        json!({"repo":"demo","issue":issue,"rows":[],"folded":{"place":1,"id":"opened"}}),
    );
    assert_eq!(rig.json("demo#71"), expected["result"]);
    let (_, shown, _) = rig.ask(&["why", "demo#71"]);
    assert!(
        shown.contains("on host-b") && shown.contains("Both queues"),
        "{shown}"
    );
    let mut wanted = Vec::new();
    for name in ["blocked", "taken-for-a-refused-step"] {
        let mut result = example(&format!("{EXAMPLES}/ok/{name}.json"))["result"].take();
        let issue = result["task"]["issue"].as_u64().unwrap();
        let events: Vec<Message> = result["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| rig.event(&published(d)))
            .collect();
        rig.timeline(issue, &events.iter().collect::<Vec<_>>());
        if result["blocked"].is_object() {
            let mut doc = result["blocked"].clone();
            doc.as_object_mut().unwrap().remove("revision");
            let key = format!("doc.coordinator.blocked.hgl-ai.{issue}");
            result["blocked"]["revision"] = json!(rig.doc("coordinator", &key, doc));
        }
        // doc.bridge.seat.v2 holds no release, so v3 has none to show.
        result["taken"] = json!([]);
        wanted.push((format!("hgl-ai#{issue}"), result));
    }
    contract::command(&contracts(), &manifest(), &rig.cmd).assert_clean();
    for (task, result) in &wanted {
        assert_eq!(rig.json(task), *result, "{task}");
    }
    let (code, text, _) = rig.ask(&["coordinator", "why", "hgl-ai#2391"]);
    assert_eq!(code, 0);
    for part in [
        "20261218T170000Z block applied\n",
        "rule: waits-on-change, trigger EVT 88001",
        "reason: waits on hgl-ai#2410",
        "waits_on_change hgl-ai#2410 since 20261218T170000Z",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let unit = UnitToml::load(&manifest()).unwrap();
    assert_eq!(rig.player.refused_reads(&unit), Vec::<String>::new());
}

#[test]
fn tasks_and_policy_revisions_stay_apart_and_a_read_does_nothing() {
    let rig = Rig::new();
    // Both tasks have decisions about one PR, under two revisions.
    let first = rig.event(&decision("d-1", 2385, "rules r7: one reviewer"));
    let other = rig.event(&decision("d-2", 2386, "rules r7: the other task"));
    rig.timeline(2385, &[&first]);
    rig.timeline(2386, &[&other]);
    // State has yet to fold these. The last is a copy of the first.
    rig.event(&decision("d-3", 2385, "rules r8: two reviewers"));
    rig.event(&decision("d-4", 2386, "rules r8: the other task"));
    rig.event(&decision("d-1", 2385, "rules r7: one reviewer"));

    let hub = &rig.player.hub;
    let state = || (hub.stored().len(), hub.writes().len(), hub.sent_calls());
    let before = state();
    let result = rig.json("hgl-ai#2385");
    assert_eq!(
        reasons(&result),
        ["rules r7: one reviewer", "rules r8: two reviewers"]
    );
    for d in result["decisions"].as_array().unwrap() {
        // The example's PR is 2410.
        assert_eq!(d["task"], json!({"repo":"hgl-ai","issue":2385}));
        assert_eq!(d["trigger"], 88001);
        assert_eq!(d["to"], "rev-1");
        assert_eq!(d["head"], example(REVIEW)["env"]["about"]["head"]);
    }
    assert_eq!(
        reasons(&rig.json("hgl-ai#2386")),
        ["rules r7: the other task", "rules r8: the other task"]
    );
    assert_eq!(rig.json("hgl-ai#2385"), result);
    let (_, text, _) = rig.ask(&["why", "hgl-ai#2385"]);
    assert!(text.contains("pr: #2410"), "{text}");
    assert_eq!(state(), before);
}

#[test]
fn a_binding_and_candidates_are_shown_as_recorded() {
    let rig = Rig::new();
    let ok = "coordinator/evt.coordinator.decision.v2.examples/ok";
    let mut over = example(&format!("{ok}/v3-step-over.json"));
    over["body"]["candidates"] = json!(["impl-1", "impl-2"]);
    let over = rig.event(&over);
    rig.timeline(2448, &[&over]);
    let result = rig.json("hgl-ai#2448");
    let record = json!({"args":["why","hgl-ai#2448"],"exit":0,"result":result});
    let findings = contract::check(&contracts(), "cmd.coordinator.why.v1", &record);
    assert_eq!(findings, Vec::<String>::new());
    let shown = &result["decisions"][0];
    assert_eq!(shown["candidates"], json!(["impl-1", "impl-2"]));
    assert_eq!(shown["override"], json!({"request":"ov-20261219-002"}));
    let (_, text, _) = rig.ask(&["why", "hgl-ai#2448"]);
    for part in [
        "candidates: impl-1, impl-2",
        "worker: worker.impl.hgl-ai.2448, host host-a, account claude-a, model claude-opus-5-5",
        "override: ov-20261219-002",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

#[test]
fn an_unknown_or_malformed_task_fails_and_a_lost_decision_hides_no_other() {
    let rig = Rig::new();
    let old = rig.event(&decision("d-1", 2385, "rules r7: aged out"));
    let kept = rig.event(&decision("d-2", 2385, "rules r8: kept"));
    rig.timeline(2385, &[&old, &kept]);
    rig.player.hub.remove(&old.place);
    // What aged out after the fold is a gap, and the read goes on behind it.
    let gap = rig.event(&decision("d-3", 2386, "rules r8: another task"));
    rig.event(&decision("d-4", 2385, "rules r8: after the gap"));
    rig.player.hub.remove(&gap.place);
    assert_eq!(
        reasons(&rig.json("hgl-ai#2385")),
        ["rules r8: kept", "rules r8: after the gap"]
    );
    assert_eq!(
        *rig.cmd.beside.borrow(),
        ["decision d-1 at EVT/1 is no longer on the hub"]
    );

    // A rebuild leaves such a document where the task has gone.
    let gone = json!({"repo":"hgl-ai","issue":2387,"rows":[],"withdrawn":true,
        "folded":{"place":kept.place.seq,"id":"d-2"}});
    rig.doc("state", "doc.state.timeline.hgl-ai.2387", gone);
    for task in ["hgl-ai#2386", "hgl-ai#2387"] {
        let (code, out, _) = rig.ask(&["why", task, "--json"]);
        assert_eq!(code, 1, "{task}");
        let error = json!({"error":format!("no record of task {task}")});
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), error);
    }
    for args in [
        &["why"][..],
        &["why", "hgl-ai"],
        &["why", "#1"],
        &["why", "hgl-ai#"],
        &["why", "hgl-ai#0"],
        &["why", "hgl-ai#02385"],
        &["why", "hgl-ai#+2385"],
        &["why", "hgl-ai#2385#1"],
        &["why", "a/b#1"],
        &["why", "hgl-ai#99999999999999999999"],
        &["why", "hgl-ai#2385", "--all"],
        &["why", "hgl-ai#2385", "hgl-ai#2386"],
        &["how", "hgl-ai#2385"],
        // The front passes a bare group on. It asks nothing and starts nothing.
        &["coordinator"],
        &["coordinator", "serve"],
    ] {
        let (code, out, err) = rig.ask(args);
        assert_eq!((code, out.as_str()), (1, ""), "{args:?}");
        assert!(err.contains("why REPO#N"), "{args:?}: {err}");
    }
}

#[test]
fn only_the_launchers_words_start_the_service() {
    let asked = |args: &[&str]| {
        why::asked(&command::Ctx {
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            ..Default::default()
        })
    };
    let service: [&[&str]; 2] = [&[], &["serve"]];
    for args in service {
        assert!(asked(args).unwrap().is_none(), "{args:?}");
    }
    for args in [&["coordinator"][..], &["coordinator", "serve"]] {
        assert!(asked(args).is_err(), "{args:?}");
    }
}

#[test]
fn an_unreadable_decision_is_named_and_hides_no_other() {
    let rig = Rig::new();
    let broken = || rig.player.hub.inject(DECISION, b"{}".to_vec());
    let kept = rig.event(&decision("d-1", 2385, "rules r7: kept"));
    let mut named = kept.clone();
    named.env.id = "d-2".into();
    named.place = broken();
    rig.timeline(2385, &[&kept, &named]);
    // After the fold: one of nobody knows which task, one that breaks its
    // contract, the same of another task, and a good one.
    broken();
    for (id, issue) in [("d-4", 2385), ("d-5", 2386)] {
        let mut event = decision(id, issue, "rules r8: broken");
        event["body"]["action"] = json!("unheard-of");
        rig.event(&event);
    }
    rig.event(&decision("d-6", 2385, "rules r8: after them"));
    assert_eq!(
        reasons(&rig.json("hgl-ai#2385")),
        ["rules r7: kept", "rules r8: after them"]
    );
    assert_eq!(
        *rig.cmd.beside.borrow(),
        [
            "decision d-2 at EVT/2 cannot be read",
            "a decision at EVT/3 cannot be read, of this task or another",
            "decision d-4 at EVT/4 breaks its contract",
        ]
    );
}
