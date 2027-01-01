//! `coordinator why` on the kit's hub in memory: the contract's examples as
//! the hub would hold them, and what a read may not do.
use super::{faulty_read_hub::FaultyReadHub, *};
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

/// The end of a turn on another host, under an id of its own.
fn remote_end(id: &str) -> Value {
    let mut end = example("bridge/evt.bridge.turn.v3.examples/ok/ended-with-shared-message.json");
    end["env"]["id"] = json!(id);
    end["env"]["sender"] = json!("bridge.host-b");
    end["body"]["id"] = json!("20261219T083000Z-host-b-impl-demo-12-1-2");
    end["body"]["host"] = json!("host-b");
    end
}

impl Rig {
    /// One part of an end's message, as the bridge of the other host stores it.
    fn part(&self, end: &Value, part: usize, text: &str, change: impl FnOnce(&mut Value)) {
        let id = end["env"]["id"].as_str().unwrap();
        let mut value = json!({"end":id,"turn":end["body"]["id"],"part":part,"text":text});
        change(&mut value);
        let key = format!("doc.bridge.turn-message.{id}.{part}");
        self.doc("bridge.host-b", &key, value);
    }

    fn turn_message(&self, end: &Value) -> (i32, String, String) {
        let bytes = serde_json::to_vec(end).unwrap();
        let place = self.player.hub.inject("evt.bridge.turn", bytes);
        self.ask(&["turn-message", &place.seq.to_string(), "--json"])
    }

    fn message(&self, end: &Value) -> String {
        let (code, out, err) = self.turn_message(end);
        assert_eq!(code, 0, "{err}");
        let value: Value = serde_json::from_str(&out).unwrap();
        value["message"].as_str().unwrap().to_owned()
    }
}

#[test]
fn turn_message_reads_a_long_message_of_another_host_whole() {
    let rig = Rig::new();
    let mut text = String::from("First paragraph.\n\n");
    for n in 0..5000 {
        text.push_str(&format!("Line {n} of the répört.\n"));
    }
    text.push_str("\nLast paragraph.\n");
    let mut parts = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let mut end = rest.len().min(65_536);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (part, after) = rest.split_at(end);
        parts.push(part);
        rest = after;
    }
    assert!(parts.len() > 1);

    let mut end = remote_end("long-end");
    end["body"]["summary"] = json!(hgl_ai_kit::redact::single_line(&text, 8192));
    end["body"]["summary_truncated"] = json!(true);
    end["body"]["last_message_parts"] = json!(parts.len());
    for (n, part) in parts.iter().enumerate() {
        rig.part(&end, n, part, |_| ());
    }
    assert!(rig.message(&end) == text, "the message is not whole");

    // An end that names no parts has its summary alone, whatever is stored.
    end["body"]
        .as_object_mut()
        .unwrap()
        .remove("last_message_parts");
    let shown = rig.message(&end);
    assert!(shown.starts_with("First paragraph.\n\nLine 0 "));
    assert!(shown.ends_with("\n… (cut in the turn record)"));
    assert!(!shown.contains("Last paragraph."));
}

#[test]
fn turn_message_marks_a_missing_or_invalid_part_and_shows_the_summary() {
    let rig = Rig::new();
    let mark = |what: &str| {
        format!(
            "Worked through both cases.\n… (part 2 of 2 of the complete message {what}; \
             this is the summary in the turn record)"
        )
    };
    let end = remote_end("missing-part");
    rig.part(&end, 0, "Worked through ", |_| ());
    assert_eq!(rig.message(&end), mark("is missing"));

    // Of fewer characters than the bound, and of more bytes.
    let long = "é".repeat(40_000);
    let bad = [
        ("another-end", "end", json!("missing-part")),
        (
            "another-turn",
            "turn",
            json!("20261219T083000Z-host-b-impl-demo-12-1-3"),
        ),
        ("another-part", "part", json!(0)),
        ("empty-text", "text", json!("")),
        ("long-text", "text", json!(long)),
    ];
    for (id, field, value) in bad {
        let end = remote_end(id);
        rig.part(&end, 0, "Worked through ", |_| ());
        rig.part(&end, 1, "both cases.\n", |part| part[field] = value);
        assert_eq!(rig.message(&end), mark("is invalid"), "{id}");
    }

    let mut end = remote_end("no-summary");
    end["body"].as_object_mut().unwrap().remove("summary");
    let (code, _, err) = rig.turn_message(&end);
    assert_ne!(code, 0);
    assert!(err.contains("part 1 of 2"), "{err}");
    assert!(err.contains("has no summary"), "{err}");
}

/// The kit has one kind of error for a value that is no JSON and for a request
/// that the hub failed.
#[test]
fn turn_message_does_not_take_a_failed_read_for_an_invalid_part() {
    let rig = Rig::new();
    let end = remote_end("faulty-end");
    rig.part(&end, 0, "Worked through ", |_| ());
    let bytes = serde_json::to_vec(&end).unwrap();
    let place = rig.player.hub.inject("evt.bridge.turn", bytes);
    let key = "doc.bridge.turn-message.faulty-end.1";
    let read = |error: HubError| {
        let hub = FaultyReadHub {
            inner: rig.cmd.hub.clone(),
            list_error: None,
            extra_keys: Vec::new(),
            faults: [(key.to_owned(), error)].into(),
        };
        let read = why::turn_message(&hub, place.seq);
        rig.cmd.runtime.block_on(read)
    };
    let stored = format!("{key} at 7 is not JSON: expected value at line 1 column 1");
    let shown = read(HubError::Invalid(stored)).unwrap().text;
    assert!(
        shown.contains("part 2 of 2 of the complete message is invalid"),
        "{shown}"
    );
    for failed in [
        HubError::Invalid(format!("reading {key}: insufficient resources")),
        HubError::Invalid("opening bucket doc_bridge: stream not found".into()),
        HubError::Denied {
            subject: key.into(),
            who: "coordinator".into(),
        },
        HubError::Unreachable {
            url: "nats://hub:4222".into(),
            reason: "no answer".into(),
        },
    ] {
        let error = read(failed.clone()).unwrap_err();
        assert_eq!(error.downcast_ref::<HubError>(), Some(&failed));
    }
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

#[test]
fn why_reads_a_replacement_evt_before_state_catches_up() {
    let rig = Rig::new();
    rig.event(&decision("other", 13, "another task"));
    let old = rig.event(&decision("old", 12, "previous stream"));
    rig.timeline(12, &[&old]);
    rig.player.clock.advance(chrono::Duration::seconds(1));
    rig.player.hub.remake_stream("EVT");
    rig.event(&decision("new", 12, "current stream"));
    assert_eq!(reasons(&rig.json("hgl-ai#12")), ["current stream"]);
}

#[test]
fn why_uses_the_first_parts_fold_when_a_later_part_has_an_older_high_place() {
    let rig = Rig::new();
    let first = rig.event(&decision("first", 12, "folded"));
    rig.event(&decision("second", 12, "ahead"));
    for (part, suffix, place) in [(1, "", 1), (2, ".2", 90)] {
        let rows = if part == 1 {
            json!([{"id":first.env.id,"place":1,"kind":DECISION}])
        } else {
            json!([])
        };
        rig.doc(
            "state",
            &format!("doc.state.timeline.hgl-ai.12{suffix}"),
            json!({"repo":"hgl-ai","issue":12,"part":part,"parts":2,"rows":rows,
                "folded":{"place":place,"id":format!("fold-{place}")}}),
        );
    }
    assert_eq!(reasons(&rig.json("hgl-ai#12")), ["folded", "ahead"]);
}

#[test]
fn why_says_what_the_task_waits_for() {
    let rig = Rig::new();
    let first = rig.event(&decision("first", 12, "folded"));
    rig.timeline(12, &[&first]);
    let mut doc = example("coordinator/doc.coordinator.waiting.v1.examples/ok/unknown-kind.json");
    doc["task"] = json!({"repo":"hgl-ai","issue":12});
    rig.doc("coordinator", "doc.coordinator.waiting.hgl-ai.12", doc);
    let (code, out, err) = rig.ask(&["why", "hgl-ai#12"]);
    assert_eq!(code, 0, "{err}");
    let want = "waits since 20261231T083400Z for demo#41; other (release) (said by implementor)";
    assert!(out.contains(want), "{out}");
}
