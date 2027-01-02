//! A worker's last turn on its task, with tree's removal played (#2655).
use super::*;

fn example() -> Value {
    contract("roles/cmd.roles.turn.v3.examples/ok/landed-distil.json")
}

/// The example's request, at the host whose place tree's examples name.
pub fn landed() -> Value {
    let mut req = example()["request"].take();
    req["binding"]["host"] = json!("host-a");
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    req
}

fn closed(mut req: Value) -> Value {
    let note = contract("roles/note.closed.v1.examples/ok/closed.json");
    req["notes"][0]["note"] = note;
    req
}

fn layers(mut req: Value, lines: Value) -> Value {
    req["handoff"]["record"]["model"]["layer"] = lines;
    req
}

impl Fixture {
    fn refs(&self) -> String {
        self.git.run(&self.forge, ["show-ref"]).unwrap_or_default()
    }

    /// The closing turn started no checkout, no model and no push.
    fn nothing_else_ran(&self, refs: &str, head: &str) {
        for p in [&self.tree, &self.free, &self.cap, &self.location, &self.run] {
            assert!(p.runs().is_empty(), "{:?}", p.runs());
        }
        assert_eq!(self.refs(), refs);
        assert_eq!(self.head(), head);
    }

    /// Each removal's command line.
    pub fn removals(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("removals"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn refused(&self, req: &Value) -> Value {
        let out = self.command(req).output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

#[test]
fn a_landing_removes_the_place_and_sends_its_layer_lines_without_a_model_or_push() {
    let f = Fixture::new();
    let (refs, head) = (f.refs(), f.head());
    let req = landed();
    // The landing's PR (40) is not the task's issue (12).
    assert_ne!(
        req["notes"][0]["note"]["env"]["about"]["pr"],
        req["seat"]["issue"]
    );
    let r = f.turn(&req);
    assert_eq!(r, example()["result"], "{r}");
    assert_eq!(f.removals(), ["tree remove host-a=demo=12 --json"]);
    f.nothing_else_ran(&refs, &head);
}

/// hgl-ai#2989: a run whose role was killed could still write in the place.
#[test]
fn a_run_that_outlived_its_role_ends_before_the_place_is_removed() {
    let f = Fixture::new();
    f.orphan(&assign());
    assert_eq!(f.turn(&landed())["place_removed"], true);
    assert!(f.root.join("run-ended").exists());
    assert_eq!(f.removals().len(), 1);
}

#[test]
fn a_reviewer_s_close_waits_for_the_locks_of_its_own_turns_too() {
    let f = Fixture::new();
    let mut review = closed(landed());
    review["seat"]["role"] = json!("review");
    review["role"] = json!("reviewer");
    let dir = f.root.join("state/hgl-ai/roles");
    fs::create_dir_all(&dir).unwrap();
    let lock = fs::File::create(dir.join("host-a=demo=12=read-review.lock")).unwrap();
    lock.lock().unwrap();
    assert_eq!(f.turn(&review)["outcome"], "busy");
    assert!(f.removals().is_empty());
    // Another worker's goes on: tree keeps a place that a reader has.
    assert_eq!(f.turn(&landed())["place_removed"], true);
    drop(lock);
    assert_eq!(f.turn(&review)["place_removed"], true);
}

#[test]
fn a_repeated_close_on_a_shared_host_is_a_safe_replay_with_the_same_lines() {
    let f = Fixture::new();
    let first = f.turn(&landed());
    assert_eq!(first["place_removed"], true);
    f.remove.answer("already-gone.json").unwrap();
    // The reviewer on the same host closes after the implementor removed the place.
    let mut review = closed(landed());
    review["turn_id"] = json!("20261219T110000Z-host-a-review-demo-12-1-1");
    review["seat"]["role"] = json!("review");
    review["role"] = json!("reviewer");
    review = layers(
        review,
        json!([{"layer":"role","line":"Read the changed tests first.","rests_on":"REV-3"}]),
    );
    let r = f.turn(&review);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["place_removed"], true);
    assert_eq!(
        r["messages"],
        json!([{"kind":"note.distil","to":{"kind":"control","name":"architect"},
            "body":{"layer":"role","role":"reviewer","lines":[{"line":"Read the changed tests first.","rests_on":"REV-3"}]}}])
    );
    // The implementor's turn again: the same result, each line once.
    assert_eq!(f.turn(&landed()), first);
    assert_eq!(f.removals().len(), 3);
    assert!(
        f.removals()
            .iter()
            .all(|a| a == "tree remove host-a=demo=12 --json")
    );
}

#[test]
fn a_refused_removal_keeps_the_place_and_returns_its_drafts_with_the_refusal() {
    let f = Fixture::new();
    let (refs, head) = (f.refs(), f.head());
    for (answer, code) in [
        ("in-use.json", "in-use"),
        ("not-on-forge.json", "not-on-forge"),
    ] {
        f.remove.answer(answer).unwrap();
        let r = f.turn(&landed());
        assert_eq!(r["outcome"], "failed", "{r}");
        assert_eq!(r["place_removed"], false);
        // No worker turn may follow before the bridge clears the handoff.
        assert_eq!(r["messages"], example()["result"]["messages"]);
        let why = r["failure"]["why"].as_str().unwrap();
        assert!(why.starts_with(&format!("tree remove {code}: ")), "{why}");
        let way = "`hgl-ai bridge override tree remove host-a=demo=12 --reason TEXT`";
        assert!(why.contains(way), "{why}");
    }
    // A replay after the holder removed the place is clean, the same drafts.
    f.remove.answer("already-gone.json").unwrap();
    let r = f.turn(&landed());
    assert_eq!(r, example()["result"]);
    // Never --salvage: a refusal is the place's only protection.
    assert_eq!(f.removals().len(), 3);
    assert!(
        f.removals()
            .iter()
            .all(|a| a == "tree remove host-a=demo=12 --json")
    );
    f.nothing_else_ran(&refs, &head);
}

#[test]
fn a_place_tree_did_not_name_is_not_stated_removed() {
    let f = Fixture::new();
    // tree's example answers for host-a; the binding is for host-b.
    let r = f.turn(&example()["request"]);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["place_removed"], false);
    assert_eq!(f.removals(), ["tree remove host-b=demo=12 --json"]);
}

#[test]
fn an_unpaid_round_end_keeps_the_place_and_a_failed_prior_turn_still_distils() {
    let f = Fixture::new();
    let (refs, head) = (f.refs(), f.head());
    let mut owed = landed();
    owed["owed"] = json!({"turn":"evt-0111-7c1e","refusal":"pre-receive hook declined"});
    let mut unpushed = landed();
    unpushed["handoff"]["record"]["role"]["owed"] = json!(true);
    for req in [owed, unpushed] {
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "failed", "{r}");
        assert_eq!(r["place_removed"], false);
        assert_eq!(r["messages"], example()["result"]["messages"]);
    }
    assert!(f.removals().is_empty());
    // A later turn failed with its round end paid: the model part stands.
    let mut failed = landed();
    failed["handoff"]["record"]["role"]["turn"] = json!("20261219T100000Z-host-a-impl-demo-12-1-5");
    let r = f.turn(&failed);
    assert_eq!(r, example()["result"]);
    f.nothing_else_ran(&refs, &head);
}

#[test]
fn empty_and_mixed_layers_send_one_note_per_layer_with_a_line() {
    let f = Fixture::new();
    let r = f.turn(&layers(landed(), json!([])));
    assert_eq!(
        (r["place_removed"].clone(), r["messages"].clone()),
        (json!(true), json!([]))
    );
    let mixed = json!([
        {"layer":"role","line":"r1","rests_on":"ROLE-1"},
        {"layer":"project","line":"p1","rests_on":"demo#12"},
        {"layer":"core","line":"c1","rests_on":"hgl-ai#2445"},
        {"layer":"project","line":"p2","rests_on":"demo#11"},
        {"layer":"project","line":"p1","rests_on":"demo#12"}
    ]);
    let r = f.turn(&layers(landed(), mixed));
    let bodies: Vec<_> = r["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["body"].clone())
        .collect();
    assert_eq!(
        bodies,
        [
            json!({"layer":"core","lines":[{"line":"c1","rests_on":"hgl-ai#2445"}]}),
            json!({"layer":"project","repo":"demo","lines":[
                {"line":"p1","rests_on":"demo#12"},{"line":"p2","rests_on":"demo#11"}]}),
            json!({"layer":"role","role":"implementor","lines":[{"line":"r1","rests_on":"ROLE-1"}]}),
        ]
    );
}

#[test]
fn a_pin_worker_without_an_account_removes_its_place() {
    let f = Fixture::new();
    let (refs, head) = (f.refs(), f.head());
    let mut pin = closed(landed());
    pin["turn_id"] = json!("20261219T110000Z-host-a-pin-demo-12-1-1");
    pin["seat"]["role"] = json!("pin");
    pin["role"] = json!("pin-updater");
    pin["binding"] = json!({"number":1,"host":"host-a","later":true});
    pin.as_object_mut().unwrap().remove("handoff");
    let r = f.turn(&pin);
    assert_eq!(
        r,
        json!({"outcome":"clean","place_removed":true,"messages":[]})
    );
    pin["binding"]["account"] = json!("claude-a");
    assert!(f.refused(&pin)["error"].is_string());
    assert_eq!(f.removals().len(), 1);
    f.nothing_else_ran(&refs, &head);
}

#[test]
fn a_control_seat_a_wrong_task_or_a_foreign_sender_runs_nothing() {
    let f = Fixture::new();
    let (refs, head) = (f.refs(), f.head());
    let mut control = landed();
    control["seat"] = json!({"kind":"control","name":"architect"});
    control["target"] = json!({"kind":"inbox"});
    let mut wrong = landed();
    wrong["notes"][0]["note"]["env"]["about"]["issue"] = json!(13);
    let mut foreign = landed();
    foreign["notes"][0]["note"]["env"]["sender"] = json!("seat-b");
    let mut batch = landed();
    let assign = assign()["notes"][0].clone();
    batch["notes"].as_array_mut().unwrap().push(assign);
    for req in [control, wrong, foreign, batch] {
        let r = f.refused(&req);
        assert!(r["error"].is_string(), "{r}");
    }
    assert!(f.removals().is_empty());
    f.nothing_else_ran(&refs, &head);
}

#[test]
fn a_held_task_claim_defers_the_close() {
    let f = Fixture::new();
    let dir = f.root.join("state/hgl-ai/roles");
    fs::create_dir_all(&dir).unwrap();
    let lock = fs::File::create(dir.join("host-a=demo=12.lock")).unwrap();
    lock.lock().unwrap();
    let r = f.turn(&landed());
    assert_eq!(r["outcome"], "busy", "{r}");
    assert_eq!(r["place_removed"], false);
    assert!(f.removals().is_empty());
}

fn mkfifo(path: &Path) {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

#[test]
fn a_turn_level_end_stops_a_held_removal() {
    let f = Fixture::new();
    mkfifo(&f.root.join("hold"));
    mkfifo(&f.root.join("started"));
    let req = landed();
    let mut child = f
        .command(&req)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Opening the pipe waits for tree to start, and reading for its line.
    assert_eq!(
        fs::read_to_string(f.root.join("started")).unwrap(),
        "held\n"
    );
    let end =
        json!({"v":1,"turn":req["turn_id"],"decision":{"action":"end"},"reason":"tree is stuck"});
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{end}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(
        r["failure"]["ending"],
        json!({"kind":"controller-ended","reason":"tree is stuck"})
    );
    assert_eq!(r["place_removed"], false);
    assert_eq!(r["messages"], example()["result"]["messages"]);
    let record = json!({"args":["--request","request","--json"],"request":req,"result":r,"exit":0,
        "control":{"out":[],"in":[end]}});
    let errors = check("cmd.roles.turn.v3", &record);
    assert!(errors.is_empty(), "{errors:?}");
    let pid = fs::read_to_string(f.root.join("descendant")).unwrap();
    assert!(!hgl_ai_kit::adaptor::proc::alive(
        pid.trim().parse().unwrap()
    ));
    drop(stdin);
}

#[test]
fn a_gone_without_its_error_or_a_bare_key_is_not_a_removal() {
    let f = Fixture::new();
    for (answer, exit) in [
        (json!({"code":"gone"}), 1),
        (json!({"code":"gone","error":"gone","id":42}), 1),
        (json!({"key":"host-a=demo=12"}), 0),
        (
            json!({"key":"host-a=demo=12","dir":"d","freed_bytes":0,"deregistered":true,"marked":false}),
            0,
        ),
    ] {
        fs::write(f.root.join("remove-answer"), answer.to_string()).unwrap();
        fs::write(f.root.join("remove-exit"), exit.to_string()).unwrap();
        let r = f.turn(&landed());
        assert_eq!(r["outcome"], "failed", "{answer} {r}");
        assert_eq!(r["place_removed"], false);
    }
}

#[test]
fn a_v3_recipient_must_be_this_worker_before_any_removal() {
    let f = Fixture::new();
    let to = |parts: Value| {
        let mut req = landed();
        let env = &mut req["notes"][0]["note"]["env"];
        env.as_object_mut().unwrap().remove("to");
        env["to_parts"] = parts;
        req
    };
    for other in [
        json!({"kind":"worker","role":"review","repo":"demo","issue":12}),
        json!({"kind":"worker","role":"impl","repo":"demo","issue":13}),
        json!({"kind":"topic","name":"architect","repo":"demo","issue":12}),
    ] {
        assert!(f.refused(&to(other))["error"].is_string());
    }
    let mut no_head = landed();
    no_head["handoff"]["record"]["role"]
        .as_object_mut()
        .unwrap()
        .remove("head");
    let mut login = landed();
    login["seat"]["role"] = json!("pin");
    login["role"] = json!("pin-updater");
    login["binding"] = json!({"number":1,"host":"host-a","profile":"login-b"});
    let mut no_recipient = landed();
    no_recipient["notes"][0]["note"]["env"]
        .as_object_mut()
        .unwrap()
        .remove("to");
    let mut false_recipient = landed();
    false_recipient["notes"][0]["note"]["env"]["to"] = json!(false);
    let mut null_handoff = landed();
    null_handoff["handoff"] = Value::Null;
    let mut done = landed();
    done["handoff"]["record"]["model"]["done"] = json!(42);
    let mut long = landed();
    long["handoff"]["record"]["model"]["next"] = json!("x".repeat(4001));
    let mut index = login.clone();
    index["binding"] = json!({"number":1,"host":"host-a","index":-1});
    for req in [
        no_head,
        login,
        no_recipient,
        false_recipient,
        null_handoff,
        done,
        long,
        index,
    ] {
        assert!(f.refused(&req)["error"].is_string());
    }
    // No malformed request reaches tree.
    assert!(f.removals().is_empty());
    assert!(f.remove.runs().is_empty());
    let r = f.turn(&to(
        json!({"kind":"worker","role":"impl","repo":"demo","issue":12,
        "later":{"x":[1,2]}}),
    ));
    assert_eq!(r, example()["result"]);
}

#[test]
fn a_debugger_close_removes_the_whole_place() {
    let f = Fixture::new();
    let mut req = closed(landed());
    req["turn_id"] = json!("20261219T110000Z-host-a-debug-demo-12-1-1");
    req["seat"]["role"] = json!("debug");
    req["role"] = json!("debugger");
    req["target"]["tree"] = json!("host-a=demo=12=debug");
    let r = f.turn(&req);
    assert_eq!(r["place_removed"], true, "{r}");
    assert_eq!(r["messages"][0]["body"]["repo"], "demo");
    assert_eq!(f.removals(), ["tree remove host-a=demo=12 --json"]);
}
