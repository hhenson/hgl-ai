//! hgl-ai#3424: a control seat's last turn on a task, with the bridge and the forge played.
use super::prepared::{ARGS, TOKEN, accept};
use super::*;
use std::{
    net::{TcpListener, TcpStream},
    thread,
};

const SESSION: &str = "sessions/topic.architect.demo.12.1";
const PROPOSAL: &str = r#"{"title":"Drain waits","lines":[{"line":"A drain waits for the last turn.","rests_on":"demo#12"}]}"#;

impl Fixture {
    fn distiller(says: &str) -> Self {
        let f = Self::controller();
        let adaptor = f.root.join("bin/seat-claude");
        let text = fs::read_to_string(&adaptor).unwrap();
        fs::write(&adaptor, text.replace("= controller ]", "= architect ]")).unwrap();
        fs::write(f.root.join("session"), SESSION).unwrap();
        f.last_words(SESSION, says);
        f
    }

    /// Run the turn. `answer` stands for what is behind the bridge. Returns the result, how
    /// the turn prepared, and each request that it sent.
    fn closing(&self, req: &Value, answer: impl Fn(&Value) -> Value) -> (Value, Value, Vec<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let role = self
            .bound_command(req, &listener)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Its end wakes the listener.
        let done = thread::spawn(move || {
            let output = role.wait_with_output().unwrap();
            drop(TcpStream::connect(address).unwrap());
            output
        });
        let (mut prepared, mut sent) = (Value::Null, vec![]);
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            if line.is_empty() {
                break;
            }
            let asked: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(asked["token"], TOKEN);
            let reply = if asked["prepared"].is_object() {
                prepared = asked["prepared"].clone();
                accept(&prepared).unwrap()
            } else {
                let reply = answer(&asked);
                let record = json!({"request":asked,"reply":reply});
                let errors = check("cmd.bridge.relay.v2", &record);
                assert!(errors.is_empty(), "{errors:?} {record}");
                if asked["send"].is_object() {
                    assert!(prepared.is_object(), "sent before it prepared");
                    sent.push(asked["send"].clone());
                }
                reply.to_string()
            };
            writeln!(stream, "{reply}").unwrap();
        }
        let r = self.checked(req, &ARGS, done.join().unwrap());
        assert!(self.tree.runs().is_empty() && self.free.runs().is_empty());
        assert!(!self.root.join("removals").exists());
        for key in ["round_end", "handoff", "place_removed"] {
            assert!(r.get(key).is_none(), "{key}: {r}");
        }
        assert_eq!(r["record"]["can_write"], false);
        (r, prepared, sent)
    }

    fn kept(&self) -> usize {
        let files = fs::read_dir(self.root.join("state/hgl-ai/roles")).unwrap();
        let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n.starts_with("closing-")).count()
    }
}

fn landed() -> Value {
    let mut req = assign();
    req.as_object_mut().unwrap().remove("create");
    req["turn_id"] = json!("20261219T100000Z-host-a-architect-demo-12-1-2");
    req["role"] = json!("architect");
    req["seat"] = json!({"kind":"control","name":"architect"});
    req["target"] = json!({"kind":"inbox"});
    let topic = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
    req["topic"] = json!({"seat":topic});
    req["topics"] = json!([topic]);
    let mut note = close::landed()["notes"][0]["note"].take();
    note["env"]["to"] = json!("architect");
    req["notes"][0]["note"] = note;
    req
}

/// What the bridge reads: the rules with the layer's place, and the task's `body`.
fn read_of(asked: &Value, body: &str) -> Value {
    match asked["read"]["doc"].as_str().unwrap() {
        "doc.rules.rules" => json!({"ok":{"revision":7,"value":{"context":{"layers":{
            "architect":{"repo":"farm","path":"skill/architect.md"}}}}}}),
        "doc.state.thread.demo.12" => json!({"ok":{"revision":3,"value":{"repo":"demo",
            "issue":12,"issue_text":{"title":"Fix drain","body":body}}}}),
        other => panic!("{other}"),
    }
}

fn made(send: &Value) -> Value {
    json!({"ok":{"id":"req-1","state":"done","value":{"op":"create_issue",
        "key":send["body"]["key"],"number":57,"created":true}}})
}

#[test]
fn a_proposal_opens_one_task_in_the_layer_s_repository() {
    let f = Fixture::distiller(PROPOSAL);
    // The model itself sends nothing.
    let refused = "if hgl-ai note send --kind done --body x >bad 2>&1; then exit 1; fi\n\
        grep -q 'sends no note' bad\n";
    fs::write(f.root.join("before"), refused).unwrap();
    let (r, prepared, sent) = f.closing(&landed(), |asked| match asked.get("send") {
        Some(send) => made(send),
        None => read_of(asked, "Fix it."),
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(prepared["session"], "new");
    assert_eq!(prepared["writes"], false);
    assert_eq!(r["run"]["session"], "claude-opus-5-5-[architect-demo#12]");
    assert_eq!(r["messages"].as_array().unwrap().len(), 1, "{r}");
    assert!(find(&r, "evt.roles.run").is_some());
    let [send] = sent.as_slice() else {
        panic!("{sent:?}")
    };
    assert_eq!(send["kind"], "req.forge.write");
    let body = &send["body"];
    let (_dir, mut contracts) = schemas();
    let errors = contracts.check_value("req.forge.write.v1", body);
    assert!(errors.is_empty(), "{errors:?} {body}");
    assert_eq!(body["op"], "create_issue");
    assert_eq!(body["repo"], "farm");
    assert_eq!(body["first_attempt"], "2026-12-19T10:00:00Z");
    let text = body["body"].as_str().unwrap();
    for part in [
        "A drain waits for the last turn. (rests on demo#12)",
        "skill/architect.md",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let summary = r["record"]["summary"].as_str().unwrap();
    assert!(summary.contains("farm#57"), "{summary}");
    assert_eq!(f.kept(), 0);
}

#[test]
fn a_turn_with_nothing_to_propose_ends_clean() {
    let f = Fixture::distiller(r#"{"lines":[]}"#);
    let (r, _, sent) = f.closing(&landed(), |asked| read_of(asked, "Fix it."));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r.get("why").is_none() && r["run"].is_object(), "{r}");
    assert!(sent.is_empty());

    f.last_words(SESSION, "Nothing to add.");
    let (r, _, sent) = f.closing(&landed(), |asked| read_of(asked, "Fix it."));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r["why"].as_str().unwrap().contains("no JSON"), "{r}");
    assert!(sent.is_empty());
}

#[test]
fn no_model_runs_without_a_layer_or_for_a_change_to_one() {
    let f = Fixture::distiller(PROPOSAL);
    let no_layer = |_: &Value| json!({"ok":{"revision":7,"value":{"context":{}}}});
    let own = |asked: &Value| read_of(asked, "<!-- hgl-ai:layer-change -->\nA line.");
    for (r, prepared, sent) in [f.closing(&landed(), no_layer), f.closing(&landed(), own)] {
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(prepared["session"], "none");
        assert_eq!(r["messages"], json!([]));
        assert!(r.get("run").is_none() && sent.is_empty());
        let summary = r["record"]["summary"].as_str().unwrap();
        assert!(summary.starts_with("No change"), "{summary}");
    }
    assert!(f.cap.runs().is_empty());
}

#[test]
fn a_write_without_an_answer_is_sent_again_as_it_was_and_not_for_ever() {
    let f = Fixture::distiller(PROPOSAL);
    let mut first = Value::Null;
    for run in 1..=10 {
        let mut req = landed();
        req["turn_id"] = json!(format!(
            "20261219T1100{run:02}Z-host-a-architect-demo-12-1-{run}"
        ));
        let (r, prepared, sent) = f.closing(&req, |asked| match asked.get("send") {
            Some(_) if run % 2 == 0 => json!({"error":"no route"}),
            Some(_) => json!({"error":"no answer in time","unknown":"req-1"}),
            None => read_of(asked, "Fix it."),
        });
        assert_eq!(sent.len(), 1);
        if run == 1 {
            first = sent[0].clone();
        }
        assert_eq!(sent[0], first, "{run}");
        assert_eq!(prepared["session"], if run == 1 { "new" } else { "none" });
        assert_eq!(f.cap.runs().len(), 1);
        let (outcome, kept) = if run < 10 { ("busy", 1) } else { ("clean", 0) };
        assert_eq!(r["outcome"], outcome, "{run}: {r}");
        assert_eq!(f.kept(), kept, "{run}");
        if run == 10 {
            // The proposal is not lost with the task.
            let summary = r["record"]["summary"].as_str().unwrap();
            assert!(summary.contains("A drain waits"), "{summary}");
        }
    }
}

#[test]
fn a_refusal_of_the_forge_ends_the_close() {
    let f = Fixture::distiller(PROPOSAL);
    let (r, _, sent) = f.closing(&landed(), |asked| match asked.get("send") {
        Some(_) => json!({"ok":{"id":"req-1","state":"refused","reason":"no such repository"}}),
        None => read_of(asked, "Fix it."),
    });
    assert_eq!(sent.len(), 1);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r["why"].as_str().unwrap().contains("no such repository"));
    assert_eq!(f.kept(), 0);
}
