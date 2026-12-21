//! A worker's last turn on its task, with tree's removal played (#2655).
use super::*;

fn example() -> Value {
    read(roots()[0].join("roles/cmd.roles.turn.v2.examples/ok/landed-distil.json"))
}

/// The example's request, at the host whose place tree's examples name.
fn landed() -> Value {
    let mut req = example()["request"].take();
    req["binding"]["host"] = json!("host-a");
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    req
}

fn closed(mut req: Value) -> Value {
    let note = read(roots()[0].join("roles/note.closed.v1.examples/ok/closed.json"));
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
    fn removals(&self) -> Vec<String> {
        let played = self.remove.runs().len();
        let lines: Vec<String> = fs::read_to_string(self.root.join("removals"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), played);
        lines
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
fn a_refused_removal_keeps_the_place_and_its_lines_until_a_retry_clears() {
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
        assert_eq!(r["messages"], json!([]));
        let why = r["failure"]["why"].as_str().unwrap();
        assert!(why.starts_with(&format!("tree remove {code}: ")), "{why}");
    }
    f.remove.answer("removed.json").unwrap();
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
    assert_eq!(r["messages"], json!([]));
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
        assert_eq!(r["messages"], json!([]));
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
    pin["binding"] = json!({"number":1,"host":"host-a"});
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
