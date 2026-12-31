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
    pub fn distiller(says: &str) -> Self {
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
        // A turn that failed on its way to `prepared` has no record.
        assert_ne!(r["record"]["can_write"], true);
        (r, prepared, sent)
    }

    fn kept_close(&self) -> PathBuf {
        let name = format!("closing-{}.json", closing_note());
        self.root.join("state/hgl-ai/roles/expiring").join(name)
    }

    fn settled(&self) -> bool {
        read(self.kept_close())["settled"].is_object()
    }
}

fn closing_note() -> String {
    let req = landed();
    let id = req["notes"][0]["note"]["env"]["id"].as_str();
    id.unwrap().into()
}

pub fn landed() -> Value {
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
    let mut contracts = Contracts::built().unwrap();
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

    // The bridge did not save that end, and runs the close again.
    assert!(f.settled());
    let (again, prepared, sent) = f.closing(&landed(), |asked| panic!("{asked}"));
    assert_eq!(prepared["session"], "none");
    assert_eq!(again["outcome"], "clean", "{again}");
    assert_eq!(again["record"]["summary"], r["record"]["summary"]);
    assert!(sent.is_empty() && f.cap.runs().len() == 1);
}

#[test]
fn a_turn_with_nothing_to_propose_ends_clean() {
    let f = Fixture::distiller(r#"{"lines":[]}"#);
    let (r, _, sent) = f.closing(&landed(), |asked| read_of(asked, "Fix it."));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r.get("why").is_none() && r["run"].is_object(), "{r}");
    assert!(sent.is_empty());

    let f = Fixture::distiller("Nothing to add.");
    let (r, _, sent) = f.closing(&landed(), |asked| read_of(asked, "Fix it."));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r["why"].as_str().unwrap().contains("no JSON"), "{r}");
    assert!(sent.is_empty());
}

#[test]
fn no_model_runs_without_a_layer_or_for_a_change_to_one() {
    let (f, g) = (Fixture::distiller(PROPOSAL), Fixture::distiller(PROPOSAL));
    let no_layer = |_: &Value| json!({"ok":{"revision":7,"value":{"context":{}}}});
    let own = |asked: &Value| read_of(asked, "<!-- hgl-ai:layer-change -->\nA line.");
    for (r, prepared, sent) in [f.closing(&landed(), no_layer), g.closing(&landed(), own)] {
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(prepared["session"], "none");
        assert_eq!(r["messages"], json!([]));
        assert!(r.get("run").is_none() && sent.is_empty());
        let summary = r["record"]["summary"].as_str().unwrap();
        assert!(summary.starts_with("No change"), "{summary}");
    }
    assert!(f.cap.runs().is_empty() && g.cap.runs().is_empty());
}

/// The close as the bridge gives it to the turn `run`.
fn again(run: i32) -> Value {
    let mut req = landed();
    req["turn_id"] = json!(format!(
        "20261219T1100{run:02}Z-host-a-architect-demo-12-1-{run}"
    ));
    req
}

/// Ten runs of a close whose write the forge does not confirm. Its search answers `found`.
fn unconfirmed(found: &Value) -> Value {
    let f = Fixture::distiller(PROPOSAL);
    let answer = |run: i32, asked: &Value| {
        let Some(send) = asked.get("send") else {
            return read_of(asked, "Fix it.");
        };
        if send["kind"] == "req.forge.find" {
            return found.clone();
        }
        match run % 3 {
            0 => json!({"error":"no route"}),
            1 => json!({"error":"no answer in time","unknown":"req-1"}),
            _ => json!({"ok":{"id":"req-1","state":"refused",
                "reason":"not confirmed in time: it is not shown"}}),
        }
    };
    let (r, prepared, sent) = f.closing(&again(1), |asked| answer(1, asked));
    assert_eq!(r["outcome"], "busy", "{r}");
    assert_eq!(prepared["session"], "new");
    let [write] = sent.as_slice() else {
        panic!("{sent:?}")
    };
    // A run on another host has the proposal nowhere but in the record.
    let summary = r["record"]["summary"].as_str().unwrap();
    assert!(summary.contains("A drain waits"), "{summary}");
    for run in 2..10 {
        let (r, prepared, sent) = f.closing(&again(run), |asked| answer(run, asked));
        assert_eq!(r["outcome"], "busy", "{run}: {r}");
        assert_eq!(prepared["session"], "none");
        assert_eq!(sent, std::slice::from_ref(write), "{run}");
        assert!(!f.settled());
    }
    let (r, _, sent) = f.closing(&again(10), |asked| answer(10, asked));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(f.settled() && f.cap.runs().len() == 1);
    let [last, find] = sent.as_slice() else {
        panic!("{sent:?}")
    };
    assert_eq!(last, write);
    let mut contracts = Contracts::built().unwrap();
    let errors = contracts.check_value("req.forge.find.v1", &find["body"]);
    assert!(errors.is_empty(), "{errors:?} {find}");
    assert_eq!(find["body"]["repos"], json!(["farm"]));
    let words = find["body"]["words"].as_str().unwrap().trim_matches('"');
    let text = write["body"]["body"].as_str().unwrap();
    assert!(text.contains(words), "{words}: {text}");
    r
}

#[test]
fn a_write_that_is_not_confirmed_is_sent_again_as_it_was_and_not_for_ever() {
    let r = unconfirmed(&json!({"ok":{"id":"req-2","state":"done",
        "value":{"issues":[],"as_of":"20261219T100000Z"}}}));
    let summary = r["record"]["summary"].as_str().unwrap();
    assert!(summary.contains("A drain waits"), "{summary}");
    let why = r["why"].as_str().unwrap();
    assert!(why.contains("not known to be open, and may be"), "{why}");
}

/// The search's answer with the task that another run of the close opened.
fn other_task() -> Value {
    json!({"ok":{"id":"req-2","state":"done","value":{"as_of":"20261219T100000Z",
        "issues":[{"repo":"farm","issue":57,"title":"Layer of the role architect: Other words",
            "state":"open","updated_at":"20261219T100000Z",
            "hits":[{"hit":format!("The closing note: {}", closing_note())}]}]}}})
}

#[test]
fn a_task_that_another_run_opened_is_found_at_the_last_try() {
    let r = unconfirmed(&other_task());
    assert!(r.get("why").is_none(), "{r}");
    let summary = r["record"]["summary"].as_str().unwrap();
    assert!(summary.contains("farm#57"), "{summary}");
    assert!(summary.contains("Other words"), "{summary}");
}

#[test]
fn a_run_after_the_last_try_only_searches() {
    let f = Fixture::distiller(PROPOSAL);
    let (r, _, _) = f.closing(&again(1), |asked| match asked.get("send") {
        Some(_) => json!({"error":"no route"}),
        None => read_of(asked, "Fix it."),
    });
    assert_eq!(r["outcome"], "busy", "{r}");
    // The run of the tenth try died before it settled the close.
    let mut kept = read(f.kept_close());
    kept["tries"] = json!(10);
    fs::write(f.kept_close(), kept.to_string()).unwrap();
    let (r, _, sent) = f.closing(&again(11), |_| other_task());
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["kind"], "req.forge.find");
    let summary = r["record"]["summary"].as_str().unwrap();
    assert!(summary.contains("farm#57"), "{summary}");
    assert!(f.settled());
}

/// Ten runs that fail with `outcome`, and the summary of the one after them.
fn faulty(f: &Fixture, outcome: &str, answer: impl Fn(&Value) -> Value) -> String {
    for run in 1..=10 {
        let (r, _, sent) = f.closing(&again(run), &answer);
        assert_eq!(r["outcome"], outcome, "{run}: {r}");
        assert!(sent.is_empty());
    }
    let (r, prepared, sent) = f.closing(&again(11), &answer);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(prepared["session"], "none");
    assert!(sent.is_empty() && f.settled());
    r["record"]["summary"].as_str().unwrap().to_owned()
}

#[test]
fn rules_that_cannot_be_read_do_not_keep_the_topic_for_ever() {
    let f = Fixture::distiller(PROPOSAL);
    let away = |_: &Value| json!({"error":"the hub is away"});
    let summary = faulty(&f, "prep-failed", away);
    assert!(summary.contains("the hub is away"), "{summary}");
    assert!(f.cap.runs().is_empty());
}

#[test]
fn a_run_that_never_starts_does_not_keep_the_topic_for_ever() {
    let f = Fixture::distiller(PROPOSAL);
    f.run.answer("cannot-start.json").unwrap();
    let summary = faulty(&f, "failed", |asked| read_of(asked, "Fix it."));
    assert!(summary.contains("10 tries failed"), "{summary}");
    assert_eq!(f.cap.runs().len(), 10);
}
